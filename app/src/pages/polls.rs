//! Polls: a question with options people vote on, by button in Discord or
//! here, until it closes. A closed poll's Discord message shows the results.
//!
//! A poll's page is laid out like an event's, and a new poll looks the way it
//! will once posted: each detail changes in place, behind a pencil.

use chrono::TimeZone;
use leptos::prelude::*;
use marian_types as dto;

use crate::api::path;
use crate::cache::{self, Ready, when};
use crate::format::{self, Clock, clock_of};
use crate::widgets::{
    ActionButton, FocusBack, LeaveGuard, RoleCombo, TallyRow, clicked_inside, escape,
    focus_when_shown, mention_search, name_lines, pencil, role_names, tally,
};
use crate::{A, api, base, client, title};

/// The most options a poll takes, as the server allows.
const MAX_OPTIONS: usize = 10;

/// The color of a poll's Discord message.
const POLL_COLOR: &str = "#1e3a6e";

#[component]
pub fn Polls() -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let membership = cache::listen(cache::membership_scope(), cache::server_key);
    let polls = cache::listen(cache::polls_scope(), cache::server_key);
    when(
        move || (server.get(), membership.get(), polls.get()).ready(),
        move |(server, membership, rows)| {
            let base = base();
            let clock = clock_of(&server);
            // Laid out as the events list is: open polls closing soonest first,
            // then the latest closed ones.
            let lines = rows
                .iter()
                .cloned()
                .map(|row| {
                    let href = format!("{base}/polls/{}", row.id);
                    let stripe = crate::paint("stripe", POLL_COLOR.to_string());
                    let status = if row.closed { "Closed" } else { "Open" };
                    view! {
                        <tr>
                            <td class="event-title">{stripe}
                                <A href=href>{row.title}</A>
                            </td>
                            <td class="fit">"#"{row.channel}</td>
                            <td class="fit">{clock.when(row.closes_at)}</td>
                            <td class="fit">{row.voters}</td>
                            <td class="fit"><span class="badge">{status}</span></td>
                        </tr>
                    }
                })
                .collect_view();
            let empty = rows.is_empty().then(|| {
                let note = if membership.can_create_event {
                    "Ask a channel something with New poll."
                } else {
                    "Polls show up here once someone asks one."
                };
                view! {
                    <tr><td colspan="5" class="empty-row"><strong>"No polls yet."</strong>" "{note}</td></tr>
                }
            });
            title("Polls");
            view! {
                <div class="page-head">
                    <div><h1>"Polls"</h1></div>
                    {membership.can_create_event.then(|| view! {
                        <A href=format!("{base}/polls/new") attr:class="primary">"New poll"</A>
                    })}
                </div>
                <div class="sheet">
                    <table>
                        <thead>
                            <tr>
                                <th>"Question"</th>
                                <th class="fit">"Channel"</th>
                                <th class="fit">"Closes"</th>
                                <th class="fit">"Votes"</th>
                                <th class="fit">"Status"</th>
                            </tr>
                        </thead>
                        <tbody>{lines}{empty}</tbody>
                    </table>
                </div>
            }
        },
    )
}

/// "Closes Mon, Dec 21 · 20:00", or when it closed.
fn closing(clock: &Clock, at: &chrono::DateTime<chrono::Utc>, closed: bool) -> String {
    if closed {
        format!("Closed {}", clock.when(*at))
    } else {
        format!("Closes {}", clock.when(*at))
    }
}

fn voted(voters: i64) -> String {
    match voters {
        0 => "No votes yet".to_string(),
        1 => "1 person voted".to_string(),
        n => format!("{n} people voted"),
    }
}

/// The poll a page shows, and where changes to it go: a new poll is kept in
/// the browser until it's posted, and a saved one sends each change at once.
#[derive(Clone, Copy)]
struct Shown {
    poll: Signal<dto::PollView>,
    /// A new poll, which takes the changes instead of the server.
    local: Option<RwSignal<dto::PollView>>,
    clock: Clock,
    channels: StoredValue<Vec<dto::Channel>>,
    roles: StoredValue<Vec<dto::Role>>,
    /// Something was set since the page opened, so leaving would lose it.
    dirty: RwSignal<bool>,
}

/// One detail's change: whether it's on its way, and why it failed.
#[derive(Clone, Copy)]
struct Change {
    shown: Shown,
    busy: RwSignal<bool>,
    problem: RwSignal<String>,
}

impl Change {
    fn new(shown: Shown) -> Self {
        Self {
            shown,
            busy: RwSignal::new(false),
            problem: RwSignal::new(String::new()),
        }
    }

    /// Makes the change: in the browser for a new poll, or by sending the
    /// whole poll with it for a saved one. `undo` runs when the server says no.
    fn send(
        self,
        edit: impl FnOnce(&mut dto::PollView),
        done: impl FnOnce() + 'static,
        undo: impl FnOnce() + 'static,
    ) {
        self.problem.set(String::new());
        if let Some(local) = self.shown.local {
            local.update(edit);
            self.shown.dirty.set(true);
            done();
            return;
        }
        let mut next = self.shown.poll.get_untracked();
        edit(&mut next);
        let body = draft_from(&next, &self.shown.clock);
        let server = cache::server_now();
        let url = path::poll(&server, &next.id);
        let queries = cache::client();
        let Change { busy, problem, .. } = self;
        busy.set(true);
        client::spawn(async move {
            let answer = api::send::<dto::Done, _>("PUT", &url, Some(&body)).await;
            busy.try_set(false);
            match answer {
                Ok(_) => {
                    done();
                    cache::refresh_in(queries, &server);
                }
                Err(failure) => {
                    undo();
                    problem.try_set(failure.message);
                }
            }
        });
    }

