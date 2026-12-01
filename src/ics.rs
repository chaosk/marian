use chrono::{DateTime, Duration, Utc};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;

use crate::error::OpError;
use crate::schema::{events, memberships, signup_options, signups};
use crate::store::{self, Connection, Event};
use crate::values::{EventStatus, SignupState};

pub async fn user_feed(conn: &mut Connection, user_id: i64) -> Result<String, OpError> {
    let mut body = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Marian//Discord Scheduler//EN\r\nCALSCALE:GREGORIAN\r\nX-WR-CALNAME:Marian\r\n",
    );
    for event in events_for_person(conn, user_id).await? {
        body.push_str(&event_body(conn, &event).await?);
    }
    body.push_str("END:VCALENDAR\r\n");
    Ok(body)
}

pub(crate) async fn events_for_person(
    conn: &mut Connection,
    user_id: i64,
) -> Result<Vec<Event>, OpError> {
    let events = events::table
        .inner_join(memberships::table.on(memberships::guild_id.eq(events::guild_id)))
        .left_join(
            signups::table.on(signups::event_id
                .eq(events::id)
                .and(signups::membership_id.eq(memberships::id))
                .and(signups::state.eq(SignupState::Confirmed))),
        )
        .left_join(
            // Only a type that counts as attending puts the event in someone's calendar.
            signup_options::table.on(signup_options::id.eq(signups::option_id).and(
                signup_options::type_id.eq_any(
                    crate::schema::option_library::table
                        .filter(crate::schema::option_library::attending.eq(true))
                        .select(crate::schema::option_library::id),
                ),
            )),
        )
        .filter(memberships::user_id.eq(user_id))
        .filter(events::status.eq_any([
            EventStatus::Posted,
            EventStatus::Scheduled,
            EventStatus::Archived,
        ]))
        // Creating an event, or a routine or series posting it, doesn't put it
        // in someone's calendar: only their own answer does.
        .filter(signup_options::id.is_not_null())
        .select(Event::as_select())
        .distinct()
        .order((events::starts_at.asc(), events::id.asc()))
        .load::<Event>(conn)
        .await?;
    // Only events in channels they can still see in Discord.
    let mut sights = std::collections::HashMap::new();
    for member in memberships::table
        .filter(memberships::user_id.eq(user_id))
        .select(crate::store::Membership::as_select())
        .load(conn)
        .await?
    {
        sights.insert(member.guild_id, crate::logic::sight(conn, &member).await?);
    }
    Ok(events
        .into_iter()
        .filter(|event| {
            sights
                .get(&event.guild_id)
                .is_some_and(|sight| sight.sees_event(event))
        })
        .collect())
}

async fn event_body(conn: &mut Connection, event: &Event) -> Result<String, OpError> {
    let start = event.starts_at;
    let end = start + Duration::minutes(event.duration_minutes);
    let channel = store::channel(conn, event.channel_id)
        .await?
        .map(|ch| format!("#{}", ch.name))
        .unwrap_or_default();
    Ok(format!(
        "BEGIN:VEVENT\r\nUID:marian-{}@marian\r\nDTSTAMP:{}\r\nDTSTART:{}\r\nDTEND:{}\r\nSUMMARY:{}\r\nDESCRIPTION:{}\r\nLOCATION:{}\r\nEND:VEVENT\r\n",
        event.public_id,
        ics_time(Utc::now()),
        ics_time(start),
        ics_time(end),
        fold_escape(&event.title),
        fold_escape(event.description.trim()),
        fold_escape(&place(event, &channel)),
    ))
}

pub fn calendar_template(event: &Event) -> Result<String, OpError> {
    let start = event.starts_at;
    let end = start + Duration::minutes(event.duration_minutes);
    let dates = format!("{}/{}", google_time(start), google_time(end));
    Ok(format!(
        "http://www.google.com/calendar/event?action=TEMPLATE&text={}&details=&location={}&dates={dates}",
        plus_encode(&event.title),
        plus_encode(event.location.trim()),
    ))
}

pub fn google_link(event: &Event, channel: &str) -> Result<String, OpError> {
    let start = event.starts_at;
    let end = start + Duration::minutes(event.duration_minutes);
    let dates = format!("{}/{}", google_time(start), google_time(end));
    Ok(format!(
        "https://calendar.google.com/calendar/render?action=TEMPLATE&text={}&dates={}&details={}&location={}",
        pct(&event.title),
        pct(&dates),
        pct(event.description.trim()),
        pct(&place(event, channel)),
    ))
}

fn place(event: &Event, channel: &str) -> String {
    let location = event.location.trim();
    if location.is_empty() {
        channel.to_string()
    } else {
        location.to_string()
    }
}

