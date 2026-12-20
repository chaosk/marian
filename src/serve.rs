use std::collections::HashMap;
use std::env;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::{ConnectInfo, Form, MatchedPath, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chrono::Utc;
use diesel_async::RunQueryDsl;
use tokio::sync::mpsc::UnboundedSender;
use tracing::Instrument;

use crate::assets;
use crate::auth;
use crate::error::OpError;
use crate::ics;
use crate::jobs::DiscordJob;
use crate::logic;
use crate::store::{self, Connection};

mod mcp;
mod oauth;
mod report;
mod rest;

#[derive(Clone)]
struct AppState {
    db: store::Db,
    discord: UnboundedSender<DiscordJob>,
    invite_url: String,
    http: reqwest::Client,
    client_id: String,
    client_secret: String,
    public_url: String,
    google_client_id: String,
    google_client_secret: String,
    bot_token: String,
    member_roles: Arc<Mutex<MemberRoles>>,
    /// The bot's member list, when it can vouch for members' roles.
    members: crate::gateway::MemberView,
    /// When the task worker last finished a pass, for `/healthz`.
    heartbeat: Heartbeat,
    /// Whether this replica leads, and so runs the task worker.
    leader: crate::leader::Status,
}

/// The last time the task worker finished a pass, in Unix seconds. It starts at
/// launch, so a fresh process has the full grace period before it counts as
/// stuck.
#[derive(Clone)]
struct Heartbeat(Arc<AtomicI64>);

/// How long the task worker may go without finishing a pass before
/// `/healthz` fails and Kubernetes restarts the process. It finishes one at
/// least every minute (`TASKS_IDLE`), even when nothing is due.
const TASKS_STALE_AFTER_SECS: i64 = 120;

impl Heartbeat {
    fn new() -> Self {
        Self(Arc::new(AtomicI64::new(Utc::now().timestamp())))
    }

    fn beat(&self) {
        self.0.store(Utc::now().timestamp(), Ordering::Relaxed);
    }

    fn stale(&self, now: i64) -> bool {
        now - self.0.load(Ordering::Relaxed) > TASKS_STALE_AFTER_SECS
    }
}

/// Runs `body` with a pooled connection, as a task of its own in the current
/// span. `None`, after a warning, when no connection came or the work
/// panicked; the caller skips this round.
async fn with_db<T: Send + 'static, F>(db: &store::Db, what: &'static str, body: F) -> Option<T>
where
    F: for<'r> store::Work<'r, T> + Send + 'static,
{
    let db = db.clone();
    let work = async move {
        let mut conn = db.get().await?;
        Ok::<_, store::PoolError>(body(&mut conn).await)
    };
    match tokio::spawn(work.instrument(tracing::Span::current())).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(err)) => {
            tracing::warn!("{what}: no database connection, skipping this round: {err}");
            None
        }
        Err(err) => {
            tracing::warn!("{what}: stopped unexpectedly, skipping this round: {err}");
            None
        }
    }
}

/// The longest the task worker sleeps, so `/healthz` hears from it at least
/// this often even when nothing is due for hours.
const TASKS_IDLE: std::time::Duration = std::time::Duration::from_secs(60);
/// How many tasks one pass runs before it reports and starts the next.
const TASKS_PER_PASS: usize = 16;
/// How long the worker waits after a pass that couldn't reach the database.
const TASKS_BACK_OFF: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs posts, reminders, signup cutoffs, archiving, series dates, routines
/// and digests at their times: sets every task afresh as the term starts,
/// then sleeps until the next task is due, a trigger marks a change, or a
/// minute passes. Stops when the leader's term ends, after the pass in
/// progress, and gives how many tasks it ran.
fn spawn_tasks(db: store::Db, heartbeat: Heartbeat, term: Term) -> tokio::task::JoinHandle<usize> {
    tokio::spawn(async move {
        let mut woken = crate::tasks::subscribe();
        let mut ran = 0;
        // Whatever a trigger might have missed, or a former leader left
        // half done, is set again from the data.
        if let Some(Err(err)) = with_db(&db, "tasks", logic::mark_everything).await {
            tracing::warn!("tasks: couldn't mark everything: {err}");
        }
        while !term.is_over() {
            // Instrumented, not entered: a guard held across the await below
            // stayed entered on the thread, and other tasks' spans joined this
            // trace until it ran past Tempo's size limit.
            let span = tracing::info_span!(parent: None, "tasks");
            let delay = async {
                let pass = with_db(&db, "tasks", async |conn| {
                    logic::run_tasks(conn, Utc::now(), TASKS_PER_PASS).await
                })
                .await;
                match pass {
                    Some(Ok(pass)) => {
                        heartbeat.beat();
                        ran += pass.ran;
                        for note in pass.report.notes {
                            tracing::info!("{note}");
                        }
                        // Saved with the tasks' changes; the job worker picks them up.
                        if !pass.report.jobs.is_empty() {
                            crate::jobs::wake();
                        }
                        for guild_id in pass.report.guilds {
                            crate::live::server(guild_id);
                        }
                        // A change may have set a Google sync.
                        if pass.marks > 0 {
                            crate::tasks::wake_google();
                        }
                        if pass.ran >= TASKS_PER_PASS {
                            std::time::Duration::ZERO
                        } else {
                            until(pass.next, TASKS_IDLE)
                        }
                    }
                    Some(Err(err)) => {
                        tracing::warn!("tasks failed: {err}");
                        TASKS_BACK_OFF
                    }
                    None => TASKS_BACK_OFF,
                }
            }
            .instrument(span)
            .await;
            if delay.is_zero() {
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = woken.changed() => {}
                _ = term.ended() => break,
            }
        }
        ran
    })
}

/// How long until `next`, at most `longest`; nothing when it's due.
fn until(next: Option<chrono::DateTime<Utc>>, longest: std::time::Duration) -> std::time::Duration {
    match next {
        Some(at) => (at - Utc::now())
            .to_std()
            .unwrap_or(std::time::Duration::ZERO)
            .min(longest),
        None => longest,
    }
}

/// Google Calendar sync, apart from the task worker so a slow Google API
/// never holds up posts and reminders: one person at a time, as their
/// calendar's task comes due. Stops when the leader's term ends.
fn spawn_google_sync(
    db: store::Db,
    http: reqwest::Client,
    client_id: String,
    client_secret: String,
    public_base: String,
    term: Term,
) -> Option<tokio::task::JoinHandle<()>> {
    if !crate::google::configured(&client_id, &client_secret) {
        return None;
    }
    Some(tokio::spawn(async move {
        let mut woken = crate::tasks::subscribe_google();
        while !term.is_over() {
            let claimed = with_db(&db, "google calendar", async |conn| {
                logic::claim_google(conn, Utc::now()).await
            })
            .await;
            let delay = match claimed {
                Some(Ok(Some((user_id, lease)))) => {
                    let span = tracing::info_span!(parent: None, "google_sync");
                    let again = sync_google_user(
                        &db,
                        &http,
                        &client_id,
                        &client_secret,
                        &public_base,
                        user_id,
                    )
                    .instrument(span)
                    .await;
                    let finished = with_db(&db, "google calendar", async move |conn| {
                        logic::finish_google(conn, user_id, lease, again, Utc::now()).await
                    })
                    .await;
                    if let Some(Err(err)) = finished {
                        tracing::warn!("google calendar: {err}");
                    }
                    continue;
                }
                Some(Ok(None)) => match with_db(&db, "google calendar", logic::next_google).await {
                    Some(Ok(next)) => until(next, TASKS_IDLE),
                    Some(Err(err)) => {
                        tracing::warn!("google calendar: {err}");
                        TASKS_BACK_OFF
                    }
                    None => TASKS_BACK_OFF,
                },
                Some(Err(err)) => {
                    tracing::warn!("google calendar: {err}");
                    TASKS_BACK_OFF
                }
                None => TASKS_BACK_OFF,
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = woken.changed() => {}
                _ = term.ended() => break,
            }
        }
    }))
}

/// Hourly, from the start of the leader's term: deletes sign-ins past their
/// 30 days, which hold Discord tokens nobody can use any more, and MCP
/// sign-ins nobody finished.
fn spawn_session_sweep(db: store::Db, term: Term) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(3600));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {}
                _ = term.ended() => break,
            }
            match with_db(&db, "session sweep", async |conn| {
                store::delete_expired_sessions(conn, Utc::now()).await
            })
            .await
            {
                Some(Ok(0)) | None => {}
                Some(Ok(gone)) => tracing::info!("Deleted {gone} expired sign-ins."),
                Some(Err(err)) => tracing::warn!("session sweep failed: {err}"),
            }
            if let Some(Err(err)) = with_db(&db, "session sweep", async |conn| {
                store::delete_stale_mcp(conn, Utc::now()).await
            })
            .await
            {
                tracing::warn!("MCP sweep failed: {err}");
            }
        }
    })
}

/// What only the leader runs: the Discord gateway and job worker, the task
/// worker, Google Calendar sync and the sign-in sweep. Starts them for
/// `term`, and once it ends stops them, letting the task in hand finish with
/// its jobs saved and, at shutdown, due Discord jobs drain.
async fn lead(state: AppState, token: String, status: String, term: Term) {
    // A fresh term gets the full grace period before `/healthz` minds the
    // task worker.
    state.heartbeat.beat();
    let gateway = crate::gateway::start(
        token,
        state.db.clone(),
        state.discord.clone(),
        state.public_url.clone(),
        status,
        state.members.clone(),
        term.clone(),
    );
    let tasks = spawn_tasks(state.db.clone(), state.heartbeat.clone(), term.clone());
    let sync = spawn_google_sync(
        state.db.clone(),
        state.http.clone(),
        state.google_client_id.clone(),
        state.google_client_secret.clone(),
        state.public_url.clone(),
        term.clone(),
    );
    let sweep = spawn_session_sweep(state.db.clone(), term.clone());
    term.ended().await;
    let finish = std::time::Duration::from_secs(10);
    if tokio::time::timeout(finish, tasks).await.is_err() {
        tracing::warn!("The task worker didn't finish in time.");
    }
    gateway.stop().await;
    for (what, task) in [
        ("Google Calendar sync", sync),
        ("The sign-in sweep", Some(sweep)),
    ] {
        let Some(mut task) = task else { continue };
        if tokio::time::timeout(finish, &mut task).await.is_err() {
            tracing::warn!("{what} didn't finish in time.");
            task.abort();
        }
    }
}

use crate::api::{Viewer as Session, cookie};
use crate::leader::Term;

/// Runs Marian: the web service with `pages` for everything else, on every
/// replica, and the gateway and the task worker on the one that leads.
pub fn run(pages: impl FnOnce(crate::api::Web) -> Router + Send + 'static) -> anyhow::Result<()> {
    store::load_dotenv();
    let telemetry = crate::observe::init();

    let database_url = store::database_url()?;
    let port: u16 = env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8080);
    let token = env::var("DISCORD_TOKEN").unwrap_or_default();
    if token.trim().is_empty() {
        anyhow::bail!("Set DISCORD_TOKEN. Marian does not start without a bot token.");
    }
    let client_id = env::var("DISCORD_CLIENT_ID").unwrap_or_default();
    let client_secret = env::var("DISCORD_CLIENT_SECRET").unwrap_or_default();
    let public_url = env::var("MARIAN_PUBLIC_URL").unwrap_or_default();
    let google_client_id = env::var("GOOGLE_CLIENT_ID").unwrap_or_default();
    let google_client_secret = env::var("GOOGLE_CLIENT_SECRET").unwrap_or_default();
    let status = env::var("MARIAN_STATUS").unwrap_or_default();
    let invite_url = invite_url(&client_id);
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let rt = tokio::runtime::Runtime::new()?;
    let db = rt.block_on(store::pool(&database_url))?;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let state = AppState {
        db,
        discord: tx,
        invite_url,
        http,
        client_id,
        client_secret,
        public_url,
        google_client_id,
        google_client_secret,
        bot_token: token.clone(),
        member_roles: member_roles_cache(),
        members: crate::gateway::MemberView::default(),
        heartbeat: Heartbeat::new(),
        leader: crate::leader::Status::default(),
    };
    let result = rt.block_on(async move {
        tokio::spawn(crate::shutdown::on_signal());
        let web = crate::api::Web {
            db: state.db.clone(),
            invite_url: state.invite_url.clone(),
            oauth_ready: oauth_ready(&state),
        };
        let app = router(state.clone(), pages(web));
        let saver = crate::gateway::Saver::start(state.db.clone(), rx);
        crate::live::bridge(database_url.clone());
        let leading = tokio::spawn(crate::leader::run(
            database_url,
            crate::leader::LEADER_KEY,
            state.leader.clone(),
            {
                let state = state.clone();
                move |term| lead(state.clone(), token.clone(), status.clone(), term)
            },
        ));

        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!("Marian is listening on {addr}");
        let served = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(crate::shutdown::wait());
        let served = std::future::IntoFuture::into_future(served);
        tokio::pin!(served);
        // Requests still open this long after the signal are cut off.
        let cut_off = async {
            crate::shutdown::wait().await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        };
        tokio::select! {
            served = &mut served => served?,
            _ = cut_off => tracing::warn!("Requests still open at shutdown were cut off."),
        }
        // The leader finishes its task and due Discord jobs, disconnects,
        // then lets the lock go for the next replica.
        if tokio::time::timeout(std::time::Duration::from_secs(45), leading)
            .await
            .is_err()
        {
            tracing::warn!("The leader's work didn't stop in time.");
        }
        saver.stop().await;
        tracing::info!("Marian stopped.");
        Ok::<_, anyhow::Error>(())
    });
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    // Sends the last spans and metrics.
    drop(telemetry);
    result
}

