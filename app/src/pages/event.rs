use leptos::prelude::*;

use crate::api::path;
use marian_types as dto;

use crate::cache::{self, Ready, show, when};
use crate::format::{self, clock_of, spots, status_label};
use crate::widgets::{
    ActionButton, ApplyToSeries, EventAttendeeRole, EventChannel, EventColor, EventCutoff,
    EventDescription, EventLocation, EventMentions, EventReminders, EventRepeat, EventRestrictions,
    EventTitle, EventWhen, LeaveGuard, LocalDraft, MultipleToggle, PostButtons, SignupPanel,
    ThreadToggle, numbered, unsaved_signups,
};
use crate::{A, base, title};
use marian_types::{Cadence, EventStatus};

/// What differs between a saved event's page and a new one. The layout around
/// these is the same, so a new event looks the way it will once saved.
struct Slots {
    actions: AnyView,
    series_note: Option<AnyView>,
    attendance: AnyView,
    reminders: AnyView,
    roles: AnyView,
    embed: AnyView,
    channel: AnyView,
    status: AnyView,
    /// A link to the event's activity, once there is an event to have any.
    activity: Option<AnyView>,
}

/// The page around the slots. The parts drawn from the event follow `event`
/// each on their own, so a change to it redraws them and not the sections
/// with reads of their own, which would show placeholders while those load.
fn layout(
    key: (String, String),
    event: Signal<dto::Event>,
    clock: format::Clock,
    slots: Slots,
) -> impl IntoView + use<> {
    let k = key.clone();
    let head = move || {
        let event = event.get();
        view! {
            <EventTitle key=k.clone() event=event.clone()/>
            <EventWhen key=k.clone() event=event.clone() clock=clock/>
            <EventLocation key=k.clone() event=event.clone()/>
        }
    };
    // Straight under the page, where whatever is drawn anew fades in: each
    // follows only what it shows, not every change to the event.
    let image_url = Memo::new(move |_| event.with(|event| event.image_url.clone()));
    let image = move || {
        image_url
            .get()
            .map(|url| view! { <img class="event-banner" src=url alt=""/> })
    };
    let k = key.clone();
    let description = move || view! { <EventDescription key=k.clone() event=event.get()/> };
    let creator = move || event.with(|event| event.creator.clone());
    let k = key.clone();
    let facts = move || {
        let event = event.get();
        let key = k.clone();
        view! {
            <p class="kicker">"Color"</p>
            <EventColor key=key.clone() event=event.clone()/>
            <p class="kicker">"Multiple responses"</p>
            <MultipleToggle key=key.clone() event=event.clone()/>
            <p class="kicker">"Event thread"</p>
            <ThreadToggle key=key.clone() event=event.clone()/>
            <p class="kicker">"Signups close"</p>
            <EventCutoff key=key.clone() event=event.clone() clock=clock/>
            <p class="kicker">"Repeats"</p>
            <EventRepeat key=key.clone() event=event.clone() clock=clock/>
        }
    };
    view! {
        <div class="event-top">
            <div>{head}</div>
            <div class="actions">{slots.actions}</div>
        </div>
        {slots.series_note}
        {image}
        <div class="event-layout">
            <div class="event-main">
                {description}
                {slots.attendance}
                <section>
                    <div class="section-head"><h2>"Notifications & access"</h2></div>
                    <div class="panel">
                        <div class="connection-grid">
                            <div>
                                <p class="kicker">"Reminders"</p>
                                {slots.reminders}
                            </div>
                            {slots.roles}
                        </div>
                    </div>
                </section>
                <section>
                    <h2>"Discord message"</h2>
                    {slots.embed}
                </section>
            </div>
            <aside class="panel event-facts">
                <p class="kicker">"Created by"</p>
                <p>{creator}</p>
                <p class="kicker">"Channel"</p>
                {slots.channel}
                {facts}
                <p class="kicker">"Status"</p>
                {slots.status}
                {slots.activity.map(|link| view! { <p class="kicker">"Activity"</p>{link} })}
            </aside>
        </div>
    }
}