    fn fail(self, message: &str) {
        self.problem.set(message.to_string());
    }

    fn error(self) -> impl IntoView {
        move || {
            let text = self.problem.get();
            (!text.is_empty())
                .then(|| view! { <p class="error inline-error" role="alert">{text}</p> })
        }
    }

    fn actions(self, cancel: impl Fn() + Copy + Send + Sync + 'static) -> impl IntoView {
        view! {
            <div class="inline-actions">
                <button type="submit" class="primary" disabled=move || self.busy.get()>"Save"</button>
                <button type="button" class="ghost" on:click=move |_| cancel()>"Cancel"</button>
            </div>
        }
    }
}

/// A new poll, laid out as its page will be. Nothing goes to Discord until
/// Post poll; until then every change stays here.
#[component]
pub fn NewPoll() -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let membership = cache::listen(cache::membership_scope(), cache::server_key);
    let channels = cache::listen(cache::channels_scope(), cache::server_key);
    let roles = cache::listen(cache::roles_scope(), cache::server_key);
    // The draft lives in this page, so a refresh must not redraw it.
    cache::when_once(
        move || (server.get(), membership.get(), channels.get(), roles.get()).ready(),
        move |(server, membership, channels, roles)| {
            let clock = clock_of(&server);
            let first = super::starting_channel(&channels, &membership);
            // Who it mentions starts from its channel's default.
            let notify = first
                .map(|channel| channel.notify.clone())
                .unwrap_or_default();
            // Two days from now, in the evening.
            let closes_at = (clock.day(format::now()) + chrono::Duration::days(2))
                .and_hms_opt(20, 0, 0)
                .and_then(|at| clock.tz.from_local_datetime(&at).earliest())
                .map(|at| at.with_timezone(&chrono::Utc))
                .unwrap_or_else(|| format::now() + chrono::Duration::days(2));
            let local = RwSignal::new(dto::PollView {
                id: String::new(),
                title: String::new(),
                description: String::new(),
                channel: first
                    .map(|channel| channel.name.clone())
                    .unwrap_or_default(),
                channel_id: first.map(|channel| channel.id.clone()).unwrap_or_default(),
                closes_at,
                closed: false,
                multiple: true,
                mention_everyone: notify.everyone,
                mention_role_ids: notify.role_ids,
                restrict_role_ids: Vec::new(),
                options: Vec::new(),
                voters: 0,
                created_by: "You".into(),
                posted: false,
                can_manage: true,
                can_vote: false,
            });
            let rows = Rows::new(&[]);
            let poll = Signal::derive(move || {
                let mut poll = local.get();
                poll.options = rows.options();
                poll
            });
            let shown = Shown {
                poll,
                local: Some(local),
                clock,
                channels: StoredValue::new(channels),
                roles: StoredValue::new(roles),
                dirty: RwSignal::new(false),
            };
            title("New poll");
            let options = view! {
                <section>
                    <div class="section-head">
                        <h2>"Options"</h2>
                    </div>
                    <div class="panel poll">
                        <div class="poll-part">{option_rows(rows, shown.dirty)}</div>
                    </div>
                </section>
            };
            let parts = Parts {
                actions: post_button(shown).into_any(),
                notice: view! {
                    <p class="notice info">"Not posted yet. Nothing goes to Discord until you post it."</p>
                }
                .into_any(),
                options: options.into_any(),
                status: view! { <p>"Not posted yet"</p> }.into_any(),
                localize: super::event::localize_note(&server),
            };
            view! {
                <LeaveGuard dirty=shown.dirty/>
                {page(shown, parts)}
            }
        },
    )
}

/// Posts the new poll, once it has a question, a channel, and two options.
fn post_button(shown: Shown) -> impl IntoView {
    let problem = RwSignal::new(String::new());
    let go = client::use_go();
    let posting = client::action(move |draft: &dto::PollDraft| {
        let draft = draft.clone();
        let url = path::polls(&cache::server_now());
        let go = go.clone();
        async move {
            match api::send::<dto::Done, _>("POST", &url, Some(&draft)).await {
                Ok(done) => {
                    shown.dirty.try_set(false);
                    client::toast("Poll posted.");
                    if let Some(to) = done.location {
                        go(&to);
                    }
                }
                Err(failure) => {
                    problem.try_set(failure.message);
                }
            }
        }
    });
    let post = move |_| {
        problem.set(String::new());
        let poll = shown.poll.get_untracked();
        // Blank rows are left out rather than refused.
        let mut draft = draft_from(&poll, &shown.clock);
        draft
            .options
            .retain(|option| !option.label.trim().is_empty());
        let missing = if draft.title.trim().is_empty() {
            Some("Ask a question first.")
        } else if draft.channel_id.is_empty() {
            Some("Pick a channel first.")
        } else if draft.options.len() < 2 {
            Some("Give the poll at least two options.")
        } else {
            None
        };
        match missing {
            Some(missing) => problem.set(missing.into()),
            None => {
                posting.dispatch(draft);
            }
        }
    };
    view! {
        <button type="button" class="primary" disabled=move || posting.pending().get() on:click=post>"Post poll"</button>
        {move || {
            let text = problem.get();
            (!text.is_empty()).then(|| view! { <p class="error inline-error" role="alert">{text}</p> })
        }}
    }
}