fn router(state: AppState, pages: Router) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .route("/favicon.svg", get(asset))
        .route("/static/{*file}", get(asset))
        .route("/auth/discord", get(auth_start))
        .route("/auth/discord/callback", get(auth_callback))
        .route("/auth/google", get(google_start))
        .route("/auth/google/start/{state}", get(google_open))
        .route("/auth/google/callback", get(google_callback))
        .route("/auth/google/disconnect", post(google_disconnect))
        .route("/logout", post(logout))
        .route("/calendar/{file}", get(personal_calendar))
        .route(
            "/mcp",
            post(mcp::handle).get(mcp::not_here).delete(mcp::not_here),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth::protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::authorization_server),
        )
        .route("/oauth/register", post(oauth::register))
        .route("/oauth/authorize", get(oauth::authorize))
        .route("/oauth/consent", get(oauth::consent).post(oauth::decide))
        .route("/oauth/token", post(oauth::token))
        .nest("/api", rest::router())
        .with_state(state.clone())
        .merge(pages)
        .layer(middleware::from_fn(revalidate_site))
        .layer(middleware::from_fn_with_state(state.clone(), require_login))
        // Outside the login check, so a preflight is answered without a session.
        .layer(cors(&state.public_url))
        .layer(middleware::from_fn(lock_down_non_pages))
        .layer(tower_http::compression::CompressionLayer::new())
        .layer(middleware::from_fn(mark_page_trace))
        .layer(http_trace())
}

/// Only Marian's own pages may call the API from a browser, with the
/// signed-in person's cookie: the origin of `MARIAN_PUBLIC_URL`. Without one
/// (local runs) no origin is named, and browsers keep to same-origin. MCP
/// clients that run in a browser may reach `/mcp` and the OAuth endpoints
/// they call from anywhere: those read a bearer token or nothing, never the
/// cookie.
fn cors(public_url: &str) -> tower_http::cors::CorsLayer {
    use tower_http::cors::{AllowOrigin, CorsLayer};
    let own: Option<HeaderValue> =
        public_origin(public_url).and_then(|origin| HeaderValue::from_str(&origin).ok());
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, request| {
            own.as_ref() == Some(origin) || open_to_any_origin(request.uri.path())
        }))
        .allow_credentials(true)
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::PUT,
            axum::http::Method::PATCH,
            axum::http::Method::DELETE,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::ACCEPT,
            header::AUTHORIZATION,
            header::HeaderName::from_static("mcp-protocol-version"),
            header::HeaderName::from_static("mcp-session-id"),
        ])
        .expose_headers([header::WWW_AUTHENTICATE])
        .max_age(std::time::Duration::from_secs(3600))
}

fn open_to_any_origin(path: &str) -> bool {
    matches!(path, "/mcp" | "/oauth/register" | "/oauth/token") || path.starts_with("/.well-known/")
}

/// `https://marian.example.com` from `https://marian.example.com/some/path`.
fn public_origin(public_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(public_url.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

/// What isn't a page (JSON, calendar feeds, redirects, files) may load and
/// run nothing, nor be framed. Pages send their own policy from the app shell,
/// with the nonce their scripts carry.
const NON_PAGE_POLICY: &str =
    "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

async fn lock_down_non_pages(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let page = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/html"));
    if !page
        && !response
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(NON_PAGE_POLICY),
        );
    }
    response
}

#[derive(Clone, Copy)]
struct HttpSpan;

impl<B> tower_http::trace::MakeSpan<B> for HttpSpan {
    fn make_span(&mut self, request: &axum::http::Request<B>) -> tracing::Span {
        if quiet_path(request.uri().path()) {
            return tracing::Span::none();
        }
        let route = request
            .extensions()
            .get::<MatchedPath>()
            .map(MatchedPath::as_str)
            .unwrap_or("unmatched");
        let name = format!("{} {route}", request.method());
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0);
        let user_agent = user_agent(request.headers());
        let client_ip = client_ip(request.headers(), peer);
        let span = tracing::info_span!(
            parent: None,
            "http",
            otel.name = name.as_str(),
            otel.kind = "server",
            "http.method" = %request.method(),
            "http.route" = route,
            "http.status_code" = tracing::field::Empty,
            "http.user_agent" = tracing::field::Empty,
            "http.client_ip" = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        if let Some(value) = user_agent.as_deref() {
            span.record("http.user_agent", value);
        }
        if let Some(value) = client_ip.as_deref() {
            span.record("http.client_ip", value);
        }
        span
    }
}

#[derive(Clone, Copy)]
struct HttpStatus;

impl<B> tower_http::trace::OnResponse<B> for HttpStatus {
    fn on_response(
        self,
        response: &axum::response::Response<B>,
        latency: std::time::Duration,
        span: &tracing::Span,
    ) {
        span.record("http.status_code", response.status().as_u16());
        span.record("duration_ms", latency.as_secs_f64() * 1000.0);
    }
}

fn http_trace() -> tower_http::trace::TraceLayer<
    tower_http::trace::HttpMakeClassifier,
    HttpSpan,
    (),
    HttpStatus,
    tower_http::trace::DefaultOnBodyChunk,
    tower_http::trace::DefaultOnEos,
    (),
> {
    tower_http::trace::TraceLayer::new_for_http()
        .make_span_with(HttpSpan)
        .on_request(())
        .on_response(HttpStatus)
        .on_failure(())
}

fn user_agent(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::USER_AGENT)?.to_str().ok()?.trim();
    if value.is_empty() {
        return None;
    }
    Some(value.chars().take(256).collect())
}

/// The address the proxy accepted, then the original client in
/// `X-Forwarded-For`, then the socket peer.
fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<String> {
    header_ip(headers, "x-real-ip")
        .or_else(|| forwarded_for(headers))
        .or_else(|| peer.map(|addr| addr.ip().to_canonical().to_string()))
}

fn header_ip(headers: &HeaderMap, name: &str) -> Option<String> {
    parse_ip(headers.get(name)?.to_str().ok()?.trim())
}

fn forwarded_for(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("x-forwarded-for")?.to_str().ok()?;
    value.split(',').find_map(|part| parse_ip(part.trim()))
}

fn parse_ip(text: &str) -> Option<String> {
    let text = text.trim().trim_matches('"');
    let ip = if let Some(inside) = text
        .strip_prefix('[')
        .and_then(|rest| rest.split(']').next())
    {
        inside.parse().ok()?
    } else if let Ok(ip) = text.parse::<std::net::IpAddr>() {
        ip
    } else if let Ok(addr) = text.parse::<SocketAddr>() {
        addr.ip()
    } else {
        return None;
    };
    Some(ip.to_canonical().to_string())
}

/// Hands a page render the trace it runs in. The shell writes it into the
/// page, and a browser error report sends it back.
async fn mark_page_trace(mut request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let page = request.method() == axum::http::Method::GET
        && !path.starts_with("/api/")
        && !path.starts_with("/pkg/");
    if page && let Some(trace) = crate::observe::traceparent() {
        request
            .extensions_mut()
            .insert(crate::observe::PageTrace(trace));
    }
    next.run(request).await
}

/// A file name with cargo-leptos's content hash in it, as `marian.<hash>.wasm`:
/// 22 characters of URL-safe base64.
fn hashed_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or("");
    name.split('.').any(|part| {
        part.len() == 22
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    })
}

fn quiet_path(path: &str) -> bool {
    path == "/healthz"
        || path == "/readyz"
        || path == "/favicon.svg"
        || path.starts_with("/static/")
        || path.ends_with("/live")
}

/// The site's script, wasm, and stylesheet. A release build made with
/// `--precompress` leaves `.br` and `.gz` copies beside each file, compressed
/// once at the highest setting; a browser that accepts one gets it as is, and
/// the compression layer leaves it alone. Without the copies (a debug build)
/// the plain file goes out and is compressed on the way.
pub fn site_files(dir: impl AsRef<std::path::Path>) -> tower_http::services::ServeDir {
    tower_http::services::ServeDir::new(dir)
        .precompressed_br()
        .precompressed_gzip()
}

/// Site files with their content hash in the name never change, so browsers
/// keep them for a year without asking. A build without hashed names keeps
/// fixed names, and a browser that guesses one is still fresh could pair the
/// script with a newer wasm and fail to start, so those are asked about each
/// time. A file that hasn't changed since the browser's copy is answered with
/// 304 here, in case whatever served it didn't look at `If-Modified-Since`.
async fn revalidate_site(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if !path.starts_with("/pkg/") {
        return next.run(request).await;
    }
    if hashed_name(path) {
        let mut response = next.run(request).await;
        if response.status() == StatusCode::OK {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        }
        return response;
    }
    let since = request.headers().get(header::IF_MODIFIED_SINCE).cloned();
    let mut response = next.run(request).await;
    let unchanged = response.status() == StatusCode::OK
        && since.is_some()
        && response.headers().get(header::LAST_MODIFIED) == since.as_ref();
    if unchanged {
        let mut fresh = StatusCode::NOT_MODIFIED.into_response();
        if let Some(modified) = response.headers().get(header::LAST_MODIFIED) {
            fresh
                .headers_mut()
                .insert(header::LAST_MODIFIED, modified.clone());
        }
        response = fresh;
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// Liveness: on the leader, fails once the task worker hasn't finished a pass in two
/// minutes, so a stuck process gets restarted and another replica takes over.
/// A follower runs no tasks. The body says which this replica is. The
/// database's own health is `/readyz`.
async fn health(State(state): State<AppState>) -> Response {
    liveness(
        state.leader.leading(),
        &state.heartbeat,
        Utc::now().timestamp(),
    )
    .into_response()
}

fn liveness(leading: bool, heartbeat: &Heartbeat, now: i64) -> (StatusCode, &'static str) {
    match (leading, heartbeat.stale(now)) {
        (true, true) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "leader: the task worker has stalled",
        ),
        (true, false) => (StatusCode::OK, "ok: leader"),
        (false, _) => (StatusCode::OK, "ok: follower"),
    }
}

async fn ready(State(state): State<AppState>) -> Response {
    let ok = match state.db.get().await {
        Ok(mut conn) => diesel::select(diesel::dsl::sql::<diesel::sql_types::Integer>("1"))
            .get_result::<i32>(&mut *conn)
            .await
            .is_ok(),
        Err(_) => false,
    };
    if ok {
        (StatusCode::OK, "ok").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "database unavailable").into_response()
    }
}

async fn asset(request: Request) -> Response {
    assets::response(
        request.uri().path(),
        request.headers().get(header::IF_NONE_MATCH),
    )
}

/// Who a request comes from: a browser, by its cookie, or an MCP client, by
/// the token it sends to `/mcp`.
#[derive(Clone, Copy)]
enum Caller<'a> {
    Browser(&'a HeaderMap),
    Mcp(&'a str),
}

impl<'a> From<&'a HeaderMap> for Caller<'a> {
    fn from(headers: &'a HeaderMap) -> Self {
        Caller::Browser(headers)
    }
}

async fn read_session<'a>(conn: &mut Connection, caller: impl Into<Caller<'a>>) -> Option<Session> {
    match caller.into() {
        Caller::Browser(headers) => crate::api::viewer(conn, headers).await,
        Caller::Mcp(token) => crate::api::mcp_viewer(conn, token).await,
    }
}

fn oauth_ready(state: &AppState) -> bool {
    !state.client_id.trim().is_empty() && !state.client_secret.trim().is_empty()
}

/// Asks for Discord sign-in before server pages and the REST API, and keeps roles fresh.
async fn require_login(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let full = request.uri().path().to_string();
    let api = full
        .strip_prefix("/api")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'));
    let path = match api {
        Some("") => "/".to_string(),
        Some(rest) => rest.to_string(),
        None => full.clone(),
    };
    let gated = match api {
        Some(_) => !auth::is_public(&path),
        None => path.starts_with("/servers/") || path == "/servers",
    };
    if !gated {
        return next.run(request).await;
    }
    let headers = request.headers().clone();
    let signed_in = {
        let mut db = state.db.get().await.expect("database");
        read_session(&mut db, &headers).await.is_some()
    };
    if signed_in {
        // Both ask Discord, so neither holds up the request: it goes on with
        // what Marian already knows, at most a few minutes old.
        if let Some(token) = cookie(&headers, "marian_session") {
            start_session_guilds_recheck(&state, &token).await;
        }
        let (state, path, headers) = (state.clone(), path.clone(), headers.clone());
        tokio::spawn(
            async move { refresh_member_roles(&state, &path, Caller::Browser(&headers)).await }
                .in_current_span(),
        );
        return next.run(request).await;
    }
    let target = match request.uri().query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    let login = auth::login_location(&target);
    if api.is_some() {
        let body = marian_types::Problem {
            error: "Sign in with Discord.".into(),
            redirect: Some(login),
        };
        return (StatusCode::UNAUTHORIZED, Json(body)).into_response();
    }
    nav_redirect(&login, "Sign in with Discord.")
}