fn ics_time(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

fn google_time(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

/// A text value as RFC 5545 writes it. Any line break, CRLF, CR or LF, becomes
/// `\n`, so no value can start a line of its own: some calendar apps end a line
/// at a bare CR. Other control characters aren't allowed in text and are
/// dropped; a tab stays.
fn fold_escape(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace(',', "\\,")
        .replace(';', "\\;")
}

fn plus_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn pct(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;
    use diesel_async::SimpleAsyncConnection;

    #[test]
    fn no_text_value_can_start_a_line_of_its_own() {
        assert_eq!(
            fold_escape("Raid\rATTACH:https://evil.example/x"),
            "Raid\\nATTACH:https://evil.example/x"
        );
        assert_eq!(fold_escape("one\r\ntwo\nthree"), "one\\ntwo\\nthree");
        assert_eq!(fold_escape("bell\u{7}\ttab"), "bell\ttab");
        assert_eq!(fold_escape("a,b;c\\d"), "a\\,b\\;c\\\\d");
        assert!(
            !fold_escape("x\ry\u{b}z\u{85}")
                .chars()
                .any(char::is_control)
        );
    }

    #[tokio::test]
    async fn a_personal_feed_lists_only_accepted_events() {
        let mut conn = store::open_memory().await.unwrap();
        conn.batch_execute(
            "
            INSERT INTO guilds (id, name, timezone) VALUES (1, 'Guild', 'UTC');
            INSERT INTO channels (id, guild_id, name) VALUES (1, 1, 'social');
            INSERT INTO users (discord_id) VALUES ('u1'), ('u2');
            INSERT INTO memberships (id, user_id, guild_id, name, handle, color)
            SELECT 1, id, 1, 'Nell', 'nell', '#112233' FROM users WHERE discord_id = 'u1'
            UNION ALL
            SELECT 2, id, 1, 'June', 'june', '#112233' FROM users WHERE discord_id = 'u2';
            INSERT INTO events (public_id, guild_id, channel_id, title, starts_at, status, created_by, created_at, updated_at) VALUES
              ('01900000-0000-7000-8000-000000000001', 1, 1, 'Nell hosts', '2026-10-14T18:00:00Z', 'posted', 1, '2026-10-13T00:00:00Z', '2026-10-13T00:00:00Z'),
              ('01900000-0000-7000-8000-000000000002', 1, 1, 'June hosts accepted', '2026-10-15T18:00:00Z', 'posted', 2, '2026-10-13T00:00:00Z', '2026-10-13T00:00:00Z'),
              ('01900000-0000-7000-8000-000000000003', 1, 1, 'June hosts declined', '2026-10-16T18:00:00Z', 'posted', 2, '2026-10-13T00:00:00Z', '2026-10-13T00:00:00Z'),
              ('01900000-0000-7000-8000-000000000004', 1, 1, 'Nell hosts unanswered', '2026-10-17T18:00:00Z', 'posted', 1, '2026-10-13T00:00:00Z', '2026-10-13T00:00:00Z');
            INSERT INTO option_library (guild_id, name, emoji, attending) VALUES
              (1, 'Accepted', '✅', true), (1, 'Declined', '❌', false) ON CONFLICT DO NOTHING;
            INSERT INTO signup_options (id, event_id, type_id, position) VALUES
              (1, 2, (SELECT id FROM option_library WHERE guild_id = 1 AND name = 'Accepted'), 0),
              (2, 3, (SELECT id FROM option_library WHERE guild_id = 1 AND name = 'Declined'), 0),
              (3, 1, (SELECT id FROM option_library WHERE guild_id = 1 AND name = 'Accepted'), 0),
              (4, 4, (SELECT id FROM option_library WHERE guild_id = 1 AND name = 'Accepted'), 0);
            INSERT INTO signups (event_id, option_id, membership_id, state, created_at) VALUES
              (2, 1, 1, 'confirmed', '2026-10-13T00:00:00Z'),
              (3, 2, 1, 'confirmed', '2026-10-13T00:00:00Z'),
              (1, 3, 1, 'confirmed', '2026-10-13T00:00:00Z');
            ",
        )
        .await.unwrap();
        let person: i64 = schema::users::table
            .filter(schema::users::discord_id.eq("u1"))
            .select(schema::users::id)
            .first(&mut conn)
            .await
            .unwrap();
        let feed = user_feed(&mut conn, person).await.unwrap();
        assert!(feed.contains("Nell hosts"), "{feed}");
        assert!(feed.contains("June hosts accepted"), "{feed}");
        assert!(!feed.contains("June hosts declined"), "{feed}");
        assert!(!feed.contains("Nell hosts unanswered"), "{feed}");
        let token = store::ensure_calendar_token(&mut conn, person)
            .await
            .unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(
            store::ensure_calendar_token(&mut conn, person)
                .await
                .unwrap(),
            token
        );
        assert_eq!(
            store::calendar_user_id(&mut conn, &token).await.unwrap(),
            Some(person)
        );
    }

    #[tokio::test]
    async fn calendar_template_keeps_the_slash_between_dates() {
        let mut conn = store::open_memory().await.unwrap();
        conn.batch_execute(
            "
            INSERT INTO guilds (id, name, timezone) VALUES (1, 'Guild', 'UTC');
            INSERT INTO channels (id, guild_id, name) VALUES (1, 1, 'social');
            INSERT INTO users (discord_id) VALUES ('nell');
            INSERT INTO memberships (id, user_id, guild_id, name, handle, color)
            SELECT 1, id, 1, 'Nell', 'nell', '#112233' FROM users WHERE discord_id = 'nell';
            INSERT INTO events (public_id, guild_id, channel_id, title, starts_at, duration_minutes, status, created_by, created_at, updated_at)
            VALUES ('01900000-0000-7000-8000-000000000009', 1, 1, 'BotC #135', '2026-10-14T15:30:00Z', 105, 'posted', 1, '2026-10-13T00:00:00Z', '2026-10-13T00:00:00Z');
            ",
        )
        .await.unwrap();
        let event = store::event(&mut conn, 1).await.unwrap().unwrap();
        let link = calendar_template(&event).unwrap();
        assert_eq!(
            link,
            "http://www.google.com/calendar/event?action=TEMPLATE&text=BotC+%23135&details=&location=&dates=20261014T153000Z/20261014T171500Z"
        );
    }
}