#[component]
pub fn PollPage() -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let poll = cache::listen(cache::poll_scope(), cache::event_key);
    let channels = cache::listen(cache::channels_scope(), cache::server_key);
    let roles = cache::listen(cache::roles_scope(), cache::server_key);
    // The page is drawn once for the poll, and its parts follow `live`, so a
    // vote coming in redraws the votes and not a detail being changed.
    let opened = move || poll.get().map(|result| result.map(|poll| poll.id));
    when(
        move || (server.get(), opened(), channels.get(), roles.get()).ready(),
        move |(server, _, channels, roles)| {
            let Some(Ok(first)) = poll.get_untracked() else {
                return ().into_any();
            };
            let live = Memo::new(move |previous: Option<&dto::PollView>| match poll.get() {
                Some(Ok(poll)) => poll,
                _ => previous.cloned().unwrap_or_else(|| first.clone()),
            });
            let clock = clock_of(&server);
            let server_id = cache::server_now();
            title(live.with_untracked(|poll| poll.title.clone()));
            Effect::new(move |_| title(live.with(|poll| poll.title.clone())));
            let shown = Shown {
                poll: live.into(),
                local: None,
                clock,
                channels: StoredValue::new(channels),
                roles: StoredValue::new(roles),
                dirty: RwSignal::new(false),
            };
            let reopening = RwSignal::new(false);
            let manage = Memo::new(move |_| {
                live.with(|poll| (poll.id.clone(), poll.closed, poll.can_manage))
            });
            let sid = server_id.clone();
            let actions = move || {
                let (id, closed, can_manage) = manage.get();
                can_manage.then(|| {
                    let close_or_reopen = if closed {
                        view! {
                            <button type="button" class="ghost" on:click=move |_| reopening.update(|open| *open = !*open)>"Reopen"</button>
                        }
                        .into_any()
                    } else {
                        view! {
                            <ActionButton method="POST" url=path::poll_close(&sid, &id) label="Close now" class="ghost"
                                confirm="Close this poll now? Its Discord message shows the results." done="Poll closed." popover=true/>
                        }
                        .into_any()
                    };
                    view! {
                        {close_or_reopen}
                        <ActionButton method="DELETE" url=path::poll(&sid, &id) label="Delete" class="danger"
                            confirm="Delete this poll? Its votes and its Discord message go too." done="Poll deleted." popover=true/>
                    }
                })
            };
            let sid = server_id.clone();
            let reopen = move || {
                let (id, closed, can_manage) = manage.get();
                (closed && can_manage && reopening.get()).then(|| {
                    let starting = clock.input(format::now() + chrono::Duration::days(2));
                    reopen_form(path::poll_reopen(&sid, &id), starting, reopening)
                })
            };
            let unposted = Memo::new(move |_| live.with(|poll| !poll.posted && !poll.closed));
            let notice = move || {
                unposted.get().then(|| view! {
                    <p class="notice info">"Not on Discord yet. It goes up once Marian can post in the channel."</p>
                })
            };
            let status = move || {
                let text = live.with(|poll| match (poll.closed, poll.posted) {
                    (true, _) => "Closed",
                    (false, true) => "Open",
                    (false, false) => "Waiting to post",
                });
                view! { <p>{text}</p> }
            };
            let parts = Parts {
                actions: actions.into_any(),
                notice: view! { {notice}{reopen} }.into_any(),
                options: saved_options(shown, live, server_id).into_any(),
                status: status.into_any(),
                localize: super::event::localize_note(&server),
            };
            page(shown, parts).into_any()
        },
    )
}

/// What differs between a saved poll's page and a new one's.
struct Parts {
    actions: AnyView,
    notice: AnyView,
    /// The options: a list to fill in, or the votes.
    options: AnyView,
    status: AnyView,
    localize: &'static str,
}

/// The page around the parts. Each detail follows only what it shows, so a
/// vote coming in leaves an open editor alone.
fn page(shown: Shown, parts: Parts) -> impl IntoView {
    let poll = shown.poll;
    let can = Memo::new(move |_| shown.local.is_some() || poll.with(|poll| poll.can_manage));
    let question = Memo::new(move |_| poll.with(|poll| poll.title.clone()));
    let head = move || title_editor(shown, question.get(), can.get());
    let closes = Memo::new(move |_| poll.with(|poll| (poll.closes_at, poll.closed)));
    let closes = move || closes_editor(shown, closes.get(), can.get());
    let description = Memo::new(move |_| poll.with(|poll| poll.description.clone()));
    let description = move || description_editor(shown, description.get(), can.get());
    let channel = Memo::new(move |_| {
        poll.with(|poll| (poll.channel_id.clone(), poll.channel.clone(), poll.posted))
    });
    let channel = move || channel_editor(shown, channel.get(), can.get());
    let multiple = Memo::new(move |_| poll.with(|poll| poll.multiple));
    let multiple = move || multiple_switch(shown, multiple.get(), can.get());
    let mentions = Memo::new(move |_| {
        poll.with(|poll| (poll.mention_everyone, poll.mention_role_ids.clone()))
    });
    let mentions = move || mentions_editor(shown, mentions.get(), can.get());
    let restrict = Memo::new(move |_| poll.with(|poll| poll.restrict_role_ids.clone()));
    let restrict = move || restrict_editor(shown, restrict.get(), can.get());
    let creator = move || poll.with(|poll| poll.created_by.clone());
    let localize = parts.localize;
    let preview = move || {
        poll.with(|poll| {
            shown
                .roles
                .with_value(|roles| discord_preview(poll, roles, shown.clock, localize))
        })
    };
    view! {
        <div class="event-top">
            <div>{head}{closes}</div>
            <div class="actions">{parts.actions}</div>
        </div>
        {parts.notice}
        <div class="event-layout">
            <div class="event-main">
                {description}
                {parts.options}
                <section>
                    <div class="section-head"><h2>"Notifications & access"</h2></div>
                    <div class="panel">
                        <div class="connection-grid">
                            <div>
                                <p class="kicker">"Mentions"</p>
                                {mentions}
                            </div>
                            <div>
                                <p class="kicker">"Who can vote"</p>
                                {restrict}
                            </div>
                        </div>
                    </div>
                </section>
                <section>
                    <h2>"Discord message"</h2>
                    {preview}
                </section>
            </div>
            <aside class="panel event-facts">
                <p class="kicker">"Created by"</p>
                <p>{creator}</p>
                <p class="kicker">"Channel"</p>
                {channel}
                <p class="kicker">"Several choices"</p>
                {multiple}
                <p class="kicker">"Status"</p>
                {parts.status}
            </aside>
        </div>
    }
}