struct RoleTarget {
    guild_id: i64,
    membership_id: i64,
    guild_discord: String,
    user_discord: String,
}

const MEMBER_ROLES_TTL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
struct MemberRoles {
    fetched: HashMap<(String, String), std::time::Instant>,
}

fn member_roles_cache() -> Arc<Mutex<MemberRoles>> {
    Arc::new(Mutex::new(MemberRoles::default()))
}

impl MemberRoles {
    fn fresh(&self, guild: &str, user: &str, now: std::time::Instant) -> bool {
        self.fetched
            .get(&member_key(guild, user))
            .is_some_and(|at| now.saturating_duration_since(*at) < MEMBER_ROLES_TTL)
    }

    fn remember(&mut self, guild: &str, user: &str, now: std::time::Instant) {
        let ttl = MEMBER_ROLES_TTL;
        self.fetched
            .retain(|_, at| now.saturating_duration_since(*at) < ttl);
        self.fetched.insert(member_key(guild, user), now);
    }

    /// Whether this request should ask Discord: the first one in a window
    /// claims it at once, so the other requests a page fires alongside it, and
    /// any retry after a failure (a 429 above all), wait for the next window.
    fn claim(&mut self, guild: &str, user: &str, now: std::time::Instant) -> bool {
        if self.fresh(guild, user, now) {
            return false;
        }
        self.remember(guild, user, now);
        true
    }

    fn forget_user(&mut self, user: &str) {
        self.fetched.retain(|(_, id), _| id != user);
    }
}

fn member_key(guild: &str, user: &str) -> (String, String) {
    (guild.to_string(), user.to_string())
}

enum FreshRoles {
    Known(Vec<String>),
    Unavailable,
}

async fn refresh_member_roles(state: &AppState, path: &str, caller: Caller<'_>) {
    if state.bot_token.trim().is_empty() {
        return;
    }
    let Some(target) = load_role_target(state, path, caller).await else {
        return;
    };
    if !state.member_roles.lock().expect("member roles").claim(
        &target.guild_discord,
        &target.user_discord,
        std::time::Instant::now(),
    ) {
        return;
    }
    // The bot's member list already has them while the gateway follows members.
    if let Some(roles) = state
        .members
        .roles(&target.guild_discord, &target.user_discord)
    {
        store_member_roles(state, &target, &roles).await;
        return;
    }
    let Some((status, body)) = discord_member(
        &state.http,
        &state.bot_token,
        &target.guild_discord,
        &target.user_discord,
    )
    .await
    else {
        tracing::warn!("could not read Discord roles for this member");
        return;
    };
    let FreshRoles::Known(roles) = fresh_roles(status, &body) else {
        tracing::warn!("Discord role lookup returned {status}");
        return;
    };
    store_member_roles(state, &target, &roles).await;
}

async fn load_role_target(state: &AppState, path: &str, caller: Caller<'_>) -> Option<RoleTarget> {
    let server = server_in_path(path)?;
    let mut db = state.db.get().await.expect("database");
    role_target(&mut db, caller, server).await
}

async fn store_member_roles(state: &AppState, target: &RoleTarget, roles: &[String]) {
    let mut db = state.db.get().await.expect("database");
    if let Err(err) =
        store::replace_discord_roles(&mut db, target.guild_id, target.membership_id, roles).await
    {
        tracing::warn!("could not store Discord roles: {err}");
    }
}

fn server_in_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/servers/")?;
    let id = rest.split('/').next()?;
    if snowflake(id) { Some(id) } else { None }
}

fn snowflake(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit())
}

async fn role_target(
    conn: &mut Connection,
    caller: Caller<'_>,
    server: &str,
) -> Option<RoleTarget> {
    let session = read_session(conn, caller).await?;
    let guild = store::guild_by_discord(conn, server).await.ok()??;
    if !session.allowed.contains(&guild.id) {
        return None;
    }
    let user = logic::admit_discord_user(
        conn,
        guild.id,
        &session.discord_user_id,
        &session.display_name,
    )
    .await
    .ok()?;
    Some(RoleTarget {
        guild_id: guild.id,
        membership_id: user.id,
        guild_discord: server.to_string(),
        user_discord: session.discord_user_id,
    })
}

fn fresh_roles(status: StatusCode, body: &str) -> FreshRoles {
    if status == StatusCode::NOT_FOUND {
        return FreshRoles::Known(Vec::new());
    }
    if !status.is_success() {
        return FreshRoles::Unavailable;
    }
    #[derive(serde::Deserialize)]
    struct Member {
        roles: Vec<String>,
    }
    match serde_json::from_str::<Member>(body) {
        Ok(member) => FreshRoles::Known(
            member
                .roles
                .into_iter()
                .filter(|id| snowflake(id))
                .collect(),
        ),
        Err(_) => FreshRoles::Unavailable,
    }
}

async fn discord_member(
    http: &reqwest::Client,
    bot_token: &str,
    guild_discord: &str,
    user_discord: &str,
) -> Option<(StatusCode, String)> {
    if !snowflake(guild_discord) || !snowflake(user_discord) {
        return None;
    }
    let response = crate::observe::send_traced(
        http.get(format!(
            "https://discord.com/api/v10/guilds/{guild_discord}/members/{user_discord}"
        ))
        .header(header::AUTHORIZATION, format!("Bot {}", bot_token.trim())),
    )
    .await
    .ok()?;
    let status = response.status();
    let body = response.text().await.ok()?;
    Some((status, body))
}

/// Makes the member at home in every Marian server they share on Discord and
/// returns those servers with their membership in each, oldest server first.
async fn admit_guilds(
    db: &mut Connection,
    discord_user: &str,
    name: &str,
    member_of: &[MemberGuild],
) -> Result<Vec<(i64, i64)>, OpError> {
    let pairs: Vec<(i64, String)> = store::list_guilds(db)
        .await?
        .into_iter()
        .filter_map(|guild| Some((guild.id, guild.discord_id?)))
        .collect();
    let discord_ids: Vec<String> = member_of.iter().map(|guild| guild.id.clone()).collect();
    let mut admitted = Vec::new();
    for guild_id in auth::guilds_in_common(&pairs, &discord_ids) {
        let discord_id = pairs
            .iter()
            .find(|(id, _)| *id == guild_id)
            .map(|(_, discord_id)| discord_id.as_str())
            .unwrap_or("");
        let user = logic::admit_discord_user(db, guild_id, discord_user, name).await?;
        let manages = member_of
            .iter()
            .find(|guild| guild.id == discord_id)
            .is_some_and(|guild| guild.manages);
        logic::set_server_manager(db, user.id, manages).await?;
        admitted.push((guild_id, user.id));
    }
    Ok(admitted)
}

const SESSION_GUILDS_TTL: chrono::Duration = chrono::Duration::minutes(5);

/// Re-reads the member's Discord servers every few minutes, so a server Marian
/// joins after they sign in shows up, and one they leave drops out. One request
/// per session claims the check, and Discord is asked in the background: the
/// requests a page fires together used to each ask, and wait out the 429s.
/// `token` is a browser's session cookie or an MCP client's bearer token.
async fn start_session_guilds_recheck(state: &AppState, token: &str) {
    let token = token.to_string();
    let session = {
        let mut db = state.db.get().await.expect("database");
        match store::web_session(&mut db, &token).await {
            Ok(Some(session)) => session,
            _ => return,
        }
    };
    let Some(grant) = session.grant.clone() else {
        return;
    };
    if Utc::now() - session.guilds_checked_at < SESSION_GUILDS_TTL {
        return;
    }
    let claimed = {
        let mut db = state.db.get().await.expect("database");
        store::claim_session_guilds_check(&mut db, &token, Utc::now() - SESSION_GUILDS_TTL).await
    };
    match claimed {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => {
            tracing::warn!("could not note the server check: {err}");
            return;
        }
    }
    let state = state.clone();
    tokio::spawn(
        async move { recheck_session_guilds(&state, &token, session, grant).await }
            .in_current_span(),
    );
}

async fn recheck_session_guilds(
    state: &AppState,
    token: &str,
    session: store::WebSession,
    grant: store::DiscordGrant,
) {
    let grant = if grant.expires_at - chrono::Duration::minutes(1) > Utc::now() {
        grant
    } else {
        let fresh = discord_refresh(state, &grant.refresh).await;
        let mut db = state.db.get().await.expect("database");
        match fresh {
            Ok(fresh) => {
                if let Err(err) = store::set_session_grant(&mut db, token, Some(&fresh)).await {
                    tracing::warn!("could not keep the refreshed Discord grant: {err}");
                }
                fresh
            }
            Err(err) => {
                if err.revoked() {
                    let _ = store::set_session_grant(&mut db, token, None).await;
                }
                return;
            }
        }
    };
    let member_of = match fetch_guilds(state, &grant.access).await {
        Ok(member_of) => member_of,
        Err(err) => {
            if err.revoked() {
                let mut db = state.db.get().await.expect("database");
                let _ = store::set_session_grant(&mut db, token, None).await;
            }
            return;
        }
    };
    let mut db = state.db.get().await.expect("database");
    let admitted = match admit_guilds(
        &mut db,
        &session.discord_user_id,
        &session.display_name,
        &member_of,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(err) => {
            tracing::warn!("could not recheck the member's servers: {err}");
            return;
        }
    };
    let Some(&home) = admitted.first() else {
        // In none of Marian's servers any more: the next request signs in again.
        let _ = store::delete_web_session(&mut db, token).await;
        return;
    };
    let guilds: Vec<i64> = admitted.iter().map(|(guild_id, _)| *guild_id).collect();
    if let Err(err) = store::replace_session_guilds(&mut db, token, &guilds, home).await {
        tracing::warn!("could not store the member's servers: {err}");
    }
}

async fn auth_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<NextQuery>,
) -> Response {
    if !oauth_ready(&state) {
        return nav_redirect("/", "Sign-in is not configured yet.");
    }
    let Some(redirect_uri) = oauth_redirect(&state, &headers) else {
        return nav_redirect("/", "Set MARIAN_PUBLIC_URL so Discord can send you back.");
    };
    let state_token = match auth::random_token() {
        Ok(token) => token,
        Err(err) => return plain_error(err),
    };
    let next = query
        .next
        .as_deref()
        .and_then(auth::safe_next)
        .unwrap_or_default();
    let secure = cookie_secure(&state, &headers);
    let mut response = Redirect::to(&auth::authorize_url(
        &state.client_id,
        &redirect_uri,
        &state_token,
    ))
    .into_response();
    set_cookie(
        &mut response,
        "marian_oauth",
        &auth::pack_oauth(&state_token, &next),
        600,
        secure,
    );
    response
}

async fn auth_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DiscordCallback>,
) -> Response {
    if let Some(response) = oauth::discord_returned(&state, &headers, &query).await {
        return response;
    }
    if query.error.is_some() {
        return nav_redirect("/", "Sign-in was cancelled.");
    }
    let Some(code) = query.code.as_deref().filter(|code| !code.is_empty()) else {
        return nav_redirect("/", "Discord didn't send a sign-in code.");
    };
    let Some(returned) = query.state.as_deref() else {
        return nav_redirect("/", "That sign-in expired. Try again.");
    };
    let Some((expected, next)) =
        cookie(&headers, "marian_oauth").and_then(|raw| auth::unpack_oauth(&raw))
    else {
        return nav_redirect("/", "That sign-in expired. Try again.");
    };
    if returned != expected {
        return nav_redirect("/", "That sign-in expired. Try again.");
    }
    let Some(redirect_uri) = oauth_redirect(&state, &headers) else {
        return nav_redirect("/", "Set MARIAN_PUBLIC_URL so Discord can send you back.");
    };
    let grant = match discord_token(&state, code, &redirect_uri).await {
        Ok(grant) => grant,
        Err(err) => return nav_redirect("/", &err),
    };
    let access = grant.access.clone();
    let me = match discord_me(&state, &access).await {
        Ok(me) => me,
        Err(err) => return nav_redirect("/", &err),
    };
    let member_of = match discord_guilds(&state, &access).await {
        Ok(ids) => ids,
        Err(err) => return nav_redirect("/", &err),
    };
    let name = auth::discord_display_name(None, me.global_name.as_deref(), &me.username);
    let mut db = state.db.get().await.expect("database");
    let admitted = match admit_guilds(&mut db, &me.id, &name, &member_of).await {
        Ok(admitted) => admitted,
        Err(err) => return plain_error(err),
    };
    let Some(&(guild_id, membership_id)) = admitted.first() else {
        return nav_redirect("/", "Marian isn't in a server you belong to yet.");
    };
    let allowed: Vec<i64> = admitted.iter().map(|(guild_id, _)| *guild_id).collect();
    let token = match auth::random_token() {
        Ok(token) => token,
        Err(err) => return plain_error(err),
    };
    if let Err(err) = store::insert_web_session(
        &mut db,
        &token,
        &me.id,
        &name,
        guild_id,
        membership_id,
        &allowed,
        Some(&grant),
    )
    .await
    {
        return plain_error(err);
    }
    drop(db);
    state
        .member_roles
        .lock()
        .expect("member roles")
        .forget_user(&me.id);
    let dest = if next.is_empty() {
        "/".to_string()
    } else {
        next
    };
    let mut response = Redirect::to(&dest).into_response();
    let secure = cookie_secure(&state, &headers);
    set_cookie(
        &mut response,
        "marian_session",
        &token,
        30 * 24 * 3600,
        secure,
    );
    clear_cookie(&mut response, "marian_oauth");
    clear_cookie(&mut response, "marian_guild");
    clear_cookie(&mut response, "marian_user");
    response
}