pub(super) fn localize_note(server: &dto::Server) -> &'static str {
    if server.localize_time {
        "Members see this time in their own zone on Discord."
    } else {
        "Times stay in the server zone."
    }
}

#[component]
pub fn EventPage() -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let event = cache::listen(cache::event_scope(), cache::event_key);
    let signups = cache::listen(cache::signups_scope(), cache::event_key);
    let members = cache::listen(cache::members_scope(), cache::server_key);
    let reminders = cache::listen(cache::reminders_scope(), cache::event_key);
    let roles = cache::listen(cache::roles_scope(), cache::server_key);
    let channels = cache::listen(cache::channels_scope(), cache::server_key);
    // The page is drawn once for the event, and its parts follow `live`.
    // Drawing it all again on every change to the event rebuilt the sections
    // with reads of their own, which showed placeholders while they reloaded.
    let opened = move || event.get().map(|result| result.map(|event| event.id));
    when(
        move || (server.get(), opened()).ready(),
        move |(server, _)| {
            let Some(Ok(first)) = event.get_untracked() else {
                return ().into_any();
            };
            let live = Memo::new(move |previous: Option<&dto::Event>| match event.get() {
                Some(Ok(event)) => event,
                _ => previous.cloned().unwrap_or_else(|| first.clone()),
            });
            let clock = clock_of(&server);
            let now = format::now();
            let event_id = live.with_untracked(|event| event.id.clone());
            let here = format!("{}/events/{}", base(), event_id);
            let server_id = cache::server_now();
            let localize = localize_note(&server);
            let key = (cache::server_now(), event_id.clone());
            title(live.with_untracked(|event| event.title.clone()));
            Effect::new(move |_| title(live.with(|event| event.title.clone())));
            // Straight under the page, where whatever is drawn anew fades in:
            // it follows only the series and whether the event can be edited.
            let note_shows = Memo::new(move |_| {
                live.with(|event| (event.series.clone(), event.can.edit, event.status))
            });
            let k = key.clone();
            let series_note = move || {
                note_shows.track();
                let event = live.get_untracked();
                event.series.as_ref().and_then(|series| {
                    (series.cadence != Cadence::Once).then(|| {
                        let href = format!("{}/recurring/{}", base(), series.id);
                        view! {
                            <p class="notice info">
                                "This is one date in a series. Changes here apply to this date only. "
                                <A href=href>"See all dates."</A>" "
                                <ApplyToSeries key=k.clone() event=event.clone()/>
                            </p>
                        }
                    })
                })
            };
            let k = key.clone();
            let actions = move || {
                let event = live.get();
                let can = event.can.clone();
                let at = |make: fn(&str, &str) -> String| make(&server_id, &event.id);
                view! {
                    <PostButtons key=k.clone() event=event.clone() clock=clock/>
                    {can.archive.then(|| view! {
                        <ActionButton method="POST" url=at(path::event_archive) label="Archive" class="ghost"/>
                    })}
                    <ActionButton method="POST" url=at(path::event_duplicate) label="Duplicate" class="ghost"
                        done=format!("Made a draft copy for {}, one week later.", clock.when(week_later(&clock, event.starts_at)))/>
                    {can.skip.then(|| view! {
                        <ActionButton method="POST" url=at(path::event_skip) label="Skip this date" class="ghost"/>
                    })}
                    {can.reinstate.then(|| view! {
                        <ActionButton method="POST" url=at(path::event_reinstate) label="Reinstate" class="ghost"
                            confirm="Reinstate this event? Signups open again, and the reply saying it was cancelled is removed."
                            done="Event reinstated." popover=true/>
                    })}
                    {can.delete.then(|| if event.status == EventStatus::Posted {
                        view! {
                            <ActionButton method="DELETE" url=at(path::event) label="Delete" class="danger"
                                confirm="Delete this posted event? It's marked cancelled: its Discord post stays with no buttons, and its thread gets a reply saying so. You can reinstate it until it starts."
                                done="Event cancelled." popover=true/>
                        }.into_any()
                    } else {
                        view! {
                            <ActionButton method="DELETE" url=at(path::event) label="Delete" class="danger" confirm="Remove this event?" popover=true/>
                        }.into_any()
                    })}
                }
            };
            let status = move || {
                let event = live.get();
                view! {
                    <p>{status_label(event.status.as_str())}</p>
                    {(event.status == EventStatus::Scheduled).then_some(event.post_at).flatten().map(|at| view! {
                        <p class="muted">"Posts "{clock.when(at)}</p>
                    })}
                }
            };
            let slots = Slots {
                actions: actions.into_any(),
                series_note: Some(series_note.into_any()),
                attendance: signups_cell(signups, members, roles).into_any(),
                reminders: reminders_cell(key.clone(), live, reminders).into_any(),
                roles: roles_cell(key.clone(), live, roles).into_any(),
                embed: embed_cell(signups, roles, live, clock, here, localize, now).into_any(),
                channel: channel_cell(key.clone(), live, channels).into_any(),
                status: status.into_any(),
                activity: Some(view! { <p><A href=format!("{}/events/{}/activity", base(), event_id)>"See what happened"</A></p> }.into_any()),
            };
            layout(key, live.into(), clock, slots).into_any()
        },
    )
}