fn title_editor(shown: Shown, current: String, can: bool) -> AnyView {
    if !can {
        return view! { <h1>{current}</h1> }.into_any();
    }
    let change = Change::new(shown);
    let open = RwSignal::new(false);
    let was = StoredValue::new(current.clone());
    let text = RwSignal::new(current);
    let field = NodeRef::<leptos::html::Input>::new();
    focus_when_shown(field);
    let focus = FocusBack::named("poll-title");
    let close = move || {
        focus.back();
        open.set(false);
    };
    let cancel = move || {
        text.set(was.get_value());
        change.problem.set(String::new());
        close();
    };
    let save = move || {
        let next = text.get_untracked().trim().to_string();
        if next.is_empty() {
            return change.fail("Ask a question.");
        }
        if next == was.get_value() {
            close();
            return;
        }
        focus.back();
        change.send(
            move |poll| poll.title = next,
            move || {
                open.try_set(false);
            },
            || (),
        );
    };
    view! {
        {move || if open.get() {
            view! {
                <form class="inline-form title-form" data-editor=""
                    on:submit=move |ev| { ev.prevent_default(); save(); }
                    on:keydown=move |ev| if escape(&ev) { cancel(); }>
                    <input node_ref=field class="title-input" maxlength="120" aria-label="Question"
                        prop:value=move || text.get() on:input=move |ev| text.set(event_target_value(&ev))/>
                    {change.actions(cancel)}
                </form>
            }
            .into_any()
        } else {
            view! {
                <h1>
                    <button type="button" class="inline-edit" title="Change the question" node_ref=focus.trigger
                        on:click=move |_| open.set(true)>
                        {move || {
                            let text = was.get_value();
                            if text.is_empty() {
                                view! { <span class="muted">"Ask a question"</span> }.into_any()
                            } else {
                                view! { <span>{text}</span> }.into_any()
                            }
                        }}{pencil()}
                    </button>
                </h1>
            }
            .into_any()
        }}
        {change.error()}
    }
    .into_any()
}

/// When voting closes. A closed poll is reopened instead.
fn closes_editor(
    shown: Shown,
    (closes_at, closed): (chrono::DateTime<chrono::Utc>, bool),
    can: bool,
) -> AnyView {
    let clock = shown.clock;
    let face = format!("🕐 {}", closing(&clock, &closes_at, closed));
    if !can || closed {
        return view! { <p class="event-date">{face}</p> }.into_any();
    }
    let change = Change::new(shown);
    let open = RwSignal::new(false);
    let was = StoredValue::new(clock.input(closes_at));
    let when = RwSignal::new(was.get_value());
    let zone = clock.label(format::now());
    let field = NodeRef::<leptos::html::Input>::new();
    focus_when_shown(field);
    let cancel = move || {
        when.set(was.get_value());
        change.problem.set(String::new());
        open.set(false);
    };
    let save = move || {
        let at = parse_local(&when.get_untracked())
            .and_then(|local| clock.tz.from_local_datetime(&local).earliest())
            .map(|at| at.with_timezone(&chrono::Utc));
        let Some(at) = at else {
            return change.fail("Pick when voting closes.");
        };
        if at <= format::now() {
            return change.fail("Pick a time that hasn't passed.");
        }
        change.send(
            move |poll| poll.closes_at = at,
            move || {
                open.try_set(false);
            },
            || (),
        );
    };
    view! {
        <div class="inline-anchor">
            <p class="event-date">
                <button type="button" class="inline-edit" title="Change when voting closes"
                    on:click=move |_| if open.get_untracked() { cancel() } else { open.set(true) }>
                    {face}{pencil()}
                </button>
            </p>
            {move || open.get().then(|| view! {
                <form class="popover" data-editor=""
                    on:submit=move |ev| { ev.prevent_default(); save(); }
                    on:keydown=move |ev| if escape(&ev) { cancel(); }>
                    <label class="field">"Voting closes"
                        <input node_ref=field type="datetime-local" required
                            prop:value=move || when.get() on:input=move |ev| when.set(event_target_value(&ev))/>
                    </label>
                    <p class="popover-note">{zone.clone()}</p>
                    <p class="popover-note left">"Up to three months from now."</p>
                    {change.error()}
                    {change.actions(cancel)}
                </form>
            })}
        </div>
    }
    .into_any()
}

