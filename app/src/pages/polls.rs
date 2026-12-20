//! Polls: a question with options people vote on, by button in Discord or
//! here, until it closes. A closed poll's Discord message shows the results.

use leptos::prelude::*;
use marian_types as dto;

use crate::api::path;
use crate::cache::{self, Ready, when};
use crate::format::{self, Clock, clock_of};
use crate::widgets::{ActionButton, Choice, LeaveGuard, RoleCombo, TallyRow, tally};
use crate::{A, api, base, client, title};

/// The most options a poll takes, as the server allows.
const MAX_OPTIONS: usize = 10;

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
            let cards = if rows.is_empty() {
                view! {
                    <section class="empty">
                        <h2>"No polls yet."</h2>
                        <p>"A poll asks a channel a question, and people vote with buttons until it closes."</p>
                    </section>
                }
                .into_any()
            } else {
                let cards = rows
                    .into_iter()
                    .map(|row| {
                        let votes = tally(
                            row.choices
                                .iter()
                                .map(|choice| TallyRow {
                                    label: choice.label.clone(),
                                    votes: choice.votes,
                                    voters: Vec::new(),
                                })
                                .collect(),
                        );
                        let (badge, class) = if row.closed {
                            ("Closed", "badge state-stopped")
                        } else {
                            ("Open", "badge state-voting")
                        };
                        let meta = format!("#{} · {}", row.channel, closing(&clock, &row.closes_at, row.closed));
                        view! {
                            <A href=format!("{base}/polls/{}", row.id) attr:class="card routine-card">
                                <div class="card-top">
                                    <h3>{row.title}</h3>
                                    <span class=class>{badge}</span>
                                </div>
                                <p class="meta">{meta}</p>
                                {votes}
                                <div class="routine-card-foot">
                                    <p class="meta">{voted(row.voters)}</p>
                                </div>
                            </A>
                        }
                    })
                    .collect_view();
                view! { <div class="routine-cards">{cards}</div> }.into_any()
            };
            title("Polls");
            view! {
                <div class="page-head">
                    <div><h1>"Polls"</h1></div>
                    {membership.can_create_event.then(|| view! {
                        <A href=format!("{base}/polls/new") attr:class="primary">"New poll"</A>
                    })}
                </div>
                {cards}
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

#[component]
pub fn NewPoll() -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let membership = cache::listen(cache::membership_scope(), cache::server_key);
    let channels = cache::listen(cache::channels_scope(), cache::server_key);
    let roles = cache::listen(cache::roles_scope(), cache::server_key);
    when(
        move || (server.get(), membership.get(), channels.get(), roles.get()).ready(),
        move |(server, membership, channels, roles)| {
            let clock = clock_of(&server);
            let first = super::starting_channel(&channels, &membership);
            let notify = first
                .map(|channel| channel.notify.clone())
                .unwrap_or_default();
            // Two days from now, in the evening.
            let closes = (clock.day(format::now()) + chrono::Duration::days(2))
                .and_hms_opt(20, 0, 0)
                .unwrap_or_default();
            let draft = dto::PollDraft {
                channel_id: first.map(|channel| channel.id.clone()).unwrap_or_default(),
                title: String::new(),
                description: String::new(),
                closes_local: closes,
                multiple: true,
                options: vec![
                    dto::PollOptionDraft::default(),
                    dto::PollOptionDraft::default(),
                ],
                mention_everyone: notify.everyone,
                mention_role_ids: notify.role_ids,
                restrict_role_ids: Vec::new(),
            };
            title("New poll");
            view! {
                <div class="page-head">
                    <div>
                        <p class="kicker">"Poll"</p>
                        <h1>"New poll"</h1>
                        <p class="lede">"It goes to Discord as soon as you create it."</p>
                    </div>
                </div>
                <PollForm draft id=None posted=false channels roles editing=RwSignal::new(true)/>
            }
        },
    )
}

#[component]
pub fn PollPage() -> impl IntoView {
    // Out here so they outlive the redraw each vote brings.
    let editing = RwSignal::new(false);
    let reopening = RwSignal::new(false);
    move || {
        if editing.get() {
            view! { <PollEditor editing/> }.into_any()
        } else {
            view! { <PollShown editing reopening/> }.into_any()
        }
    }
}