/// A new event, laid out as its page will be. Nothing is saved until Save as
/// draft, Schedule post, or Post now; until then every change stays here.
#[component]
pub fn NewEvent() -> impl IntoView {
    let server = cache::listen(cache::server_scope(), cache::server_key);
    let start = cache::listen(cache::new_event_scope(), || {
        (cache::server_key(), crate::query("preset"))
    });
    let settings = cache::listen(cache::settings_scope(), cache::server_key);
    let roles = cache::listen(cache::roles_scope(), cache::server_key);
    let membership = cache::listen(cache::membership_scope(), cache::server_key);
    // The draft lives in this page, so a refresh must not redraw it.
    cache::when_once(
        move || {
            (
                server.get(),
                start.get(),
                settings.get(),
                roles.get(),
                membership.get(),
            )
                .ready()
        },
        move |(server, (channels, preset), settings, roles, membership)| {
            let (options, multiple_signups) = preset
                .map(|preset| (preset.options, preset.multiple_signups))
                .unwrap_or_default();
            use chrono::TimeZone;
            let clock = clock_of(&server);
            let now = format::now();
            // This evening in the server's zone, a likely time to start from, or
            // the next full hour once the evening has begun.
            let evening = clock
                .day(now)
                .and_hms_opt(19, 0, 0)
                .and_then(|at| clock.tz.from_local_datetime(&at).earliest())
                .map(|at| at.with_timezone(&chrono::Utc));
            let next_hour = {
                let hour = now + chrono::Duration::hours(1);
                hour - chrono::Duration::seconds(hour.timestamp().rem_euclid(3600))
            };
            let starts_at = evening.filter(|at| *at > now).unwrap_or(next_hour);
            let first = super::starting_channel(&channels, &membership);
            // Who it mentions starts from its channel's default.
            let notify = first
                .map(|channel| channel.notify.clone())
                .unwrap_or_default();
            let event = dto::Event {
                id: "new".into(),
                title: String::new(),
                description: String::new(),
                location: String::new(),
                status: EventStatus::Draft,
                starts_at,
                duration_minutes: 60,
                cutoff_at: None,
                post_at: None,
                color: "#1e3a6e".into(),
                image_url: None,
                channel_id: first.map(|channel| channel.id.clone()).unwrap_or_default(),
                channel: first
                    .map(|channel| channel.name.clone())
                    .unwrap_or_default(),
                attendee_role_id: None,
                mention_everyone: notify.everyone,
                mention_role_ids: notify.role_ids,
                restrict_role_ids: Vec::new(),
                thread_enabled: settings.event_threads,
                multiple_signups,
                signups_closed: false,
                series: None,
                creator: "You".into(),
                discord_url: None,
                google_url: None,
                calendar_url: None,
                calendar_synced: false,
                google_synced: false,
                can: dto::Abilities {
                    edit: true,
                    ..Default::default()
                },
            };
            let reminders: Vec<dto::Reminder> = (settings.default_reminder_minutes > 0)
                .then(|| dto::Reminder {
                    offset_minutes: settings.default_reminder_minutes,
                    message: String::new(),
                    sent: false,
                })
                .into_iter()
                .collect();
            let draft = LocalDraft {
                event: RwSignal::new(event),
                reminders: RwSignal::new(reminders),
                repeat: RwSignal::new(None),
                options: RwSignal::new(numbered(options)),
                channels: StoredValue::new(channels.clone()),
                clock,
                dirty: RwSignal::new(false),
                template: false,
                sync: None,
                new: true,
            };
            provide_context(draft);
            let localize = localize_note(&server);
            let channels = StoredValue::new(channels);
            let roles = StoredValue::new(roles);
            title("New event".to_string());
            // Each part follows the draft on its own. Drawing the whole page
            // again for every change made everything straight under it fade in.
            let key = (cache::server_now(), "new".to_string());
            let event = draft.event;
            let k = key.clone();
            let actions =
                move || view! { <PostButtons key=k.clone() event=event.get() clock=clock/> };
            let k = key.clone();
            let attendance = move || {
                let signups = unsaved_signups(&draft.options.get());
                view! { <SignupPanel server=k.0.clone() event="new".to_string() signups roles=roles.get_value()/> }
            };
            let k = key.clone();
            let reminders = move || {
                view! { <EventReminders key=k.clone() event=event.get() reminders=draft.reminders.get()/> }
            };
            let k = key.clone();
            let role_part = move || role_cells(k.clone(), &event.get(), roles.get_value());
            let embed = move || {
                let signups = unsaved_signups(&draft.options.get());
                embed_view(
                    &signups,
                    &roles.get_value(),
                    &event.get(),
                    clock,
                    String::new(),
                    localize,
                    now,
                )
            };
            let k = key.clone();
            let channel = move || {
                view! { <EventChannel key=k.clone() event=event.get() channels=channels.get_value()/> }
            };
            let slots = Slots {
                actions: actions.into_any(),
                series_note: Some(view! {
                    <p class="notice info">"Not saved yet. Nothing goes to Discord until you save or post it."</p>
                }
                .into_any()),
                attendance: attendance.into_any(),
                reminders: reminders.into_any(),
                roles: role_part.into_any(),
                embed: embed.into_any(),
                channel: channel.into_any(),
                status: view! { <p>"Not saved yet"</p> }.into_any(),
                activity: None,
            };
            let page = layout(key, event.into(), clock, slots);
            view! {
                <LeaveGuard dirty=draft.dirty/>
                {page}
            }
        },
    )
}