fn description_editor(shown: Shown, current: String, can: bool) -> AnyView {
    let was = StoredValue::new(current.clone());
    let body = move || {
        let text = was.get_value();
        if text.is_empty() {
            view! { <p class="muted">{if can { "Add a description" } else { "No description" }}</p> }
                .into_any()
        } else {
            crate::md(&text).into_any()
        }
    };
    if !can {
        // Nothing to show and nothing to add: no empty box.
        return (!current.is_empty())
            .then(|| view! { <section class="event-desc">{body()}</section> })
            .into_any();
    }
    let change = Change::new(shown);
    let open = RwSignal::new(false);
    let text = RwSignal::new(current);
    let field = NodeRef::<leptos::html::Textarea>::new();
    focus_when_shown(field);
    let focus = FocusBack::named("poll-description");
    let close = move || {
        focus.back();
        open.set(false);
    };
    let cancel = move || {
        text.set(was.get_value());
        change.problem.set(String::new());
        close();
    };
    let save = move || {
        let next = text.get_untracked().trim().to_string();
        if next == was.get_value() {
            close();
            return;
        }
        focus.back();
        change.send(
            move |poll| poll.description = next,
            move || {
                open.try_set(false);
            },
            || (),
        );
    };
    view! {
        <section
            class=move || if open.get() { "event-desc editable-desc open" } else { "event-desc editable-desc" }
            on:click=move |ev| {
                if !open.get_untracked() && !clicked_inside(&ev, "a, form") {
                    open.set(true);
                }
            }>
            {move || if open.get() {
                view! {
                    <form class="inline-form desc-form" data-editor=""
                        on:submit=move |ev| { ev.prevent_default(); save(); }
                        on:keydown=move |ev| if escape(&ev) { cancel(); }>
                        <textarea node_ref=field rows="4" maxlength="2000" aria-label="Description"
                            prop:value=move || text.get() on:input=move |ev| text.set(event_target_value(&ev))></textarea>
                        <p class="meta">"Discord formatting works: **bold**, *italic*, __underline__, ~~strike~~, `code`, lists, and links."</p>
                        {change.error()}
                        {change.actions(cancel)}
                    </form>
                }
                .into_any()
            } else {
                view! {
                    <button type="button" class="icon-btn desc-edit" title="Change the description"
                        aria-label="Change the description" node_ref=focus.trigger>{pencil()}</button>
                    {body()}
                }
                .into_any()
            }}
        </section>
    }
    .into_any()
}

/// The channel: a choice until the poll is posted, where it then stays.
fn channel_editor(
    shown: Shown,
    (current, name, posted): (String, String, bool),
    can: bool,
) -> AnyView {
    let name = if name.is_empty() {
        "No channel".to_string()
    } else {
        format!("#{name}")
    };
    if !can || posted {
        return view! { <p>{name}</p> }.into_any();
    }
    let change = Change::new(shown);
    let open = RwSignal::new(false);
    let was = StoredValue::new(current);
    let picked = RwSignal::new(was.get_value());
    let find = move |id: &str| {
        shown
            .channels
            .with_value(|channels| channels.iter().find(|channel| channel.id == id).cloned())
    };
    let cancel = move || {
        picked.set(was.get_value());
        change.problem.set(String::new());
        open.set(false);
    };
    let save = move || {
        let next = picked.get_untracked();
        if next == was.get_value() {
            open.set(false);
            return;
        }
        let Some(to) = find(&next) else {
            return change.fail("Pick a channel.");
        };
        // A new poll's mentions follow the channel's default, unless someone
        // already changed them from the old channel's.
        let from = find(&was.get_value())
            .map(|channel| channel.notify)
            .filter(|_| shown.local.is_some());
        change.send(
            move |poll| {
                let sorted = |ids: &[String]| {
                    let mut ids = ids.to_vec();
                    ids.sort();
                    ids
                };
                if let Some(from) = from
                    && poll.mention_everyone == from.everyone
                    && sorted(&poll.mention_role_ids) == sorted(&from.role_ids)
                {
                    poll.mention_everyone = to.notify.everyone;
                    poll.mention_role_ids = to.notify.role_ids.clone();
                }
                poll.channel_id = to.id;
                poll.channel = to.name;
            },
            move || {
                open.try_set(false);
            },
            || (),
        );
    };
    let choices = move || {
        shown.channels.with_value(|channels| {
            channels
                .iter()
                .map(|channel| view! { <option value=channel.id.clone() selected=was.with_value(|now| &channel.id == now)>"#"{channel.name.clone()}</option> })
                .collect_view()
        })
    };
    view! {
        <div class="inline-anchor">
            <button type="button" class="inline-edit" title="Change the channel"
                on:click=move |_| if open.get_untracked() { cancel() } else { open.set(true) }>
                {name}{pencil()}
            </button>
            {move || open.get().then(|| view! {
                <form class="popover" data-editor=""
                    on:submit=move |ev| { ev.prevent_default(); save(); }
                    on:keydown=move |ev| if escape(&ev) { cancel(); }>
                    <label class="field">"Channel"
                        <select on:change=move |ev| picked.set(event_target_value(&ev))>{choices}</select>
                    </label>
                    <p class="popover-note left">"The channel is set once the poll is posted."</p>
                    {change.error()}
                    {change.actions(cancel)}
                </form>
            })}
        </div>
    }
    .into_any()
}

/// Whether someone may vote for more than one option.
fn multiple_switch(shown: Shown, current: bool, can: bool) -> AnyView {
    let on = RwSignal::new(current);
    let word = move || if on.get() { "Yes" } else { "No" };
    if !can {
        return view! { <p>{word}</p> }.into_any();
    }
    let change = Change::new(shown);
    let flip = move |_| {
        // A second flip waits for the first to land.
        if change.busy.get_untracked() {
            return;
        }
        let next = !on.get_untracked();
        on.set(next);
        change.send(
            move |poll| poll.multiple = next,
            || (),
            move || {
                on.try_set(!next);
            },
        );
    };
    view! {
        <div class="toggle-row">
            <button type="button" role="switch" aria-label="Several choices"
                class=move || if on.get() { "switch on" } else { "switch" }
                aria-checked=move || if on.get() { "true" } else { "false" }
                aria-busy=move || if change.busy.get() { "true" } else { "false" }
                on:click=flip>
                <span></span>
            </button>
            <span>{word}</span>
        </div>
        {change.error()}
    }
    .into_any()
}