/// The poll being changed: drawn once from the poll as it was, so votes
/// coming in don't wipe the changes.
#[component]
fn PollEditor(editing: RwSignal<bool>) -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let poll = cache::listen(cache::poll_scope(), cache::event_key);
    let channels = cache::listen(cache::channels_scope(), cache::server_key);
    let roles = cache::listen(cache::roles_scope(), cache::server_key);
    cache::when_once(
        move || (server.get(), poll.get(), channels.get(), roles.get()).ready(),
        move |(server, poll, channels, roles)| {
            let clock = clock_of(&server);
            title(poll.title.clone());
            view! {
                <div class="page-head">
                    <div>
                        <p class="kicker">"Poll"</p>
                        <h1>"Change poll"</h1>
                    </div>
                </div>
                <PollForm draft=draft_from(&poll, &clock) id=Some(poll.id.clone()) posted=poll.posted
                    channels roles editing/>
            }
        },
    )
}

#[component]
fn PollShown(editing: RwSignal<bool>, reopening: RwSignal<bool>) -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let poll = cache::listen(cache::poll_scope(), cache::event_key);
    when(
        move || (server.get(), poll.get()).ready(),
        move |(server, poll)| {
            let clock = clock_of(&server);
            let server_id = cache::server_now();
            title(poll.title.clone());
            let status = closing(&clock, &poll.closes_at, poll.closed);
            let by = (!poll.created_by.is_empty()).then(|| format!(" · by {}", poll.created_by));
            let hint = if poll.closed {
                "Voting has closed."
            } else if poll.multiple {
                "Pick as many as suit you."
            } else {
                "Pick one."
            };
            let actions = poll.can_manage.then(|| {
                let id = poll.id.clone();
                let close_or_reopen = if poll.closed {
                    view! {
                        <button type="button" class="ghost" on:click=move |_| reopening.update(|open| *open = !*open)>"Reopen"</button>
                    }
                    .into_any()
                } else {
                    view! {
                        <ActionButton method="POST" url=path::poll_close(&server_id, &id) label="Close now"
                            confirm="Close this poll now? Its Discord message shows the results." done="Poll closed." popover=true/>
                    }
                    .into_any()
                };
                view! {
                    <button type="button" class="ghost" on:click=move |_| editing.set(true)>"Edit"</button>
                    {close_or_reopen}
                    <ActionButton method="DELETE" url=path::poll(&server_id, &id) label="Delete" class="danger"
                        confirm="Delete this poll? Its votes and its Discord message go too." done="Poll deleted." popover=true/>
                }
            });
            let reopen = (poll.closed && poll.can_manage).then(|| {
                let url = path::poll_reopen(&server_id, &poll.id);
                let starting = clock.input(format::now() + chrono::Duration::days(2));
                view! { {move || reopening.get().then(|| reopen_form(url.clone(), starting.clone(), reopening))} }
            });
            let options = poll_options(&poll, &server_id);
            let description = (!poll.description.is_empty()).then(|| {
                view! { <div class="panel md" inner_html=crate::markdown::render(&poll.description)></div> }
            });
            view! {
                <div class="event-top">
                    <div>
                        <p class="kicker">"Poll"</p>
                        <h1>{poll.title.clone()}</h1>
                        <p class="meta">{format!("#{}{} · {status}", poll.channel, by.unwrap_or_default())}</p>
                    </div>
                    <div class="actions">{actions}</div>
                </div>
                {reopen}
                {(!poll.posted && !poll.closed).then(|| view! {
                    <p class="notice info">"Not on Discord yet. It goes up once Marian can post in the channel."</p>
                })}
                {description}
                <section>
                    <div class="section-head">
                        <h2>"Votes"</h2>
                        <span class="muted">{format!("{} · {hint}", voted(poll.voters))}</span>
                    </div>
                    <div class="panel poll">{options}</div>
                </section>
            }
        },
    )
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
        <form class="panel inline-form" on:submit=move |ev| { ev.prevent_default(); saving.dispatch(closes.get_untracked()); }>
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