fn signups_cell(
    signups: Resource<Result<dto::Signups, crate::api::Failure>>,
    members: Resource<Result<Vec<dto::Member>, crate::api::Failure>>,
    roles: Resource<Result<Vec<dto::Role>, crate::api::Failure>>,
) -> impl IntoView {
    when(
        move || (signups.get(), members.get(), roles.get()).ready(),
        |(signups, members, roles)| {
            view! {
                <SignupPanel
                    server=cache::server_now()
                    event=cache::event_now()
                    signups=signups.clone()
                    members=if signups.editable { members } else { Vec::new() }
                    roles=roles
                />
            }
        },
    )
}

fn channel_cell(
    key: (String, String),
    event: Memo<dto::Event>,
    channels: Resource<Result<Vec<dto::Channel>, crate::api::Failure>>,
) -> impl IntoView {
    show(channels, move |channels| {
        let key = key.clone();
        move || view! { <EventChannel key=key.clone() event=event.get() channels=channels.clone()/> }
    })
}

fn reminders_cell(
    key: (String, String),
    event: Memo<dto::Event>,
    reminders: Resource<Result<Vec<dto::Reminder>, crate::api::Failure>>,
) -> impl IntoView {
    show(reminders, move |reminders| {
        let key = key.clone();
        move || view! { <EventReminders key=key.clone() event=event.get() reminders=reminders.clone()/> }
    })
}