fn mentions_editor(shown: Shown, (everyone_on, ids): (bool, Vec<String>), can: bool) -> AnyView {
    let mut names = shown.roles.with_value(|roles| role_names(roles, &ids));
    if everyone_on {
        names.insert(0, "@everyone".into());
    }
    if !can {
        return view! { <p class="face">{name_lines(names, "No mentions")}</p> }.into_any();
    }
    let change = Change::new(shown);
    let open = RwSignal::new(false);
    let was = StoredValue::new((everyone_on, ids.clone()));
    let everyone = RwSignal::new(everyone_on);
    let picked = RwSignal::new(ids);
    let cancel = move || {
        let (all, ids) = was.get_value();
        everyone.set(all);
        picked.set(ids);
        change.problem.set(String::new());
        open.set(false);
    };
    let save = move || {
        let (all, ids) = (everyone.get_untracked(), picked.get_untracked());
        change.send(
            move |poll| {
                poll.mention_everyone = all;
                poll.mention_role_ids = ids;
            },
            move || {
                open.try_set(false);
            },
            || (),
        );
    };
    let names = StoredValue::new(names);
    view! {
        <div class="inline-anchor">
            <button type="button" class="inline-edit" title="Change who is mentioned"
                on:click=move |_| if open.get_untracked() { cancel() } else { open.set(true) }>
                <span class="face">{move || name_lines(names.get_value(), "No mentions")}</span>{pencil()}
            </button>
            {move || open.get().then(|| view! {
                <form class="popover" data-editor=""
                    on:submit=move |ev| { ev.prevent_default(); save(); }
                    on:keydown=move |ev| if escape(&ev) { cancel(); }>
                    <p class="popover-title">"Mentions"</p>
                    <p class="popover-note left">"The Discord post mentions who you pick when it goes out."</p>
                    {mention_search(shown.roles, picked, everyone)}
                    {change.error()}
                    {change.actions(cancel)}
                </form>
            })}
        </div>
    }
    .into_any()
}

fn restrict_editor(shown: Shown, ids: Vec<String>, can: bool) -> AnyView {
    let names = shown.roles.with_value(|roles| role_names(roles, &ids));
    if !can {
        return view! { <p class="face">{name_lines(names, "Anyone")}</p> }.into_any();
    }
    let change = Change::new(shown);
    let open = RwSignal::new(false);
    let was = StoredValue::new(ids.clone());
    let picked = RwSignal::new(ids);
    let cancel = move || {
        picked.set(was.get_value());
        change.problem.set(String::new());
        open.set(false);
    };
    let save = move || {
        let ids = picked.get_untracked();
        change.send(
            move |poll| poll.restrict_role_ids = ids,
            move || {
                open.try_set(false);
            },
            || (),
        );
    };
    let names = StoredValue::new(names);
    view! {
        <div class="inline-anchor">
            <button type="button" class="inline-edit" title="Change who can vote"
                on:click=move |_| if open.get_untracked() { cancel() } else { open.set(true) }>
                <span class="face">{move || name_lines(names.get_value(), "Anyone")}</span>{pencil()}
            </button>
            {move || open.get().then(|| view! {
                <form class="popover" data-editor=""
                    on:submit=move |ev| { ev.prevent_default(); save(); }
                    on:keydown=move |ev| if escape(&ev) { cancel(); }>
                    <p class="popover-title">"Who can vote"</p>
                    <p class="popover-note left">"Only people with one of these roles can vote."</p>
                    <RoleCombo label="Roles that can vote" roles=shown.roles.get_value() chosen=picked enabled=true empty="Anyone"/>
                    {change.error()}
                    {change.actions(cancel)}
                </form>
            })}
        </div>
    }
    .into_any()
}

/// A saved poll's options with their votes, and a way to change them.
fn saved_options(shown: Shown, live: Memo<dto::PollView>, server: String) -> impl IntoView {
    let editing = RwSignal::new(false);
    let can_change = Memo::new(move |_| live.with(|poll| poll.can_manage));
    let hint = move || live.with(|poll| voted(poll.voters));
    let body = move || {
        if editing.get() {
            // Drawn once from the options as they were, so votes coming in
            // don't wipe the changes.
            untrack(|| options_editor(shown, &live.get_untracked(), editing)).into_any()
        } else {
            live.with(|poll| poll_options(poll, &server)).into_any()
        }
    };
    view! {
        <section>
            <div class="section-head">
                <h2>"Options"</h2>
                <div class="section-side">
                    <span class="muted">{hint}</span>
                    {move || (can_change.get() && !editing.get()).then(|| view! {
                        <button type="button" class="icon-btn options-edit" title="Change the options"
                            aria-label="Change the options" on:click=move |_| editing.set(true)>{pencil()}</button>
                    })}
                </div>
            </div>
            <div class="panel poll">{body}</div>
        </section>
    }
}

/// The options to change, saved together.
fn options_editor(
    shown: Shown,
    poll: &dto::PollView,
    editing: RwSignal<bool>,
) -> impl IntoView + use<> {
    let rows = Rows::new(&poll.options);
    let change = Change::new(shown);
    let cancel = move || {
        change.problem.set(String::new());
        editing.set(false);
    };
    let save = move || {
        let options: Vec<dto::PollOptionView> = rows
            .options()
            .into_iter()
            .filter(|option| !option.label.trim().is_empty())
            .collect();
        if options.len() < 2 {
            return change.fail("Give the poll at least two options.");
        }
        change.send(
            move |poll| poll.options = options,
            move || {
                editing.try_set(false);
            },
            || (),
        );
    };
    view! {
        <form class="poll-part poll-form" data-editor=""
            on:submit=move |ev| { ev.prevent_default(); save(); }
            on:keydown=move |ev| if escape(&ev) { cancel(); }>
            {option_rows(rows, RwSignal::new(false))}
            <p class="settings-note">"Removing an option removes its votes."</p>
            {change.error()}
            {change.actions(cancel)}
        </form>
    }
}