/// A poll as its form sends it, from what its page shows.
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
                id: Some(option.id.clone()),
                label: option.label.clone(),
            })
            .collect(),
        mention_everyone: poll.mention_everyone,
        mention_role_ids: poll.mention_role_ids.clone(),
        restrict_role_ids: poll.restrict_role_ids.clone(),
    }
}

/// One option row in the form, keyed so typing doesn't redraw the list.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    key: usize,
    id: Option<String>,
    label: RwSignal<String>,
}

/// Makes a poll or changes one. A posted poll stays in its channel; a closed
/// one keeps its closing time until it's reopened.
#[component]
fn PollForm(
    draft: dto::PollDraft,
    id: Option<String>,
    posted: bool,
    channels: Vec<dto::Channel>,
    roles: Vec<dto::Role>,
    editing: RwSignal<bool>,
) -> impl IntoView {
    let title_text = RwSignal::new(draft.title.clone());
    let description = RwSignal::new(draft.description.clone());
    let channel = RwSignal::new(draft.channel_id.clone());
    let closes = RwSignal::new(draft.closes_local.format("%Y-%m-%dT%H:%M").to_string());
    let multiple = RwSignal::new(draft.multiple);
    let everyone = RwSignal::new(draft.mention_everyone);
    let mentions = RwSignal::new(draft.mention_role_ids.clone());
    let restrict = RwSignal::new(draft.restrict_role_ids.clone());
    let next_key = StoredValue::new(draft.options.len());
    let rows = RwSignal::new(
        draft
            .options
            .iter()
            .enumerate()
            .map(|(key, option)| Row {
                key,
                id: option.id.clone(),
                label: RwSignal::new(option.label.clone()),
            })
            .collect::<Vec<_>>(),
    );
    let dirty = RwSignal::new(false);
    let problem = RwSignal::new(String::new());
    let creating = id.is_none();
    let go = client::use_go();
    let saving = client::action(move |draft: &dto::PollDraft| {
        let draft = draft.clone();
        let server = cache::server_now();
        let (method, url) = match &id {
            Some(id) => ("PUT", path::poll(&server, id)),
            None => ("POST", path::polls(&server)),
        };
        let queries = cache::client();
        let go = go.clone();
        async move {
            match api::send::<dto::Done, _>(method, &url, Some(&draft)).await {
                Ok(done) => {
                    dirty.try_set(false);
                    client::toast(if creating {
                        "Poll created."
                    } else {
                        "Poll saved."
                    });
                    editing.try_set(false);
                    match done.location {
                        Some(to) => go(&to),
                        None => cache::refresh_in(queries, &server),
                    }
                }
                Err(failure) => {
                    problem.try_set(failure.message);
                }
            }
        }
    });
    let save = move || {
        problem.set(String::new());
        let Some(closes_local) = parse_local(&closes.get_untracked()) else {
            problem.set("Pick when voting closes.".into());
            return;
        };
        let options: Vec<dto::PollOptionDraft> = rows.with_untracked(|rows| {
            rows.iter()
                .map(|row| dto::PollOptionDraft {
                    id: row.id.clone(),
                    label: row.label.get_untracked(),
                })
                .filter(|option| !option.label.trim().is_empty())
                .collect()
        });
        if options.len() < 2 {
            problem.set("Give the poll at least two options.".into());
            return;
        }
        saving.dispatch(dto::PollDraft {
            channel_id: channel.get_untracked(),
            title: title_text.get_untracked(),
            description: description.get_untracked(),
            closes_local,
            multiple: multiple.get_untracked(),
            options,
            mention_everyone: everyone.get_untracked(),
            mention_role_ids: mentions.get_untracked(),
            restrict_role_ids: restrict.get_untracked(),
        });
    };
    let add = move |_| {
        let key = next_key.get_value();
        next_key.set_value(key + 1);
        rows.update(|rows| {
            rows.push(Row {
                key,
                id: None,
                label: RwSignal::new(String::new()),
            })
        });
        dirty.set(true);
    };
    let channel_choices = Signal::derive({
        let channels = channels.clone();
        move || {
            channels
                .iter()
                .map(|channel| (channel.id.clone(), format!("#{}", channel.name)))
                .collect::<Vec<_>>()
        }
    });
    let chosen_channel = Signal::derive(move || Some(channel.get()).filter(|id| !id.is_empty()));
    let pick_channel = Callback::new(move |picked: Option<String>| {
        if let Some(picked) = picked {
            channel.set(picked);
            dirty.set(true);
        }
    });
    let channel_field = if posted {
        let name = channels
            .iter()
            .find(|known| known.id == draft.channel_id)
            .map(|known| format!("#{}", known.name))
            .unwrap_or_default();
        view! { <p>{name}" "<span class="muted">"A posted poll stays in its channel."</span></p> }
            .into_any()
    } else {
        view! {
            <Choice options=channel_choices chosen=chosen_channel placeholder="Pick a channel"
                label="Channel" on_pick=pick_channel/>
        }
        .into_any()
    };
    let leave = client::use_go();
    let cancel = move |_| {
        if creating {
            leave(&format!("{}/polls", base()));
        } else {
            editing.set(false);
        }
    };
    view! {
        <LeaveGuard dirty/>
        <form class="panel poll-form" on:submit=move |ev| { ev.prevent_default(); save(); }
            on:input=move |_| dirty.set(true)>
            <label class="field">"Question"
                <input required maxlength="120" prop:value=move || title_text.get()
                    on:input=move |ev| title_text.set(event_target_value(&ev))/>
            </label>
            <label class="field">"Description"<span class="muted">" (optional)"</span>
                <textarea rows="3" maxlength="2000" prop:value=move || description.get()
                    on:input=move |ev| description.set(event_target_value(&ev))></textarea>
            </label>
            <fieldset class="field poll-options">
                <legend>"Options"</legend>
                <For each=move || rows.get() key=|row| row.key children=move |row| {
                    let key = row.key;
                    let label = row.label;
                    let remove = move |_| {
                        rows.update(|rows| rows.retain(|row| row.key != key));
                        dirty.set(true);
                    };
                    view! {
                        <div class="poll-option-row">
                            <input maxlength="80" placeholder="An option" aria-label="Option"
                                prop:value=move || label.get() on:input=move |ev| label.set(event_target_value(&ev))/>
                            <button type="button" class="ghost" aria-label="Remove this option"
                                disabled=move || rows.with(|rows| rows.len() <= 2) on:click=remove>"Remove"</button>
                        </div>
                    }
                }/>
                {move || (rows.with(Vec::len) < MAX_OPTIONS).then(|| view! {
                    <button type="button" class="ghost" on:click=add>"Add an option"</button>
                })}
                {(!creating).then(|| view! {
                    <p class="settings-note">"Removing an option removes its votes."</p>
                })}
            </fieldset>
            <label class="checks">
                <input type="checkbox" prop:checked=move || multiple.get()
                    on:change=move |ev| multiple.set(event_target_checked(&ev))/>
                " "<span>"People may vote for more than one"</span>
            </label>
            <div class="connection-grid">
                <div>
                    <p class="kicker">"Channel"</p>
                    {channel_field}
                </div>
                <label class="field">"Voting closes"
                    <input type="datetime-local" required prop:value=move || closes.get()
                        on:input=move |ev| closes.set(event_target_value(&ev))/>
                </label>
                <div>
                    <p class="kicker">"Mentions"</p>
                    <label class="checks">
                        <input type="checkbox" prop:checked=move || everyone.get()
                            on:change=move |ev| everyone.set(event_target_checked(&ev))/>
                        " "<span>"@everyone"</span>
                    </label>
                    <RoleCombo label="Mentioned roles" roles=roles.clone() chosen=mentions enabled=true
                        empty="No roles" on_change=Callback::new(move |_| dirty.set(true))/>
                </div>
                <div>
                    <p class="kicker">"Who can vote"</p>
                    <RoleCombo label="Who can vote" roles=roles chosen=restrict enabled=true
                        empty="Anyone" on_change=Callback::new(move |_| dirty.set(true))/>
                </div>
            </div>
            {move || {
                let text = problem.get();
                (!text.is_empty()).then(|| view! { <p class="error" role="alert">{text}</p> })
            }}
            <div class="actions">
                <button type="submit" class="primary" disabled=move || saving.pending().get()>
                    {if creating { "Create poll" } else { "Save poll" }}
                </button>
                <button type="button" class="ghost" on:click=cancel>"Cancel"</button>
            </div>
        </form>
    }
}