fn roles_cell(
    key: (String, String),
    event: Memo<dto::Event>,
    roles: Resource<Result<Vec<dto::Role>, crate::api::Failure>>,
) -> impl IntoView {
    show(roles, move |roles| {
        let key = key.clone();
        move || role_cells(key.clone(), &event.get(), roles.clone())
    })
}

pub(crate) fn role_cells(
    key: (String, String),
    event: &dto::Event,
    roles: Vec<dto::Role>,
) -> impl IntoView + use<> {
    view! {
        <div>
            <p class="kicker">"Mentions"</p>
            <EventMentions key=key.clone() event=event.clone() roles=roles.clone()/>
        </div>
        <div>
            <p class="kicker">"Attendee role"</p>
            <EventAttendeeRole key=key.clone() event=event.clone() roles=roles.clone()/>
        </div>
        <div>
            <p class="kicker">"Restrictions"</p>
            <EventRestrictions key=key event=event.clone() roles/>
        </div>
    }
}

/// The same time on the clock a week on, as a duplicate is made.
fn week_later(
    clock: &format::Clock,
    start: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    let local = start.with_timezone(&clock.tz).naive_local() + chrono::Duration::days(7);
    clock
        .tz
        .from_local_datetime(&local)
        .earliest()
        .map(|next| next.with_timezone(&chrono::Utc))
        .unwrap_or(start + chrono::Duration::days(7))
}

#[allow(clippy::too_many_arguments)]
fn embed_cell(
    signups: Resource<Result<dto::Signups, crate::api::Failure>>,
    roles: Resource<Result<Vec<dto::Role>, crate::api::Failure>>,
    event: Memo<dto::Event>,
    clock: format::Clock,
    here: String,
    localize: &'static str,
    now: chrono::DateTime<chrono::Utc>,
) -> impl IntoView {
    when(
        move || (signups.get(), roles.get()).ready(),
        move |(signups, roles)| {
            let here = here.clone();
            move || {
                embed_view(
                    &signups,
                    &roles,
                    &event.get(),
                    clock,
                    here.clone(),
                    localize,
                    now,
                )
            }
        },
    )
}