/// The options with their votes. While it's open, someone who may vote
/// presses an option to vote for it, or again to take the vote back.
fn poll_options(poll: &dto::PollView, server: &str) -> impl IntoView + use<> {
    let rows = tally(
        poll.options
            .iter()
            .map(|option| TallyRow {
                label: option.label.clone(),
                votes: option.votes,
                voters: option.voters.clone(),
            })
            .collect(),
    );
    let buttons = poll.can_vote.then(|| {
        let url = path::poll_vote(server, &poll.id);
        let buttons = poll
            .options
            .iter()
            .map(|option| {
                let body = serde_json::json!({ "option": option.id }).to_string();
                let (class, label, done) = if option.mine {
                    ("primary", format!("✓ {}", option.label), "Vote taken back.")
                } else {
                    ("ghost", option.label.clone(), "Voted.")
                };
                view! { <ActionButton method="POST" url=url.clone() body label class done/> }
            })
            .collect_view();
        view! {
            <div class="poll-part">
                <h3>"Your vote"</h3>
                <div class="inline-actions">{buttons}</div>
            </div>
        }
    });
    view! {
        {buttons}
        <div class="poll-part">{rows}</div>
    }
}

/// The poll's Discord message as it reads.
fn discord_preview(
    poll: &dto::PollView,
    roles: &[dto::Role],
    clock: Clock,
    localize: &'static str,
) -> impl IntoView + use<> {
    let mentions: Vec<String> = poll
        .mention_everyone
        .then(|| "@everyone".to_string())
        .into_iter()
        .chain(
            role_names(roles, &poll.mention_role_ids)
                .into_iter()
                .map(|name| format!("@{name}")),
        )
        .collect();
    let options: Vec<dto::PollOptionView> = poll
        .options
        .iter()
        .filter(|option| !option.label.trim().is_empty())
        .cloned()
        .collect();
    let status = if poll.closed {
        let most = options.iter().map(|option| option.votes).max().unwrap_or(0);
        let leading: Vec<String> = options
            .iter()
            .filter(|option| most > 0 && option.votes == most)
            .map(|option| option.label.clone())
            .collect();
        let votes = if most == 1 { "vote" } else { "votes" };
        match leading.as_slice() {
            [] => view! { "Voting has closed. No one voted." }.into_any(),
            [one] => view! {
                "Voting has closed. "<strong>{one.clone()}</strong>{format!(" won with {most} {votes}.")}
            }
            .into_any(),
            several => {
                let count = several.len();
                let names = several
                    .iter()
                    .enumerate()
                    .map(|(at, name)| {
                        let between = match at {
                            0 => "",
                            at if at + 1 == count => " and ",
                            _ => ", ",
                        };
                        view! { {between}<strong>{name.clone()}</strong> }
                    })
                    .collect_view();
                view! { "Voting has closed. "{names}{format!(" tied with {most} {votes} each.")} }
                    .into_any()
            }
        }
    } else {
        let pick = if poll.multiple { "" } else { "Pick one. " };
        // As Discord draws <t:…:F>: the long date and the time.
        let full = format!(
            "{} {}",
            format::format_long_date(clock.day(poll.closes_at)),
            clock.clock(poll.closes_at)
        );
        view! {
            {pick}"Closes "<span class="d-time">{full}</span>" ("
            <span class="d-time">{format::format_rel(poll.closes_at, format::now())}</span>")."
        }
        .into_any()
    };
    let fields = options
        .iter()
        .map(|option| {
            let value = if option.voters.is_empty() {
                view! { "-" }.into_any()
            } else {
                option
                    .voters
                    .iter()
                    .enumerate()
                    .map(|(at, name)| view! { {(at > 0).then(|| view! { <br/> })}{name.clone()} })
                    .collect_view()
                    .into_any()
            };
            view! {
                <div class="d-field">
                    <p class="d-field-name"><strong>{option.label.clone()}</strong>" ("{option.votes}")"</p>
                    <p class="d-field-value">{value}</p>
                </div>
            }
        })
        .collect_view();
    let buttons = (!poll.closed).then(|| {
        options
            .iter()
            .map(|option| view! { <button class="d-btn" type="button" disabled>{option.label.clone()}</button> })
            .collect_view()
    });
    let title = if poll.title.trim().is_empty() {
        view! { <span class="muted">"Your question"</span> }.into_any()
    } else {
        view! { {poll.title.clone()} }.into_any()
    };
    let description = poll.description.clone();
    view! {
        <div class="discord">
            {(!mentions.is_empty()).then(|| view! {
                <p class="d-content">
                    {mentions.iter().map(|mention| view! { <span class="d-mention">{mention.clone()}</span>" " }).collect_view()}
                </p>
            })}
            <div class="embed">
                {crate::paint("stripe", POLL_COLOR.to_string())}
                <h3>{title}</h3>
                {(!description.is_empty()).then(|| view! { <div class="d-desc md" inner_html=crate::markdown::render(&description)></div> })}
                <p class="d-desc">{status}</p>
                <div class="d-fields">{fields}</div>
            </div>
            <div class="btn-row">{buttons}</div>
            <p class="why">"Times as they read on this site. "{localize}</p>
        </div>
    }
}