/// Brings one person's Google Calendar up to date. Returns when to look
/// again sooner than the full pass, if at all.
async fn sync_google_user(
    db: &store::Db,
    http: &reqwest::Client,
    client_id: &str,
    client_secret: &str,
    public_base: &str,
    user_id: i64,
) -> Option<chrono::DateTime<Utc>> {
    // A round that couldn't finish is tried again soon.
    let soon = || Some(Utc::now() + chrono::Duration::minutes(5));
    let base = public_base.to_string();
    let (jobs, mut again) = match with_db(db, "google calendar", async move |conn| {
        crate::google::plan_user(conn, &base, user_id).await
    })
    .await
    {
        Some(Ok(planned)) => planned,
        Some(Err(err)) => {
            tracing::warn!("google calendar: {err}");
            return soon();
        }
        None => return soon(),
    };
    for job in jobs {
        let outcome = crate::google::push(http, client_id, client_secret, job).await;
        if let crate::google::Outcome::Failed {
            event_id, message, ..
        } = &outcome
        {
            tracing::warn!("google calendar event {event_id}: {message}");
        }
        match with_db(db, "google calendar", async move |conn| {
            crate::google::record(conn, outcome).await
        })
        .await
        {
            Some(Err(err)) => tracing::warn!("google calendar: {err}"),
            Some(Ok(_)) => {}
            // Without a database the rest of the round can't be recorded either.
            None => return soon(),
        }
    }
    let revokes = match with_db(db, "google calendar", async move |conn| {
        crate::google::ready_revokes(conn, Some(user_id)).await
    })
    .await
    {
        Some(Ok(rows)) => rows,
        Some(Err(err)) => {
            tracing::warn!("google calendar: {err}");
            return soon();
        }
        None => return soon(),
    };
    for access in revokes {
        let user_id = access.user_id;
        if crate::google::forget_remote(http, client_id, client_secret, access).await {
            match with_db(db, "google calendar", async move |conn| {
                crate::google::delete_account(conn, user_id).await
            })
            .await
            {
                Some(Err(err)) => tracing::warn!("google calendar: {err}"),
                Some(Ok(_)) => {}
                None => return soon(),
            }
        } else {
            tracing::warn!("google calendar disconnect for {user_id} will retry");
            again = match (again, soon()) {
                (Some(at), Some(retry)) => Some(at.min(retry)),
                (at, retry) => at.or(retry),
            };
        }
    }
    again
}

async fn google_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<NextQuery>,
) -> Response {
    let next = query
        .next
        .as_deref()
        .and_then(auth::safe_next)
        .unwrap_or_else(|| "/".into());
    if !crate::google::configured(&state.google_client_id, &state.google_client_secret) {
        return nav_redirect(&next, "Google Calendar is not configured yet.");
    }
    let Some(redirect_uri) = google_redirect(&state, &headers) else {
        return nav_redirect(&next, "Set MARIAN_PUBLIC_URL so Google can send you back.");
    };
    let session = {
        let mut db = state.db.get().await.expect("database");
        read_session(&mut db, &headers).await
    };
    let Some(session) = session else {
        return nav_redirect(&next, "Sign in with Discord.");
    };
    let state_token = {
        let mut db = state.db.get().await.expect("database");
        match crate::google::begin_link(&mut db, session.user_id).await {
            Ok(token) => token,
            Err(err) => return plain_error(err),
        }
    };
    let secure = cookie_secure(&state, &headers);
    let mut response = Redirect::to(&crate::google::authorize_url(
        &state.google_client_id,
        &redirect_uri,
        &state_token,
    ))
    .into_response();
    set_cookie(
        &mut response,
        "marian_google",
        &auth::pack_oauth(&state_token, &next),
        600,
        secure,
    );
    response
}

async fn google_open(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Response {
    if token.len() != 64 || !token.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return nav_redirect(
            "/",
            "That Google Calendar connection expired. Run /google authorize again.",
        );
    }
    if !crate::google::configured(&state.google_client_id, &state.google_client_secret) {
        return nav_redirect("/", "Google Calendar is not configured yet.");
    }
    let Some(redirect_uri) = google_redirect(&state, &headers) else {
        return nav_redirect("/", "Set MARIAN_PUBLIC_URL so Google can send you back.");
    };
    let pending = {
        let mut db = state.db.get().await.expect("database");
        match crate::google::claim_oauth(&mut db, &token).await {
            Ok(row) => row.is_some(),
            Err(err) => return plain_error(err),
        }
    };
    if !pending {
        return nav_redirect(
            "/",
            "That Google Calendar connection expired. Run /google authorize again.",
        );
    }
    let secure = cookie_secure(&state, &headers);
    let mut response = Redirect::to(&crate::google::authorize_url(
        &state.google_client_id,
        &redirect_uri,
        &token,
    ))
    .into_response();
    set_cookie(
        &mut response,
        "marian_google",
        &auth::pack_oauth(&token, "/"),
        600,
        secure,
    );
    response
}

fn matched_google_next(headers: &HeaderMap, returned: &str) -> Option<String> {
    let (expected, next) =
        cookie(headers, "marian_google").and_then(|raw| auth::unpack_oauth(&raw))?;
    if expected != returned {
        None
    } else {
        Some(next)
    }
}

async fn google_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<GoogleCallback>,
) -> Response {
    let returned = query.state.clone().unwrap_or_default();
    let Some(next) = matched_google_next(&headers, &returned) else {
        return nav_redirect(
            "/",
            "That Google Calendar connection expired. Run /google authorize again.",
        );
    };
    let dest = if next.is_empty() {
        "/".to_string()
    } else {
        next
    };
    if query.error.is_some() {
        let mut db = state.db.get().await.expect("database");
        let _ = crate::google::finish_oauth(&mut db, &returned).await;
        let mut response = nav_redirect(
            &dest,
            "The Google Calendar connection stopped before it finished.",
        );
        clear_cookie(&mut response, "marian_google");
        return response;
    }
    let Some(code) = query.code.as_deref().filter(|code| !code.is_empty()) else {
        return nav_redirect(&dest, "Google didn't send a connection code.");
    };
    let Some(redirect_uri) = google_redirect(&state, &headers) else {
        return nav_redirect(&dest, "Set MARIAN_PUBLIC_URL so Google can send you back.");
    };
    let user_id = {
        let mut db = state.db.get().await.expect("database");
        match crate::google::claim_oauth(&mut db, &returned).await {
            Ok(Some(user_id)) => {
                let _ = crate::google::finish_oauth(&mut db, &returned).await;
                user_id
            }
            Ok(None) => {
                return nav_redirect(
                    &dest,
                    "That Google Calendar connection expired. Run /google authorize again.",
                );
            }
            Err(err) => return plain_error(err),
        }
    };
    let (refresh, access) = match crate::google::exchange_tokens(
        &state.http,
        &state.google_client_id,
        &state.google_client_secret,
        code,
        &redirect_uri,
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(err) => return nav_redirect(&dest, &err),
    };
    let email = crate::google::account_email(&state.http, &access).await;
    {
        let mut db = state.db.get().await.expect("database");
        if let Err(err) = crate::google::save_account(&mut db, user_id, &refresh, &email).await {
            return plain_error(err);
        }
    }
    let mut response = nav_redirect(
        &dest,
        "Google Calendar is connected. Marian will add events you created and events you accepted, and update them when they change.",
    );
    clear_cookie(&mut response, "marian_google");
    response
}

async fn google_disconnect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<NextForm>,
) -> Response {
    let next = form
        .next
        .as_deref()
        .and_then(auth::safe_next)
        .unwrap_or_else(|| "/".into());
    let session = {
        let mut db = state.db.get().await.expect("database");
        read_session(&mut db, &headers).await
    };
    let Some(session) = session else {
        return nav_redirect("/", "Sign in with Discord.");
    };
    let access = {
        let mut db = state.db.get().await.expect("database");
        match crate::google::remote_access(&mut db, session.user_id).await {
            Ok(access) => access,
            Err(err) => return plain_error(err),
        }
    };
    let clean = if let Some(access) = access {
        if crate::google::configured(&state.google_client_id, &state.google_client_secret) {
            crate::google::forget_remote(
                &state.http,
                &state.google_client_id,
                &state.google_client_secret,
                access,
            )
            .await
        } else {
            false
        }
    } else {
        true
    };
    {
        let mut db = state.db.get().await.expect("database");
        if let Err(err) = crate::google::delete_account(&mut db, session.user_id).await {
            return plain_error(err);
        }
    }
    let notice = if clean {
        "Google Calendar is disconnected."
    } else {
        "Google Calendar is disconnected. Check it for any events that stayed behind."
    };
    nav_redirect(&next, notice)
}

fn google_redirect(state: &AppState, headers: &HeaderMap) -> Option<String> {
    crate::google::redirect_uri(
        &state.public_url,
        headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok()),
        headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok()),
    )
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie(&headers, "marian_session") {
        let mut db = state.db.get().await.expect("database");
        let _ = store::delete_web_session(&mut db, &token).await;
    }
    let mut response = Redirect::to("/").into_response();
    clear_cookie(&mut response, "marian_session");
    clear_cookie(&mut response, "marian_guild");
    clear_cookie(&mut response, "marian_user");
    response
}

fn oauth_redirect(state: &AppState, headers: &HeaderMap) -> Option<String> {
    auth::redirect_uri(
        &state.public_url,
        headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok()),
        headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok()),
    )
}

fn cookie_secure(state: &AppState, headers: &HeaderMap) -> bool {
    auth::cookie_secure(
        &state.public_url,
        headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok()),
    )
}

async fn discord_token(
    state: &AppState,
    code: &str,
    redirect_uri: &str,
) -> Result<store::DiscordGrant, String> {
    discord_grant(
        state,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
        ],
    )
    .await
    .map_err(|err| err.message)
}

async fn discord_refresh(
    state: &AppState,
    refresh: &str,
) -> Result<store::DiscordGrant, DiscordError> {
    discord_grant(
        state,
        &[("grant_type", "refresh_token"), ("refresh_token", refresh)],
    )
    .await
}

async fn discord_grant(
    state: &AppState,
    form: &[(&str, &str)],
) -> Result<store::DiscordGrant, DiscordError> {
    let mut fields = vec![
        ("client_id", state.client_id.as_str()),
        ("client_secret", state.client_secret.as_str()),
    ];
    fields.extend_from_slice(form);
    let response = crate::observe::send_traced(
        state
            .http
            .post("https://discord.com/api/oauth2/token")
            .form(&fields),
    )
    .await
    .map_err(|_| DiscordError::new(None, "Discord didn't answer the sign-in."))?;
    let status = response.status();
    if !status.is_success() {
        tracing::warn!("discord token exchange returned {status}");
        return Err(DiscordError::new(
            Some(status),
            "Discord didn't accept the sign-in. Try again.",
        ));
    }
    let body: DiscordToken = response
        .json()
        .await
        .map_err(|_| DiscordError::new(None, "Discord sent an unexpected sign-in reply."))?;
    if body.access_token.is_empty() {
        return Err(DiscordError::new(
            None,
            "Discord sent an unexpected sign-in reply.",
        ));
    }
    Ok(store::DiscordGrant {
        access: body.access_token,
        refresh: body.refresh_token,
        expires_at: Utc::now() + chrono::Duration::seconds(body.expires_in),
    })
}

struct DiscordError {
    status: Option<StatusCode>,
    message: String,
}

impl DiscordError {
    fn new(status: Option<StatusCode>, message: &str) -> Self {
        Self {
            status,
            message: message.to_string(),
        }
    }

    /// Discord no longer honours the grant, so asking again won't help.
    fn revoked(&self) -> bool {
        matches!(
            self.status,
            Some(StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED)
        )
    }
}

async fn discord_me(state: &AppState, access: &str) -> Result<DiscordMe, String> {
    let response = crate::observe::send_traced(
        state
            .http
            .get("https://discord.com/api/v10/users/@me")
            .bearer_auth(access),
    )
    .await
    .map_err(|_| "Discord didn't answer with your account.".to_string())?;
    if !response.status().is_success() {
        tracing::warn!("discord identity returned {}", response.status());
        return Err("Discord didn't share your account. Try again.".into());
    }
    response
        .json()
        .await
        .map_err(|_| "Discord sent an unexpected account.".into())
}

async fn discord_guilds(state: &AppState, access: &str) -> Result<Vec<MemberGuild>, String> {
    fetch_guilds(state, access).await.map_err(|err| err.message)
}