/// The Discord post as it reads. `here`, the event's page, is empty for an
/// event not saved yet.
fn embed_view(
    signups: &dto::Signups,
    roles: &[dto::Role],
    event: &dto::Event,
    clock: format::Clock,
    here: String,
    localize: &'static str,
    now: chrono::DateTime<chrono::Utc>,
) -> impl IntoView + use<> {
    let event = event.clone();
    let description = event.description.clone();
    let location = event.location.clone();
    let image = event.image_url.clone();
    let color = event.color.clone();
    // A finished event's post keeps only its link to the web, as on Discord.
    let finished = matches!(
        event.status,
        EventStatus::Archived | EventStatus::Cancelled | EventStatus::Skipped
    );
    // The message text above the embed, as the post words it: @everyone, then each role.
    let mentions: Vec<String> = event
        .mention_everyone
        .then(|| "@everyone".to_string())
        .into_iter()
        .chain(
            event
                .mention_role_ids
                .iter()
                .filter_map(|id| roles.iter().find(|role| role.id == *id))
                .map(|role| format!("@{}", role.name)),
        )
        .collect();
    // Discord draws <t:…:F>, <t:…:t>, and <t:…:R> in place, each on a grey pill.
    let start_full = format!(
        "{} {}",
        format::format_long_date(clock.day(event.starts_at)),
        clock.clock(event.starts_at)
    );
    let end_time = clock.end(event.starts_at, event.duration_minutes);
    {
        let fields = signups
            .options
            .iter()
            .map(|opt| {
                let lines: Vec<String> = opt
                    .confirmed
                    .iter()
                    .map(|person| match person.guests {
                        0 => person.name.clone(),
                        guests => format!("{} (+{guests})", person.name),
                    })
                    .chain(
                        (opt.waiting_count > 0).then(|| format!("{} waiting", opt.waiting_count)),
                    )
                    .collect();
                let value = if lines.is_empty() {
                    view! { "-" }.into_any()
                } else {
                    lines
                        .iter()
                        .enumerate()
                        .map(|(i, line)| view! { {(i > 0).then(|| view! { <br/> })}{line.clone()} })
                        .collect_view()
                        .into_any()
                };
                view! {
                    <div class="d-field">
                        <p class="d-field-name">
                            {opt.emoji.clone()}" "
                            <strong>{opt.name.clone()}</strong>
                            " ("{spots(opt.confirmed_count, opt.capacity)}")"
                        </p>
                        <p class="d-field-value">{value}</p>
                    </div>
                }
            })
            .collect_view();
        // Each option's button, then "+X" right after it where the option takes guests.
        let buttons = signups
            .options
            .iter()
            .map(|opt| {
                let label = if opt.emoji.trim().is_empty() { "Option".to_string() } else { opt.emoji.clone() };
                view! {
                    <button class="d-btn" type="button" disabled>{label}</button>
                    {(opt.max_guests > 0).then(|| view! {
                        <button class="d-btn" type="button" disabled>{opt.emoji.clone()}" +X"</button>
                    })}
                }
            })
            .collect_view();
        view! {
            <div class="discord">
                {(!mentions.is_empty()).then(|| view! {
                    <p class="d-content">
                        {mentions.iter().map(|mention| view! { <span class="d-mention">{mention.clone()}</span>" " }).collect_view()}
                    </p>
                })}
                <div class="embed">
                    {crate::paint("stripe", color.clone())}
                    <h3>{event.title.clone()}</h3>
                    {(!description.is_empty()).then(|| view! { <div class="d-desc md" inner_html=crate::markdown::render(&description)></div> })}
                    {(!location.is_empty()).then(|| view! {
                        <p class="d-kicker">"Location"</p>
                        <p class="d-desc">"📍 "{location.clone()}</p>
                    })}
                    <p class="d-kicker">"Time"</p>
                    <p class="d-desc"><span class="d-time">{start_full}</span>" - "<span class="d-time">{end_time}</span></p>
                    {event.calendar_url.clone().map(|url| view! { <p class="d-links"><a href=url>"+"</a></p> })}
                    <p class="d-desc">"🕐 "<span class="d-time">{format::format_rel(event.starts_at, now)}</span></p>
                    {(event.status != EventStatus::Posted).then(|| view! { <p class="d-desc"><em>{status_label(event.status.as_str())}</em></p> })}
                    <div class="d-fields">{fields}</div>
                    {image.as_ref().map(|url| view! { <img class="d-image" src=url.clone() alt=""/> })}
                </div>
                <div class="btn-row">
                    {(!finished).then_some(buttons)}
                    {if here.is_empty() {
                        view! { <button class="d-btn link" type="button" aria-label="The event's page" disabled><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M19 19H5V5h7V3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14c1.1 0 2-.9 2-2v-7h-2v7zM14 3v2h3.59l-9.83 9.83 1.41 1.41L19 6.41V10h2V3h-7z"/></svg></button> }.into_any()
                    } else {
                        view! { <A href=here.clone() attr:class="d-btn link" attr:title="The event's page" attr:aria-label="The event's page"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M19 19H5V5h7V3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14c1.1 0 2-.9 2-2v-7h-2v7zM14 3v2h3.59l-9.83 9.83 1.41 1.41L19 6.41V10h2V3h-7z"/></svg></A> }.into_any()
                    }}
                </div>
                <p class="why">"Times as they read on this site. "{localize}</p>
            </div>
        }
    }
}