/// Asks when a reopened poll closes.
fn reopen_form(url: String, starting: String, reopening: RwSignal<bool>) -> impl IntoView {
    let closes = RwSignal::new(starting);
    let problem = RwSignal::new(String::new());
    let follow = client::use_follow();
    let saving = client::action(move |at: &String| {
        let url = url.clone();
        let at = at.clone();
        let follow = follow.clone();
        async move {
            let Some(closes_local) = parse_local(&at) else {
                problem.try_set("Pick when it closes.".into());
                return;
            };
            let body = dto::PollReopen { closes_local };
            match api::send::<dto::Done, _>("POST", &url, Some(&body)).await {
                Ok(done) => {
                    client::toast("Poll reopened.");
                    reopening.try_set(false);
                    follow(done);
                }
                Err(failure) => {
                    problem.try_set(failure.message);
                }
            }
        }
    });
    view! {
        <form class="panel poll-form" on:submit=move |ev| { ev.prevent_default(); saving.dispatch(closes.get_untracked()); }>
            <label class="field">"Voting closes"
                <input type="datetime-local" required prop:value=move || closes.get()
                    on:input=move |ev| closes.set(event_target_value(&ev))/>
            </label>
            {move || {
                let text = problem.get();
                (!text.is_empty()).then(|| view! { <p class="error" role="alert">{text}</p> })
            }}
            <div class="actions">
                <button type="submit" class="primary" disabled=move || saving.pending().get()>"Reopen poll"</button>
                <button type="button" class="ghost" on:click=move |_| reopening.set(false)>"Cancel"</button>
            </div>
        </form>
    }
}

/// A datetime-local value, with or without seconds.
fn parse_local(text: &str) -> Option<chrono::NaiveDateTime> {
    ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S"]
        .iter()
        .find_map(|format| chrono::NaiveDateTime::parse_from_str(text.trim(), format).ok())
}

/// A poll as the server takes it, from what its page shows. An option not
/// saved yet has no id.
fn draft_from(poll: &dto::PollView, clock: &Clock) -> dto::PollDraft {
    dto::PollDraft {
        channel_id: poll.channel_id.clone(),
        title: poll.title.clone(),
        description: poll.description.clone(),
        closes_local: poll.closes_at.with_timezone(&clock.tz).naive_local(),
        multiple: poll.multiple,
        options: poll
            .options
            .iter()
            .map(|option| dto::PollOptionDraft {
                id: Some(option.id.clone()).filter(|id| !id.is_empty()),
                label: option.label.clone(),
            })
            .collect(),
        mention_everyone: poll.mention_everyone,
        mention_role_ids: poll.mention_role_ids.clone(),
        restrict_role_ids: poll.restrict_role_ids.clone(),
    }
}

/// One option row being filled in, keyed so typing doesn't redraw the list.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    key: usize,
    /// The saved option's id, which keeps its votes; empty for a new one.
    id: String,
    label: RwSignal<String>,
}

/// The option rows being filled in, at least two of them.
#[derive(Clone, Copy)]
struct Rows {
    list: RwSignal<Vec<Row>>,
    next_key: StoredValue<usize>,
    /// Where rows added later are made: the button that adds them is drawn
    /// again as the list grows, and would take its rows with it.
    owner: StoredValue<Owner>,
}

impl Rows {
    fn new(options: &[dto::PollOptionView]) -> Self {
        let mut list: Vec<Row> = options
            .iter()
            .enumerate()
            .map(|(key, option)| Row {
                key,
                id: option.id.clone(),
                label: RwSignal::new(option.label.clone()),
            })
            .collect();
        while list.len() < 2 {
            list.push(Row {
                key: list.len(),
                id: String::new(),
                label: RwSignal::new(String::new()),
            });
        }
        Self {
            next_key: StoredValue::new(list.len()),
            list: RwSignal::new(list),
            owner: StoredValue::new(Owner::current().unwrap_or_default()),
        }
    }

    /// The options as filled in, blank ones too.
    fn options(self) -> Vec<dto::PollOptionView> {
        self.list.with(|rows| {
            rows.iter()
                .map(|row| dto::PollOptionView {
                    id: row.id.clone(),
                    label: row.label.get(),
                    votes: 0,
                    voters: Vec::new(),
                    mine: false,
                })
                .collect()
        })
    }

    fn add(self) {
        let key = self.next_key.get_value();
        self.next_key.set_value(key + 1);
        let label = self
            .owner
            .with_value(|owner| owner.with(|| RwSignal::new(String::new())));
        self.list.update(|rows| {
            rows.push(Row {
                key,
                id: String::new(),
                label,
            })
        });
    }
}

fn option_rows(rows: Rows, dirty: RwSignal<bool>) -> impl IntoView {
    let list = rows.list;
    view! {
        <div class="poll-options">
            <For each=move || list.get() key=|row| row.key children=move |row| {
                let key = row.key;
                let label = row.label;
                let remove = move |_| {
                    list.update(|rows| rows.retain(|row| row.key != key));
                    dirty.set(true);
                };
                view! {
                    <div class="poll-option-row">
                        <input maxlength="80" placeholder="An option" aria-label="Option"
                            prop:value=move || label.get()
                            on:input=move |ev| { label.set(event_target_value(&ev)); dirty.set(true); }/>
                        <button type="button" class="ghost" aria-label="Remove this option"
                            disabled=move || list.with(|rows| rows.len() <= 2) on:click=remove>"Remove"</button>
                    </div>
                }
            }/>
            {move || (list.with(Vec::len) < MAX_OPTIONS).then(|| view! {
                <button type="button" class="ghost" on:click=move |_| { rows.add(); dirty.set(true); }>"Add an option"</button>
            })}
        </div>
    }
}