async fn fetch_guilds(state: &AppState, access: &str) -> Result<Vec<MemberGuild>, DiscordError> {
    let mut found = Vec::new();
    let mut after = String::new();
    for _ in 0..5 {
        let mut endpoint = "https://discord.com/api/v10/users/@me/guilds?limit=200".to_string();
        if !after.is_empty() {
            endpoint.push_str("&after=");
            endpoint.push_str(&auth::encode(&after));
        }
        let response = crate::observe::send_traced(state.http.get(endpoint).bearer_auth(access))
            .await
            .map_err(|_| DiscordError::new(None, "Discord didn't answer with your servers."))?;
        let status = response.status();
        if !status.is_success() {
            tracing::warn!("discord guilds returned {status}");
            return Err(DiscordError::new(
                Some(status),
                "Discord didn't share your servers. Try again.",
            ));
        }
        let body = response
            .text()
            .await
            .map_err(|_| DiscordError::new(None, "Discord sent an unexpected server list."))?;
        let guilds = member_guilds(&body).map_err(|err| {
            tracing::warn!("discord guild list did not match: {err}");
            DiscordError::new(None, "Discord sent an unexpected server list.")
        })?;
        let page = guilds.len();
        if let Some(last) = guilds.last() {
            after = last.id.clone();
        }
        found.extend(guilds);
        if page < 200 {
            break;
        }
    }
    Ok(found)
}

#[derive(serde::Deserialize)]
struct NextQuery {
    next: Option<String>,
}

#[derive(serde::Deserialize)]
struct DiscordCallback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(serde::Deserialize)]
struct GoogleCallback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(serde::Deserialize)]
struct NextForm {
    next: Option<String>,
}

#[derive(serde::Deserialize)]
struct DiscordToken {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default = "week_seconds")]
    expires_in: i64,
}

fn week_seconds() -> i64 {
    7 * 24 * 3600
}

#[derive(serde::Deserialize)]
struct DiscordMe {
    id: String,
    username: String,
    global_name: Option<String>,
}

#[derive(serde::Deserialize)]
struct DiscordGuild {
    id: String,
    #[serde(default)]
    owner: bool,
    #[serde(default, deserialize_with = "permission_bits")]
    permissions: String,
}

fn permission_bits<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Bits;
    impl serde::de::Visitor<'_> for Bits {
        type Value = String;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("permission bits as a string or a number")
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<String, E> {
            Ok(value.to_string())
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<String, E> {
            Ok(value.to_string())
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<String, E> {
            Ok(value.to_string())
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<String, E> {
            Ok(String::new())
        }
    }
    deserializer.deserialize_any(Bits)
}

fn member_guilds(body: &str) -> Result<Vec<MemberGuild>, serde_json::Error> {
    let guilds: Vec<DiscordGuild> = serde_json::from_str(body)?;
    Ok(guilds
        .into_iter()
        .map(|guild| MemberGuild {
            manages: auth::manages_guild(guild.owner, &guild.permissions),
            id: guild.id,
        })
        .collect())
}

struct MemberGuild {
    id: String,
    manages: bool,
}

async fn personal_calendar(State(state): State<AppState>, Path(file): Path<String>) -> Response {
    let Some(token) = personal_token(&file) else {
        return (StatusCode::NOT_FOUND, "No calendar").into_response();
    };
    let Ok(mut db) = state.db.get().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "The database is busy.").into_response();
    };
    let Some(user_id) = store::calendar_user_id(&mut db, token).await.ok().flatten() else {
        return (StatusCode::NOT_FOUND, "No calendar").into_response();
    };
    match ics::user_feed(&mut db, user_id).await {
        Ok(body) => calendar_response(body),
        Err(err) => plain_error(err),
    }
}

fn personal_token(file: &str) -> Option<&str> {
    let token = file.strip_suffix(".ics")?;
    if token.len() == 64 && token.chars().all(|ch| ch.is_ascii_hexdigit()) {
        Some(token)
    } else {
        None
    }
}

fn calendar_response(body: String) -> Response {
    (
        [(header::CONTENT_TYPE, "text/calendar; charset=utf-8")],
        body,
    )
        .into_response()
}

fn error_json(status: StatusCode, text: &str) -> Response {
    (status, Json(serde_json::json!({ "error": text }))).into_response()
}

/// An error for a sign-in or Google page. Database detail stays in the log.
fn plain_error(err: OpError) -> Response {
    let status = match &err {
        OpError::NotFound => StatusCode::NOT_FOUND,
        OpError::Message(_) | OpError::Text(_) => StatusCode::UNPROCESSABLE_ENTITY,
        OpError::Db(_) | OpError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_json(status, &err.localized(crate::i18n::Lang::En))
}

fn safe_path(path: &str) -> &str {
    if path.starts_with('/') && !path.starts_with("//") {
        path
    } else {
        "/"
    }
}

/// A browser redirect for sign-in and sign-out, which leave the app.
fn nav_redirect(path: &str, notice: &str) -> Response {
    let path = safe_path(path);
    let mut response = Redirect::to(path).into_response();
    let value = format!(
        "marian_notice={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=120",
        percent_encode(&clip(notice, 700))
    );
    if let Ok(header) = HeaderValue::from_str(&value) {
        response.headers_mut().append(header::SET_COOKIE, header);
    }
    response
}

fn set_cookie(response: &mut Response, name: &str, value: &str, max_age: u64, secure: bool) {
    let secure = if secure { "; Secure" } else { "" };
    let raw = format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}");
    if let Ok(header) = HeaderValue::from_str(&raw) {
        response.headers_mut().append(header::SET_COOKIE, header);
    }
}

fn clear_cookie(response: &mut Response, name: &str) {
    let raw = format!("{name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if let Ok(header) = HeaderValue::from_str(&raw) {
        response.headers_mut().append(header::SET_COOKIE, header);
    }
}

fn enqueue(sender: &UnboundedSender<DiscordJob>, job: DiscordJob) {
    if sender.send(job).is_err() {
        tracing::warn!("Discord job queue is closed");
    }
}

pub fn mentioned_events(line: &str, reply: &str) -> Vec<i64> {
    let mut ids = Vec::new();
    collect_ids(line, &mut ids);
    collect_ids(reply, &mut ids);
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub async fn events_to_refresh(conn: &mut Connection, line: &str, reply: &str) -> Vec<i64> {
    let mut ids = mentioned_events(line, reply);
    for public_id in public_ids_in(line).into_iter().chain(public_ids_in(reply)) {
        if let Ok(Some(event)) = store::event_by_public(conn, &public_id).await {
            ids.push(event.id);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn public_ids_in(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for marker in ["/events/", "event:"] {
        let mut rest = text;
        while let Some(pos) = rest.find(marker) {
            rest = &rest[pos + marker.len()..];
            if let Some(id) = crate::ids::parse_event_id(rest) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

fn collect_ids(text: &str, ids: &mut Vec<i64>) {
    let markers = ["/events/", "event:", "Updated event "];
    for marker in markers {
        let mut rest = text;
        while let Some(pos) = rest.find(marker) {
            rest = &rest[pos + marker.len()..];
            if crate::ids::parse_event_id(rest).is_some() {
                continue;
            }
            let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if let Ok(id) = digits.parse::<i64>()
                && id > 0
            {
                ids.push(id);
            }
        }
    }
}

fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn invite_url(client_id: &str) -> String {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        return String::new();
    }
    format!(
        "https://discord.com/api/oauth2/authorize?client_id={client_id}&permissions=326686174288&scope=bot%20applications.commands"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::percent_decode;
    use crate::schema;
    use crate::store::Connection;
    use diesel::prelude::*;
    use diesel_async::RunQueryDsl;

    #[tokio::test]
    async fn a_sign_in_page_shows_no_database_detail() {
        let err = OpError::Db(diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::UniqueViolation,
            Box::new(
                r#"duplicate key value violates unique constraint "google_accounts_pkey""#
                    .to_string(),
            ),
        ));
        let response = plain_error(err);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(!body.contains("google_accounts_pkey"), "{body}");
        assert!(body.contains("Something went wrong"), "{body}");
    }

    /// Inserts a scheduled event of `id` due to post now, and wakes the worker.
    async fn post_due(conn: &mut Connection, id: i64) {
        diesel::sql_query(format!(
                "INSERT INTO events (id, public_id, guild_id, channel_id, title, description, starts_at, \
                 duration_minutes, status, post_at, created_at, updated_at) VALUES \
                 ({id}, gen_random_uuid(), 1, 1, 'Raid {id}', '', now() + interval '1 day', 60, \
                 'scheduled', now() - interval '1 minute', now(), now())"
            ))
        .execute(conn)
        .await
        .unwrap();
        crate::tasks::wake();
    }

    async fn posted(conn: &mut Connection, id: i64) -> bool {
        schema::events::table
            .find(id)
            .select(schema::events::status)
            .first::<crate::values::EventStatus>(conn)
            .await
            .unwrap()
            == crate::values::EventStatus::Posted
    }

    async fn eventually(what: &str, mut done: impl AsyncFnMut() -> bool) {
        for _ in 0..300 {
            if done().await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("timed out waiting until {what}");
    }

    /// Ends the term of whoever holds `key`, as a lost database connection would.
    async fn cut_lock(admin: &mut Connection, key: i64) {
        #[derive(QueryableByName)]
        struct Holder {
            #[diesel(sql_type = diesel::sql_types::Integer)]
            pid: i32,
        }
        let holder: Holder = diesel::sql_query(format!(
            "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
             AND ((classid::bigint << 32) | objid::bigint) = {key}"
        ))
        .get_result(admin)
        .await
        .unwrap();
        diesel::sql_query(format!("SELECT pg_terminate_backend({})", holder.pid))
            .execute(admin)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_the_leader_runs_tasks_and_the_next_leader_takes_them_over() {
        use diesel_async::SimpleAsyncConnection;
        use std::sync::atomic::AtomicUsize;
        let mut conn = store::open_memory().await.unwrap();
        conn.batch_execute(
            "INSERT INTO guilds (id, name, timezone) VALUES (1, 'Test', 'UTC');
             INSERT INTO settings (guild_id) VALUES (1);
             INSERT INTO channels (id, guild_id, name, kind, position) VALUES (1, 1, 'events', 'text', 0);",
        )
        .await.unwrap();
        let db = store::pool_for(&mut conn).await.unwrap();
        let url = store::database_url().unwrap();
        // A key of its own, so test runs and a local Marian don't meet.
        let key = 0x7461_736b_0000_0000 | i64::from(uuid::Uuid::now_v7().as_u128() as u32);
        // Tasks each node's worker ran, counted as its term ends.
        let ran = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
        let node = |index: usize| {
            let status = crate::leader::Status::default();
            let (db, ran) = (db.clone(), ran[index].clone());
            let task = tokio::spawn(crate::leader::run(
                url.clone(),
                key,
                status.clone(),
                move |term| {
                    let (db, ran) = (db.clone(), ran.clone());
                    async move {
                        let count = spawn_tasks(db, Heartbeat::new(), term).await.unwrap_or(0);
                        ran.fetch_add(count, Ordering::SeqCst);
                    }
                },
            ));
            (status, task)
        };
        let (first, first_task) = node(0);
        eventually("the first node leads", async || first.leading()).await;
        let (second, second_task) = node(1);
        post_due(&mut conn, 1).await;
        eventually("the leader posts", async || posted(&mut conn, 1).await).await;
        post_due(&mut conn, 2).await;
        eventually("the leader posts again", async || {
            posted(&mut conn, 2).await
        })
        .await;
        assert!(first.leading() && !second.leading());

        let mut admin = store::connect(&url).await.unwrap();
        cut_lock(&mut admin, key).await;
        eventually("the first node steps down", async || !first.leading()).await;
        eventually("its worker stops", async || {
            ran[0].load(Ordering::SeqCst) > 0
        })
        .await;
        assert_eq!(
            ran[0].load(Ordering::SeqCst),
            2,
            "the leader ran both posts"
        );
        assert_eq!(ran[1].load(Ordering::SeqCst), 0, "a follower runs nothing");
        eventually("the second node takes over", async || second.leading()).await;
        post_due(&mut conn, 3).await;
        eventually("the new leader posts", async || posted(&mut conn, 3).await).await;
        cut_lock(&mut admin, key).await;
        eventually("its worker stops", async || {
            ran[1].load(Ordering::SeqCst) > 0
        })
        .await;
        assert_eq!(
            ran[1].load(Ordering::SeqCst),
            1,
            "only the post left for it"
        );

        let jobs: i64 = schema::discord_jobs::table
            .count()
            .get_result(&mut conn)
            .await
            .unwrap();
        assert_eq!(jobs, 6, "each post's sync and attend, once");
        first_task.abort();
        second_task.abort();
    }

    #[test]
    fn health_fails_once_the_task_worker_stalls() {
        let heartbeat = Heartbeat::new();
        let now = Utc::now().timestamp();
        assert!(!heartbeat.stale(now));
        assert!(!heartbeat.stale(now + TASKS_STALE_AFTER_SECS));
        assert!(heartbeat.stale(now + TASKS_STALE_AFTER_SECS + 5));
        heartbeat.0.store(now - 600, Ordering::Relaxed);
        assert!(heartbeat.stale(now));
        heartbeat.beat();
        assert!(!heartbeat.stale(now));
    }

    #[test]
    fn only_the_leader_minds_the_task_worker() {
        let heartbeat = Heartbeat::new();
        let later = Utc::now().timestamp() + TASKS_STALE_AFTER_SECS + 5;
        assert_eq!(
            liveness(true, &heartbeat, later).0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            liveness(false, &heartbeat, later),
            (StatusCode::OK, "ok: follower")
        );
        heartbeat.beat();
        let now = Utc::now().timestamp();
        assert_eq!(
            liveness(true, &heartbeat, now),
            (StatusCode::OK, "ok: leader")
        );
    }

    #[test]
    fn a_server_list_accepts_string_and_integer_permissions() {
        let current = r#"[{"id":"1","owner":false,"permissions":"40"}]"#;
        let legacy = r#"[{"id":"2","owner":false,"permissions":8,"permissions_new":"8"}]"#;
        let parsed = member_guilds(current).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].manages);
        let parsed = member_guilds(legacy).unwrap();
        assert_eq!(parsed[0].id, "2");
        assert!(parsed[0].manages);
        let plain = member_guilds(r#"[{"id":"3","owner":false,"permissions":0}]"#).unwrap();
        assert!(!plain[0].manages);
    }

    #[derive(Insertable)]
    #[diesel(table_name = schema::guilds)]
    struct SeedGuild<'a> {
        id: i64,
        name: &'a str,
        timezone: &'a str,
        discord_id: &'a str,
    }

    #[derive(Insertable)]
    #[diesel(table_name = schema::users)]
    struct SeedUser<'a> {
        discord_id: &'a str,
    }

    #[derive(Insertable)]
    #[diesel(table_name = schema::memberships)]
    struct SeedMembership<'a> {
        user_id: i64,
        guild_id: i64,
        name: &'a str,
        handle: &'a str,
        color: &'a str,
        reminders_enabled: bool,
        server_manager: bool,
    }

    #[test]
    fn a_member_payload_is_the_current_role_list() {
        assert_eq!(server_in_path("/servers/99/settings"), Some("99"));
        assert_eq!(server_in_path("/servers/99"), Some("99"));
        assert_eq!(server_in_path("/settings"), None);
        match fresh_roles(StatusCode::OK, r#"{"roles":["222","nope",""]}"#) {
            FreshRoles::Known(roles) => assert_eq!(roles, vec!["222".to_string()]),
            FreshRoles::Unavailable => panic!("expected the role ids"),
        }
        match fresh_roles(StatusCode::NOT_FOUND, "") {
            FreshRoles::Known(roles) => assert!(roles.is_empty()),
            FreshRoles::Unavailable => panic!("a missing member has no roles"),
        }
        assert!(matches!(
            fresh_roles(StatusCode::TOO_MANY_REQUESTS, ""),
            FreshRoles::Unavailable
        ));
        assert!(matches!(
            fresh_roles(StatusCode::OK, "not-json"),
            FreshRoles::Unavailable
        ));
    }

    #[test]
    fn a_member_lookup_is_reused_for_thirty_seconds() {
        let now = std::time::Instant::now();
        let mut roles = MemberRoles::default();
        assert!(!roles.fresh("99", "42", now));
        roles.remember("99", "42", now);
        assert!(roles.fresh("99", "42", now + std::time::Duration::from_secs(29)));
        assert!(!roles.fresh("99", "42", now + MEMBER_ROLES_TTL));
        roles.remember("7", "42", now);
        roles.forget_user("42");
        assert!(!roles.fresh("99", "42", now));
        assert!(!roles.fresh("7", "42", now));
        roles.remember("99", "42", now - MEMBER_ROLES_TTL);
        roles.remember("99", "8", now);
        assert_eq!(roles.fetched.len(), 1);
    }

    #[test]
    fn only_the_first_request_in_a_window_asks_discord() {
        let now = std::time::Instant::now();
        let mut roles = MemberRoles::default();
        assert!(roles.claim("99", "42", now), "the first request asks");
        assert!(
            !roles.claim("99", "42", now),
            "a request fired alongside it waits"
        );
        assert!(
            !roles.claim("99", "42", now + std::time::Duration::from_secs(29)),
            "so does a retry"
        );
        assert!(
            roles.claim("99", "42", now + MEMBER_ROLES_TTL),
            "the next window asks again"
        );
        assert!(roles.claim("7", "42", now), "each server is its own lookup");
    }

    #[test]
    fn notice_round_trip_and_event_ids() {
        let encoded = percent_encode("Posted Shore supper.");
        assert_eq!(percent_decode(&encoded), "Posted Shore supper.");
        let ids = mentioned_events("event:12", "Open /events/12. Updated event 4.");
        assert_eq!(ids, vec![4, 12]);
    }

    #[test]
    fn the_span_keeps_the_user_agent_and_the_client_address() {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, "MarianTest/1".parse().unwrap());
        assert_eq!(user_agent(&headers).as_deref(), Some("MarianTest/1"));
        headers.insert(header::USER_AGENT, "  ".parse().unwrap());
        assert_eq!(user_agent(&headers), None);
        let long = "a".repeat(300);
        headers.insert(header::USER_AGENT, HeaderValue::from_str(&long).unwrap());
        assert_eq!(user_agent(&headers).unwrap().chars().count(), 256);

        let peer = "10.0.0.8:443".parse().unwrap();
        headers.insert("x-real-ip", "203.0.113.5".parse().unwrap());
        headers.insert("x-forwarded-for", "1.2.3.4, 203.0.113.5".parse().unwrap());
        assert_eq!(
            client_ip(&headers, Some(peer)).as_deref(),
            Some("203.0.113.5")
        );

        headers.remove("x-real-ip");
        assert_eq!(client_ip(&headers, Some(peer)).as_deref(), Some("1.2.3.4"));

        headers.insert(
            "x-forwarded-for",
            "not-an-ip, 198.51.100.20".parse().unwrap(),
        );
        assert_eq!(
            client_ip(&headers, Some(peer)).as_deref(),
            Some("198.51.100.20")
        );

        headers.insert("x-forwarded-for", "[2001:db8::1]:443".parse().unwrap());
        assert_eq!(
            client_ip(&headers, Some(peer)).as_deref(),
            Some("2001:db8::1")
        );

        headers.remove("x-forwarded-for");
        assert_eq!(client_ip(&headers, Some(peer)).as_deref(), Some("10.0.0.8"));
        let mapped = "[::ffff:127.0.0.1]:9".parse().unwrap();
        assert_eq!(
            client_ip(&headers, Some(mapped)).as_deref(),
            Some("127.0.0.1")
        );
    }

    #[test]
    fn hashed_site_files_are_told_apart() {
        assert!(hashed_name("/pkg/marian.iucsWZX9RG8HB2_vQoyuAw.wasm"));
        assert!(hashed_name("/pkg/marian.p8RBG6uYGacG1M0EJS3XOg.js"));
        assert!(hashed_name("/pkg/marian.kcWcuR9ygyaOXPYiW0cpOw.css"));
        assert!(!hashed_name("/pkg/marian.wasm"));
        assert!(!hashed_name("/pkg/marian_bg.wasm"));
    }

    #[test]
    fn the_public_url_gives_its_origin() {
        assert_eq!(
            public_origin("https://marian.example.com/app/").as_deref(),
            Some("https://marian.example.com")
        );
        assert_eq!(
            public_origin(" http://localhost:8080 ").as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(public_origin(""), None);
        assert_eq!(public_origin("ftp://marian.example.com"), None);
    }

    #[tokio::test]
    async fn only_marian_itself_may_call_the_api_and_non_pages_run_nothing() {
        let mut conn = store::open_memory().await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AppState {
            db: store::pool_for(&mut conn).await.unwrap(),
            discord: tx,
            invite_url: String::new(),
            http: reqwest::Client::new(),
            client_id: String::new(),
            client_secret: String::new(),
            public_url: "https://marian.example.com/".into(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            bot_token: String::new(),
            member_roles: member_roles_cache(),
            members: crate::gateway::MemberView::default(),
            heartbeat: Heartbeat::new(),
            leader: crate::leader::Status::default(),
        };
        let pages = Router::new().route(
            "/page",
            get(|| async {
                (
                    [(header::CONTENT_SECURITY_POLICY, "from the shell")],
                    axum::response::Html("<p>hi</p>"),
                )
            }),
        );
        let app = router(state, pages);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::new();
        let csp = |response: &reqwest::Response| {
            response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .map(|v| v.to_str().unwrap().to_string())
        };
        let allowed = |response: &reqwest::Response| {
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .map(|v| v.to_str().unwrap().to_string())
        };

        let health = client
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(csp(&health).as_deref(), Some(NON_PAGE_POLICY));
        let refused = client
            .get(format!("http://{addr}/api/servers/1/events"))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            csp(&refused).as_deref(),
            Some(NON_PAGE_POLICY),
            "JSON errors too"
        );
        let page = client
            .get(format!("http://{addr}/page"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            csp(&page).as_deref(),
            Some("from the shell"),
            "a page keeps its own policy"
        );

        let own = client
            .get(format!("http://{addr}/healthz"))
            .header(header::ORIGIN, "https://marian.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(allowed(&own).as_deref(), Some("https://marian.example.com"));
        assert_eq!(
            own.headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .unwrap(),
            "true"
        );
        let foreign = client
            .get(format!("http://{addr}/healthz"))
            .header(header::ORIGIN, "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(allowed(&foreign), None);

        let preflight = client
            .request(
                axum::http::Method::OPTIONS,
                format!("http://{addr}/api/servers/1/events"),
            )
            .header(header::ORIGIN, "https://marian.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
            .send()
            .await
            .unwrap();
        assert!(
            preflight.status().is_success(),
            "answered before the login check: {}",
            preflight.status()
        );
        assert_eq!(
            allowed(&preflight).as_deref(),
            Some("https://marian.example.com")
        );
    }

    #[tokio::test]
    async fn site_files_go_out_precompressed_when_the_browser_takes_it() {
        let dir = std::env::temp_dir().join(format!("marian-pkg-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = "fn main() {} ".repeat(400);
        std::fs::write(dir.join("marian.wasm"), &plain).unwrap();
        std::fs::write(dir.join("marian.wasm.br"), b"brotli bytes").unwrap();

        let mut conn = store::open_memory().await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AppState {
            db: store::pool_for(&mut conn).await.unwrap(),
            discord: tx,
            invite_url: String::new(),
            http: reqwest::Client::new(),
            client_id: String::new(),
            client_secret: String::new(),
            public_url: String::new(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            bot_token: String::new(),
            member_roles: member_roles_cache(),
            members: crate::gateway::MemberView::default(),
            heartbeat: Heartbeat::new(),
            leader: crate::leader::Status::default(),
        };
        let app = router(state, Router::new().nest_service("/pkg", site_files(&dir)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        // No automatic decoding, so the bytes on the wire are what's checked.
        let client = reqwest::Client::builder()
            .no_gzip()
            .no_brotli()
            .build()
            .unwrap();
        let url = format!("http://{addr}/pkg/marian.wasm");
        let fetch = |encoding: &'static str| {
            let request = client.get(&url).header(header::ACCEPT_ENCODING, encoding);
            async move { request.send().await.unwrap() }
        };

        let br = fetch("gzip, br").await;
        assert_eq!(br.headers().get(header::CONTENT_ENCODING).unwrap(), "br");
        assert_eq!(br.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");
        let modified = br.headers().get(header::LAST_MODIFIED).cloned().unwrap();
        assert_eq!(
            br.bytes().await.unwrap().as_ref(),
            b"brotli bytes",
            "the stored copy, not compressed again"
        );

        // No .gz copy here: the plain file is compressed on the way instead.
        let gzip = fetch("gzip").await;
        assert_eq!(
            gzip.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        assert!(gzip.bytes().await.unwrap().len() < plain.len());

        let identity = fetch("identity").await;
        assert!(identity.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(identity.text().await.unwrap(), plain);

        let again = client
            .get(&url)
            .header(header::ACCEPT_ENCODING, "br")
            .header(header::IF_MODIFIED_SINCE, modified)
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);

        // A file with its content hash in the name is kept for good, compressed copy and all.
        std::fs::write(dir.join("marian.iucsWZX9RG8HB2_vQoyuAw.wasm"), &plain).unwrap();
        std::fs::write(
            dir.join("marian.iucsWZX9RG8HB2_vQoyuAw.wasm.br"),
            b"brotli bytes",
        )
        .unwrap();
        let hashed = client
            .get(format!(
                "http://{addr}/pkg/marian.iucsWZX9RG8HB2_vQoyuAw.wasm"
            ))
            .header(header::ACCEPT_ENCODING, "br")
            .send()
            .await
            .unwrap();
        assert_eq!(
            hashed.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            hashed.headers().get(header::CONTENT_ENCODING).unwrap(),
            "br"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn sign_in_is_required() {
        let mut conn = store::open_memory().await.unwrap();
        diesel::insert_into(schema::guilds::table)
            .values(&SeedGuild {
                id: 1,
                name: "Guild",
                timezone: "UTC",
                discord_id: "99",
            })
            .execute(&mut conn)
            .await
            .unwrap();
        store::insert_default_settings(&mut conn, 1).await.unwrap();
        let user_id = diesel::insert_into(schema::users::table)
            .values(&SeedUser { discord_id: "42" })
            .returning(schema::users::id)
            .get_result::<i64>(&mut conn)
            .await
            .unwrap();
        let membership_id = diesel::insert_into(schema::memberships::table)
            .values(&SeedMembership {
                user_id,
                guild_id: 1,
                name: "Nell",
                handle: "nell",
                color: "#1e3a6e",
                reminders_enabled: true,
                server_manager: true,
            })
            .returning(schema::memberships::id)
            .get_result::<i64>(&mut conn)
            .await
            .unwrap();
        store::insert_web_session(
            &mut conn,
            "session-token-value",
            "42",
            "Nell",
            1,
            membership_id,
            &[1],
            None,
        )
        .await
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AppState {
            db: store::pool_for(&mut conn).await.unwrap(),
            discord: tx,
            invite_url: "https://discord.com/oauth2/authorize?example".into(),
            http: reqwest::Client::new(),
            client_id: "123".into(),
            client_secret: "test-secret".into(),
            public_url: "http://127.0.0.1:8080".into(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            bot_token: String::new(),
            member_roles: member_roles_cache(),
            members: crate::gateway::MemberView::default(),
            heartbeat: Heartbeat::new(),
            leader: crate::leader::Status::default(),
        };
        let app = router(state, Router::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let deep = client
            .get(format!("http://{addr}/servers/99/settings"))
            .send()
            .await
            .unwrap();
        assert_eq!(deep.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            deep.headers().get(header::LOCATION).unwrap(),
            "/?next=%2Fservers%2F99%2Fsettings"
        );

        let mark = assets::mark();
        let picture = client
            .get(format!("http://{addr}{mark}"))
            .send()
            .await
            .unwrap();
        assert_eq!(picture.status(), StatusCode::OK);
        assert_eq!(
            picture.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(
            picture.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            picture
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
        let etag = picture
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let cached = client
            .get(format!("http://{addr}{mark}"))
            .header(header::IF_NONE_MATCH, &etag)
            .send()
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        let missing = client
            .get(format!("http://{addr}/static/missing.css"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let blocked = client
            .get(format!("http://{addr}/api/servers/99/settings"))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::UNAUTHORIZED);
        let blocked: serde_json::Value = blocked.json().await.unwrap();
        assert_eq!(blocked["redirect"], "/?next=%2Fservers%2F99%2Fsettings");

        let signed = |request: reqwest::RequestBuilder| {
            request.header(header::COOKIE, "marian_session=session-token-value")
        };
        let me: marian_types::Me = signed(client.get(format!("http://{addr}/api/me")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(me.name, "Nell");
        assert_eq!(me.servers[0].name, "Guild");

        let membership: marian_types::Membership =
            signed(client.get(format!("http://{addr}/api/servers/99/me")))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert_eq!(membership.name, "Nell");
        assert!(membership.reminders_enabled);
        assert!(membership.calendar_url.ends_with(".ics"));
        assert!(!membership.google.ready);

        let open = signed(client.get(format!("http://{addr}/api/servers/99/settings")))
            .send()
            .await
            .unwrap();
        assert_eq!(open.status(), StatusCode::OK);
        let mut settings: marian_types::Settings = open.json().await.unwrap();
        assert_eq!(settings.timezone, "UTC");
        settings.hour_24 = !settings.hour_24;
        settings.timezone = "Europe/Warsaw".into();
        let saved: marian_types::Done =
            signed(client.put(format!("http://{addr}/api/servers/99/settings")))
                .json(&settings)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert!(saved.location.is_none());
        let server: marian_types::Server =
            signed(client.get(format!("http://{addr}/api/servers/99")))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert_eq!(server.timezone, "Europe/Warsaw");
        assert_eq!(server.hour_24, settings.hour_24);

        settings.default_reminder_minutes = -1;
        let refused = signed(client.put(format!("http://{addr}/api/servers/99/settings")))
            .json(&settings)
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let drafts: marian_types::Paged<marian_types::EventSummary> =
            signed(client.get(format!("http://{addr}/api/servers/99/events?view=drafts")))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert_eq!(drafts.total, 0);

        let elsewhere = signed(client.get(format!("http://{addr}/api/servers/77/settings")))
            .send()
            .await
            .unwrap();
        assert_eq!(elsewhere.status(), StatusCode::NOT_FOUND);

        let missing = signed(client.get(format!("http://{addr}/api/servers/99/nowhere")))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let start = client
            .get(format!("http://{addr}/auth/discord?next=/events/3"))
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::SEE_OTHER);
        let location = start
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(location.starts_with("https://discord.com/api/oauth2/authorize?"));
        assert!(location.contains("scope=identify%20guilds"));
        assert!(location.contains("client_id=123"));
        assert!(!location.contains("test-secret"));
    }

    #[tokio::test]
    async fn google_callback_keeps_a_link_the_browser_did_not_start() {
        let mut conn = store::open_memory().await.unwrap();
        let user_id = store::ensure_user(&mut conn, "42").await.unwrap();
        let token = crate::google::begin_link(&mut conn, user_id).await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let db = store::pool_for(&mut conn).await.unwrap();
        let state = AppState {
            db: db.clone(),
            discord: tx,
            invite_url: String::new(),
            http: reqwest::Client::new(),
            client_id: String::new(),
            client_secret: String::new(),
            public_url: "https://marian.example".into(),
            google_client_id: "google-client".into(),
            google_client_secret: "google-secret".into(),
            bot_token: String::new(),
            member_roles: member_roles_cache(),
            members: crate::gateway::MemberView::default(),
            heartbeat: Heartbeat::new(),
            leader: crate::leader::Status::default(),
        };
        let app = router(state, Router::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let missed = client
            .get(format!(
                "http://{addr}/auth/google/callback?state={token}&error=access_denied"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(missed.status(), StatusCode::SEE_OTHER);
        let still = {
            let mut guard = db.get().await.unwrap();
            crate::google::claim_oauth(&mut guard, &token)
                .await
                .unwrap()
        };
        assert_eq!(still, Some(user_id));

        let open = client
            .get(format!("http://{addr}/auth/google/start/{token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(open.status(), StatusCode::SEE_OTHER);
        let location = open
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(location.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(location.contains(&token));
        let set = open
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set.starts_with(&format!("marian_google={token}.")));
    }

    /// An MCP client finds the OAuth server from `/mcp`'s 401, registers,
    /// has the person allow it, swaps the code for a token, and then works
    /// with events as them. The token opens nothing but `/mcp`.
    #[tokio::test]
    async fn an_mcp_client_signs_in_and_works_with_events() {
        use base64::Engine;
        use diesel_async::SimpleAsyncConnection;
        use serde_json::{Value, json};
        use sha2::Digest;

        let mut conn = store::open_memory().await.unwrap();
        conn.batch_execute(
            "
            INSERT INTO guilds (id, name, timezone, discord_id) VALUES (1, 'Guild', 'Europe/Warsaw', '99');
            INSERT INTO settings (guild_id) VALUES (1);
            INSERT INTO channels (id, guild_id, name, kind, position) VALUES (1, 1, 'events', 'text', 0);
            INSERT INTO users (id, discord_id) OVERRIDING SYSTEM VALUE VALUES (1, '42');
            INSERT INTO memberships (id, user_id, guild_id, name, handle, color, reminders_enabled, server_manager)
            VALUES (1, 1, 1, 'Nell', 'nell', '#112233', true, true);
            ",
        )
        .await
        .unwrap();
        store::seed_attendance(&mut conn, 1).await.unwrap();
        store::insert_web_session(&mut conn, "browser-token", "42", "Nell", 1, 1, &[1], None)
            .await
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AppState {
            db: store::pool_for(&mut conn).await.unwrap(),
            discord: tx,
            invite_url: String::new(),
            http: reqwest::Client::new(),
            client_id: "123".into(),
            client_secret: "test-secret".into(),
            public_url: "https://marian.example.com".into(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            bot_token: String::new(),
            member_roles: member_roles_cache(),
            members: crate::gateway::MemberView::default(),
            heartbeat: Heartbeat::new(),
            leader: crate::leader::Status::default(),
        };
        let app = router(state, Router::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let at = |path: &str| format!("http://{addr}{path}");
        let location = |response: &reqwest::Response| {
            response
                .headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };
        let browser = "marian_session=browser-token";

        // Where to sign in.
        let refused = client
            .post(at("/mcp"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            refused.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer resource_metadata=\"https://marian.example.com/.well-known/oauth-protected-resource\""
        );
        let resource: Value = client
            .get(at("/.well-known/oauth-protected-resource"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resource["resource"], "https://marian.example.com/mcp");
        let metadata: Value = client
            .get(at("/.well-known/oauth-authorization-server"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            metadata["registration_endpoint"],
            "https://marian.example.com/oauth/register"
        );
        assert_eq!(
            metadata["code_challenge_methods_supported"],
            json!(["S256"])
        );

        // Registering.
        let bad = client
            .post(at("/oauth/register"))
            .json(&json!({ "redirect_uris": ["http://evil.example/cb"] }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let registered = client
            .post(at("/oauth/register"))
            .header(header::ORIGIN, "https://inspector.example")
            .json(&json!({ "redirect_uris": ["http://localhost:9999/cb"], "client_name": "Test <client>" }))
            .send()
            .await
            .unwrap();
        assert_eq!(registered.status(), StatusCode::CREATED);
        assert_eq!(
            registered
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://inspector.example"
        );
        let registered: Value = registered.json().await.unwrap();
        let client_id = registered["client_id"].as_str().unwrap().to_string();

        // Allowing it.
        let verifier = "a-verifier-long-enough-to-pass-for-pkce-0123456789";
        let challenge =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier));
        let authorize = |redirect: &str| {
            let url = format!(
                "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={}&code_challenge={challenge}&code_challenge_method=S256&state=xyz",
                crate::auth::encode(redirect)
            );
            client.get(at(&url)).send()
        };
        let elsewhere = authorize("http://localhost:9999/other").await.unwrap();
        assert_eq!(elsewhere.status(), StatusCode::BAD_REQUEST);
        let asked = authorize("http://localhost:9999/cb").await.unwrap();
        assert_eq!(asked.status(), StatusCode::SEE_OTHER);
        let consent = location(&asked);
        assert!(consent.starts_with("/oauth/consent?request="));
        let request = consent
            .trim_start_matches("/oauth/consent?request=")
            .to_string();
        let signed_out = client.get(at(&consent)).send().await.unwrap();
        assert_eq!(
            location(&signed_out),
            format!("/auth/discord?next=%2Foauth%2Fconsent%3Frequest%3D{request}")
        );
        let page = client
            .get(at(&consent))
            .header(header::COOKIE, browser)
            .send()
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let page = page.text().await.unwrap();
        assert!(page.contains("Connect Test &lt;client&gt; to Marian?"));
        assert!(page.contains("<strong>localhost</strong>"));
        let unsigned = client
            .post(at("/oauth/consent"))
            .form(&[("request", request.as_str()), ("decision", "allow")])
            .send()
            .await
            .unwrap();
        assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
        // Allowing it goes by way of Discord, to check who it is and get the
        // client a grant of its own.
        let allow = |request: String| {
            client
                .post(at("/oauth/consent"))
                .header(header::COOKIE, browser)
                .form(&[("request", request), ("decision", "allow".into())])
                .send()
        };
        let through_discord = |response: &reqwest::Response, request: &str| {
            let discord = reqwest::Url::parse(&location(response)).unwrap();
            assert_eq!(discord.host_str(), Some("discord.com"));
            let asks: HashMap<_, _> = discord.query_pairs().into_owned().collect();
            assert_eq!(asks["prompt"], "none");
            assert_eq!(
                asks["redirect_uri"],
                "https://marian.example.com/auth/discord/callback"
            );
            let check = asks["state"].clone();
            let held = response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|value| {
                    value
                        .to_str()
                        .unwrap()
                        .starts_with(&format!("marian_mcp_oauth={check}.{request};"))
                });
            assert!(held, "{response:?}");
            check
        };
        let allowed = allow(request.clone()).await.unwrap();
        let check = through_discord(&allowed, &request);
        let returned = |check: &str, request: &str, query: &str| {
            client
                .get(at(&format!("/auth/discord/callback?{query}")))
                .header(
                    header::COOKIE,
                    format!("{browser}; marian_mcp_oauth={check}.{request}"),
                )
                .send()
        };
        // Another state is a browser sign-in's to answer, not this one's.
        let stray = returned(
            &check,
            &request,
            "state=0123456789abcdef0123&error=access_denied",
        )
        .await
        .unwrap();
        assert_eq!(location(&stray), "/");
        // Discord isn't reachable from tests: this is what its answer leaves.
        let grant = store::DiscordGrant {
            access: "discord-access".into(),
            refresh: "discord-refresh".into(),
            // Whole seconds: Postgres keeps microseconds, a Linux clock nanoseconds.
            expires_at: "2030-01-01T00:00:00Z".parse().unwrap(),
        };
        let code = "c0dec0dec0dec0dec0dec0dec0dec0de".to_string();
        assert!(
            store::approve_mcp_authorization(
                &mut conn,
                &request,
                &code,
                "browser-token",
                &grant,
                Utc::now()
            )
            .await
            .unwrap()
        );

        // Turned down at Discord, a second time round.
        let again = authorize("http://localhost:9999/cb").await.unwrap();
        let second = location(&again)
            .trim_start_matches("/oauth/consent?request=")
            .to_string();
        let allowed = allow(second.clone()).await.unwrap();
        let check = through_discord(&allowed, &second);
        let refused = returned(
            &check,
            &second,
            &format!("state={check}&error=access_denied"),
        )
        .await
        .unwrap();
        let back = reqwest::Url::parse(&location(&refused)).unwrap();
        assert_eq!(back.path(), "/cb");
        let params: HashMap<_, _> = back.query_pairs().into_owned().collect();
        assert_eq!(params["error"], "access_denied");
        assert_eq!(params["state"], "xyz");
        assert!(
            refused
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|value| value.to_str().unwrap().starts_with("marian_mcp_oauth=;"))
        );

        // The token.
        let exchange = |verifier: &str| {
            client
                .post(at("/oauth/token"))
                .form(&[
                    ("grant_type", "authorization_code"),
                    ("code", code.as_str()),
                    ("redirect_uri", "http://localhost:9999/cb"),
                    ("client_id", client_id.as_str()),
                    ("code_verifier", verifier),
                ])
                .send()
        };
        let token: Value = exchange(verifier).await.unwrap().json().await.unwrap();
        assert_eq!(token["token_type"], "Bearer");
        let access = token["access_token"].as_str().unwrap().to_string();
        let replayed = exchange(verifier).await.unwrap();
        assert_eq!(replayed.status(), StatusCode::BAD_REQUEST);

        // The client's sign-in holds its own grant and re-reads the servers
        // on its first request. Tests don't ask Discord, so it lets go of it.
        let session = store::web_session(&mut conn, &access)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.grant, Some(grant));
        assert_eq!(
            session.guilds_checked_at,
            chrono::DateTime::<Utc>::UNIX_EPOCH
        );
        store::set_session_grant(&mut conn, &access, None)
            .await
            .unwrap();

        // It isn't a browser sign-in.
        let as_cookie = client
            .get(at("/api/me"))
            .header(header::COOKIE, format!("marian_session={access}"))
            .send()
            .await
            .unwrap();
        assert_eq!(as_cookie.status(), StatusCode::UNAUTHORIZED);

        // Working with events.
        let rpc = |id: i64, method: &str, params: Value| {
            client
                .post(at("/mcp"))
                .bearer_auth(&access)
                .json(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
                .send()
        };
        let call = async |name: &str, arguments: Value| -> Value {
            let reply: Value = rpc(
                1,
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
            reply["result"].clone()
        };
        let hello: Value = rpc(1, "initialize", json!({ "protocolVersion": "2025-06-18" }))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
        let noted = client
            .post(at("/mcp"))
            .bearer_auth(&access)
            .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .send()
            .await
            .unwrap();
        assert_eq!(noted.status(), StatusCode::ACCEPTED);
        let listed: Value = rpc(2, "tools/list", json!({}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 24);

        let servers = call("list_servers", json!({})).await;
        assert_eq!(servers["structuredContent"]["servers"][0]["id"], "99");
        let server = call("get_server", json!({ "server": "99" })).await;
        assert_eq!(server["structuredContent"]["timezone"], "Europe/Warsaw");
        assert_eq!(server["structuredContent"]["channels"][0]["name"], "events");

        // A new event mentions whom its channel's default does: here the server's.
        conn.batch_execute("UPDATE settings SET mention_everyone = true WHERE guild_id = 1")
            .await
            .unwrap();
        let created = call(
            "create_event",
            json!({ "server": "99", "title": "Raid night", "start": "2030-01-10T19:00", "channel": "#events" }),
        )
        .await;
        assert_eq!(created["isError"], false, "{created}");
        let event = created["structuredContent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(created["structuredContent"]["status"], "draft");
        assert_eq!(created["structuredContent"]["mention_everyone"], true);
        // 19:00 in Warsaw, in winter.
        assert_eq!(
            created["structuredContent"]["starts_at"],
            "2030-01-10T18:00:00Z"
        );

        // With no channel named, it goes where they last made one: not the
        // server's default channel, nor the first listed.
        conn.batch_execute(
            "INSERT INTO channels (id, guild_id, name, kind, position) VALUES (2, 1, 'lobby', 'text', -1);
             UPDATE settings SET default_channel_id = 2 WHERE guild_id = 1;",
        )
        .await
        .unwrap();
        let unnamed = call(
            "create_event",
            json!({ "server": "99", "title": "Spare night", "start": "2030-01-11T19:00" }),
        )
        .await;
        assert_eq!(
            unnamed["structuredContent"]["channel"], "events",
            "{unnamed}"
        );
        let spare = unnamed["structuredContent"]["id"].as_str().unwrap();
        let removed = call("delete_event", json!({ "server": "99", "event": spare })).await;
        assert_eq!(removed["isError"], false, "{removed}");

        let changed = call(
            "update_event",
            json!({ "server": "99", "event": event, "title": "Raid night (moved)", "duration_minutes": 90 }),
        )
        .await;
        assert_eq!(changed["structuredContent"]["title"], "Raid night (moved)");
        assert_eq!(changed["structuredContent"]["duration_minutes"], 90);
        let drafts = call("list_events", json!({ "server": "99", "view": "drafts" })).await;
        assert_eq!(drafts["structuredContent"]["items"][0]["id"], event);
        let read = call("get_event", json!({ "server": "99", "event": event })).await;
        assert_eq!(
            read["structuredContent"]["event"]["title"],
            "Raid night (moved)"
        );

        let elsewhere = call("get_server", json!({ "server": "12345" })).await;
        assert_eq!(elsewhere["isError"], true);
        let deleted = call("delete_event", json!({ "server": "99", "event": event })).await;
        assert_eq!(deleted["isError"], false, "{deleted}");
        let gone = call("get_event", json!({ "server": "99", "event": event })).await;
        assert_eq!(gone["isError"], true);

        // A routine whose poll waits for someone to confirm its day.
        let nell = crate::api::Viewer {
            token: "browser-token".into(),
            discord_user_id: "42".into(),
            user_id: 1,
            display_name: "Nell".into(),
            guild_id: 1,
            membership_id: 1,
            allowed: vec![1],
            notice: None,
        };
        let events_channel = crate::api::channels(&mut conn, &nell).await.unwrap()[0]
            .id
            .clone();
        let step = |kind: &str, channel: Option<String>| marian_types::RoutineStep {
            kind: kind.into(),
            channel_id: channel,
            role_ids: Vec::new(),
        };
        let made = crate::api::create_routine(
            &mut conn,
            &nell,
            &marian_types::RoutineDraft {
                channel_id: events_channel.clone(),
                title: "Weekly raid".into(),
                duration_minutes: 120,
                start_time: "19:00".into(),
                poll_weekday: 0,
                poll_time: "00:00".into(),
                lock_weekday: 6,
                lock_time: "23:59".into(),
                days: (0..7).collect(),
                steps: Some(vec![
                    step("poll", None),
                    step("approval", Some(events_channel)),
                    step("post", None),
                ]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let routine = made
            .done
            .location
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();
        let on = |view: &Value| -> Vec<u64> {
            view["run"]["days"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|day| day["on"] == true)
                .map(|day| day["n"].as_u64().unwrap())
                .collect()
        };

        let routines = call("list_routines", json!({ "server": "99" })).await;
        assert_eq!(routines["structuredContent"]["routines"][0]["id"], routine);
        let at_routine = json!({ "server": "99", "routine": routine });
        let shown = call("get_routine", at_routine.clone()).await;
        assert_eq!(shown["structuredContent"]["title"], "Weekly raid");
        let days = call(
            "set_routine_days",
            json!({ "server": "99", "routine": routine, "days": [1, 3], "scope": "this_week" }),
        )
        .await;
        assert_eq!(on(&days["structuredContent"]), [1, 3], "{days}");
        let voted = call(
            "vote_routine",
            json!({ "server": "99", "routine": routine, "day": 3 }),
        )
        .await;
        assert_eq!(voted["isError"], false, "{voted}");
        let none_yet = call("pending_approvals", json!({ "server": "99" })).await;
        assert_eq!(none_yet["structuredContent"]["waiting"], json!([]));

        // The poll closes and waits for its day to be confirmed.
        conn.batch_execute("UPDATE routine_runs SET locks_at = now() - interval '1 minute'")
            .await
            .unwrap();
        crate::logic::maintain_routines(&mut conn, 1, Utc::now())
            .await
            .unwrap();
        let waiting = call("pending_approvals", json!({ "server": "99" })).await;
        let waiting = &waiting["structuredContent"]["waiting"];
        assert_eq!(waiting.as_array().unwrap().len(), 1, "{waiting}");
        assert_eq!(waiting[0]["id"], routine);
        assert_eq!(waiting[0]["approval"]["winner"], 3);
        let unsaid = call("decide_routine", at_routine.clone()).await;
        assert_eq!(unsaid["isError"], true, "a missing day isn't a skip");
        let decided = call(
            "decide_routine",
            json!({ "server": "99", "routine": routine, "day": 3 }),
        )
        .await;
        assert_eq!(decided["isError"], false, "{decided}");
        assert_eq!(decided["structuredContent"]["approval"], Value::Null);
        let answered = call("pending_approvals", json!({ "server": "99" })).await;
        assert_eq!(answered["structuredContent"]["waiting"], json!([]));
        let stopped = call("stop_routine", at_routine.clone()).await;
        assert_eq!(stopped["structuredContent"]["active"], false, "{stopped}");
        let restarted = call("restart_routine", at_routine).await;
        assert_eq!(
            restarted["structuredContent"]["active"], true,
            "{restarted}"
        );

        // A poll goes up, takes a vote, closes, reopens, changes and goes.
        let days_ahead = |days: i64| {
            (Utc::now() + chrono::Duration::days(days))
                .format("%Y-%m-%dT%H:%M")
                .to_string()
        };
        let made = call(
            "create_poll",
            json!({ "server": "99", "title": "Snacks", "options": ["Chips", "Fruit"], "closes": days_ahead(2) }),
        )
        .await;
        assert_eq!(made["isError"], false, "{made}");
        let poll = made["structuredContent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let at_poll = json!({ "server": "99", "poll": poll });
        let voted = call(
            "vote_poll",
            json!({ "server": "99", "poll": poll, "option": "chips" }),
        )
        .await;
        assert_eq!(
            voted["structuredContent"]["options"][0]["votes"], 1,
            "{voted}"
        );
        assert_eq!(voted["structuredContent"]["options"][0]["mine"], true);
        let listed = call("list_polls", json!({ "server": "99" })).await;
        assert_eq!(
            listed["structuredContent"]["polls"][0]["voters"], 1,
            "{listed}"
        );
        let closed = call("close_poll", at_poll.clone()).await;
        assert_eq!(closed["structuredContent"]["closed"], true, "{closed}");
        let late = call(
            "vote_poll",
            json!({ "server": "99", "poll": poll, "option": "Fruit" }),
        )
        .await;
        assert_eq!(late["isError"], true, "a closed poll takes no votes");
        let reopened = call(
            "reopen_poll",
            json!({ "server": "99", "poll": poll, "closes": days_ahead(5) }),
        )
        .await;
        assert_eq!(reopened["structuredContent"]["closed"], false, "{reopened}");
        let changed = call(
            "update_poll",
            json!({ "server": "99", "poll": poll, "options": ["Fruit", "Chips", "Cake"] }),
        )
        .await;
        let options = &changed["structuredContent"]["options"];
        assert_eq!(options[1]["label"], "Chips", "{changed}");
        assert_eq!(options[1]["votes"], 1, "Chips kept its vote");
        assert_eq!(options.as_array().unwrap().len(), 3);
        let deleted = call("delete_poll", at_poll.clone()).await;
        assert_eq!(
            deleted["structuredContent"]["deleted"],
            poll.as_str(),
            "{deleted}"
        );
        let gone = call("get_poll", at_poll).await;
        assert_eq!(gone["isError"], true);

        // The member sees the app among their connected apps and signs it out.
        let apps = |cookie: &'static str| {
            client
                .get(at("/api/me/apps"))
                .header(header::COOKIE, cookie)
                .send()
        };
        let listed: Value = apps(browser).await.unwrap().json().await.unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
        assert_eq!(listed[0]["id"], client_id.as_str());
        assert!(listed[0]["name"].as_str().unwrap().starts_with("Test"));
        let by_token = client
            .get(at("/api/me/apps"))
            .bearer_auth(&access)
            .send()
            .await
            .unwrap();
        assert_eq!(by_token.status(), StatusCode::UNAUTHORIZED);
        let disconnect = || {
            client
                .delete(at(&format!("/api/me/apps/{client_id}")))
                .header(header::COOKIE, browser)
                .header(header::ORIGIN, "https://marian.example.com")
                .send()
        };
        assert_eq!(disconnect().await.unwrap().status(), StatusCode::OK);
        let after = rpc(2, "tools/list", json!({})).await.unwrap();
        assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
        let listed: Value = apps(browser).await.unwrap().json().await.unwrap();
        assert_eq!(listed, json!([]));
        assert_eq!(disconnect().await.unwrap().status(), StatusCode::NOT_FOUND);
    }
}
