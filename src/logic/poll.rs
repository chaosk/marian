//! Polls: a question with options people vote on by button in Discord or on
//! the website, until it closes at its time or someone closes it. Closing
//! turns its message into the results; reopening puts the buttons back.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use uuid::Uuid;

use super::access::can_create;
use super::db::{log, must_guild, must_membership, must_role, plain_spaces, role_names};
use super::discord::mention_role_ids;
use super::model::{ButtonTone, DiscordField};
use super::routine::PollButton;
use crate::clock;
use crate::error::OpError;
use crate::jobs::DiscordJob;
use crate::schema::{self, poll_options, poll_votes, polls};
use crate::store::{self, Connection};

/// The most options a poll has, and the fewest.
pub const MAX_OPTIONS: usize = 10;
const MIN_OPTIONS: usize = 2;
/// Discord's limit on a button's label.
const MAX_LABEL: usize = 80;
/// How far ahead a poll may close.
const MAX_DAYS: i64 = 92;

#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = schema::polls)]
pub struct Poll {
    pub id: i64,
    pub public_id: Uuid,
    pub guild_id: i64,
    pub channel_id: i64,
    pub title: String,
    pub description: String,
    pub closes_at: DateTime<Utc>,
    pub closed: bool,
    pub multiple: bool,
    pub mention_everyone: bool,
    pub mention_role_ids: Vec<i64>,
    pub restrict_role_ids: Vec<i64>,
    pub discord_message_id: Option<String>,
    pub created_by: Option<i64>,
    pub created_at: DateTime<Utc>,
}

impl Poll {
    /// Whether it takes votes at `now`: not closed, and its time not up, even
    /// if the task that closes it hasn't run yet.
    pub fn open_at(&self, now: DateTime<Utc>) -> bool {
        !self.closed && self.closes_at > now
    }
}

#[derive(Debug, Clone, PartialEq, Queryable, Selectable)]
#[diesel(table_name = schema::poll_options)]
pub struct PollOption {
    pub id: i64,
    pub public_id: Uuid,
    pub poll_id: i64,
    pub label: String,
    pub position: i64,
}

/// A poll as it's saved: everything but its options' votes.
#[derive(Debug, Clone, Default)]
pub struct PollInput {
    pub channel_id: i64,
    pub title: String,
    pub description: String,
    pub closes_at: DateTime<Utc>,
    pub multiple: bool,
    /// In order. An option with an id keeps it and its votes; one without is
    /// new. An option left out is removed, with its votes.
    pub options: Vec<OptionInput>,
    pub mention_everyone: bool,
    pub mention_role_ids: Vec<i64>,
    pub restrict_role_ids: Vec<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct OptionInput {
    pub id: Option<i64>,
    pub label: String,
}

/// What a poll's Discord message shows.
#[derive(Debug, Clone)]
pub struct PollPost {
    pub channel_discord_id: String,
    pub message_id: Option<String>,
    pub title: String,
    pub body: String,
    pub fields: Vec<DiscordField>,
    /// None once it's closed: the message is its results.
    pub buttons: Vec<PollButton>,
    pub mention_everyone: bool,
    pub mention_roles: Vec<String>,
}

/// One option with its votes, in order.
#[derive(Debug, Clone, PartialEq)]
pub struct Tally {
    pub option: PollOption,
    /// Voters' names, earliest vote first.
    pub voters: Vec<String>,
    pub voter_ids: Vec<i64>,
}

pub async fn must_poll(conn: &mut Connection, id: i64) -> Result<Poll, OpError> {
    polls::table
        .find(id)
        .select(Poll::as_select())
        .first(conn)
        .await
        .optional()?
        .ok_or(OpError::NotFound)
}

/// A poll's row key from its public id, within one server.
pub async fn poll_in_guild(
    conn: &mut Connection,
    guild_id: i64,
    public_id: &str,
) -> Result<i64, OpError> {
    let Some(public) = crate::ids::parse_event_id(public_id) else {
        return Err(OpError::NotFound);
    };
    polls::table
        .filter(polls::public_id.eq(public))
        .filter(polls::guild_id.eq(guild_id))
        .filter(polls::routine_run_id.is_null())
        .select(polls::id)
        .first(conn)
        .await
        .optional()?
        .ok_or(OpError::NotFound)
}

/// A poll and one of its options from the public ids a Discord button carries.
pub async fn poll_button(
    conn: &mut Connection,
    poll: Uuid,
    option: Uuid,
) -> Result<Option<(i64, i64)>, OpError> {
    Ok(poll_options::table
        .inner_join(polls::table)
        .filter(polls::public_id.eq(poll))
        .filter(polls::routine_run_id.is_null())
        .filter(poll_options::public_id.eq(option))
        .select((polls::id, poll_options::id))
        .first(conn)
        .await
        .optional()?)
}

/// An option's row key from its public id, on one poll.
pub async fn option_on_poll(
    conn: &mut Connection,
    poll_id: i64,
    public_id: &str,
) -> Result<i64, OpError> {
    let Ok(public) = Uuid::parse_str(public_id.trim()) else {
        return Err(OpError::message("That option isn't on this poll."));
    };
    poll_options::table
        .filter(poll_options::poll_id.eq(poll_id))
        .filter(poll_options::public_id.eq(public))
        .select(poll_options::id)
        .first(conn)
        .await
        .optional()?
        .ok_or_else(|| OpError::message("That option isn't on this poll."))
}

pub async fn options_of(conn: &mut Connection, poll_id: i64) -> Result<Vec<PollOption>, OpError> {
    Ok(poll_options::table
        .filter(poll_options::poll_id.eq(poll_id))
        .order((poll_options::position.asc(), poll_options::id.asc()))
        .select(PollOption::as_select())
        .load(conn)
        .await?)
}

/// Each option with who voted for it.
pub async fn tally(conn: &mut Connection, poll_id: i64) -> Result<Vec<Tally>, OpError> {
    let options = options_of(conn, poll_id).await?;
    let votes: Vec<(i64, i64, String)> = poll_votes::table
        .inner_join(schema::memberships::table)
        .filter(poll_votes::poll_id.eq(poll_id))
        .order((
            poll_votes::created_at.asc(),
            poll_votes::membership_id.asc(),
        ))
        .select((
            poll_votes::option_id,
            poll_votes::membership_id,
            schema::memberships::name,
        ))
        .load(conn)
        .await?;
    let mut by_option: HashMap<i64, (Vec<String>, Vec<i64>)> = HashMap::new();
    for (option, member, name) in votes {
        let entry = by_option.entry(option).or_default();
        entry.0.push(name);
        entry.1.push(member);
    }
    Ok(options
        .into_iter()
        .map(|option| {
            let (voters, voter_ids) = by_option.remove(&option.id).unwrap_or_default();
            Tally {
                option,
                voters,
                voter_ids,
            }
        })
        .collect())
}

/// The options with the most votes, when anyone voted.
pub fn leaders(tally: &[Tally]) -> Vec<&Tally> {
    let most = tally.iter().map(|row| row.voters.len()).max().unwrap_or(0);
    if most == 0 {
        return Vec::new();
    }
    tally
        .iter()
        .filter(|row| row.voters.len() == most)
        .collect()
}

/// Whether `actor` may change, close, reopen or delete the poll: whoever made
/// it, or a server manager.
pub async fn can_manage(
    conn: &mut Connection,
    poll: &Poll,
    actor_id: i64,
) -> Result<bool, OpError> {
    let actor = must_membership(conn, actor_id).await?;
    Ok(actor.guild_id == poll.guild_id
        && (actor.server_manager || poll.created_by == Some(actor.id)))
}

async fn require_manager(conn: &mut Connection, poll: &Poll, actor_id: i64) -> Result<(), OpError> {
    if can_manage(conn, poll, actor_id).await? {
        Ok(())
    } else {
        Err(OpError::message(
            "Only whoever made this poll, or someone who runs the server, can change it.",
        ))
    }
}

/// Whether `membership_id` may vote: anyone, unless the poll is limited to
/// roles; server managers always.
pub async fn may_vote(
    conn: &mut Connection,
    poll: &Poll,
    membership_id: i64,
) -> Result<bool, OpError> {
    let user = must_membership(conn, membership_id).await?;
    if user.guild_id != poll.guild_id {
        return Ok(false);
    }
    if user.server_manager || poll.restrict_role_ids.is_empty() {
        return Ok(true);
    }
    let roles = store::membership_role_ids(conn, &user).await?;
    Ok(poll
        .restrict_role_ids
        .iter()
        .any(|role| roles.contains(role)))
}

struct Clean {
    title: String,
    description: String,
    options: Vec<OptionInput>,
}

async fn clean(
    conn: &mut Connection,
    guild_id: i64,
    input: &PollInput,
    now: DateTime<Utc>,
    check_close: bool,
) -> Result<Clean, OpError> {
    let title = plain_spaces(input.title.trim());
    if title.is_empty() || title.chars().count() > 120 {
        return Err(OpError::from(crate::msg!("err-title-length")));
    }
    let description = input.description.trim().to_string();
    if description.chars().count() > 2000 {
        return Err(OpError::from(crate::msg!("err-description-length")));
    }
    let mut options = Vec::new();
    let mut seen = Vec::new();
    for option in &input.options {
        let label = plain_spaces(option.label.trim());
        if label.is_empty() {
            continue;
        }
        if label.chars().count() > MAX_LABEL {
            return Err(OpError::message(format!(
                "Keep each option to {MAX_LABEL} characters."
            )));
        }
        let key = label.to_lowercase();
        if seen.contains(&key) {
            return Err(OpError::message(format!("“{label}” is on the poll twice.")));
        }
        seen.push(key);
        options.push(OptionInput {
            id: option.id,
            label,
        });
    }
    if options.len() < MIN_OPTIONS {
        return Err(OpError::message("Give the poll at least two options."));
    }
    if options.len() > MAX_OPTIONS {
        return Err(OpError::message(format!(
            "A poll has at most {MAX_OPTIONS} options."
        )));
    }
    if check_close {
        if input.closes_at <= now {
            return Err(OpError::message("Pick a closing time that's still ahead."));
        }
        if input.closes_at > now + Duration::days(MAX_DAYS) {
            return Err(OpError::message(
                "A poll can stay open for at most three months.",
            ));
        }
    }
    if !store::channel(conn, input.channel_id)
        .await?
        .is_some_and(|channel| channel.guild_id == guild_id)
    {
        return Err(OpError::message("Pick a channel."));
    }
    for role_id in input
        .mention_role_ids
        .iter()
        .chain(input.restrict_role_ids.iter())
    {
        if must_role(conn, *role_id).await?.guild_id != guild_id {
            return Err(OpError::from(crate::msg!("err-selected-role-elsewhere")));
        }
    }
    Ok(Clean {
        title,
        description,
        options,
    })
}

#[derive(Insertable)]
#[diesel(table_name = schema::polls)]
struct NewPoll<'a> {
    public_id: Uuid,
    guild_id: i64,
    channel_id: i64,
    title: &'a str,
    description: &'a str,
    closes_at: DateTime<Utc>,
    multiple: bool,
    mention_everyone: bool,
    mention_role_ids: &'a [i64],
    restrict_role_ids: &'a [i64],
    created_by: Option<i64>,
    created_at: DateTime<Utc>,
}

#[derive(Insertable)]
#[diesel(table_name = schema::poll_options)]
struct NewOption<'a> {
    public_id: Uuid,
    poll_id: i64,
    label: &'a str,
    position: i64,
}

/// Makes a poll and posts it. Anyone who can create events can make one.
pub async fn create_poll(
    conn: &mut Connection,
    guild_id: i64,
    actor_id: i64,
    input: &PollInput,
    now: DateTime<Utc>,
) -> Result<(i64, Uuid, Vec<DiscordJob>), OpError> {
    store::with_tx(conn, async |tx| {
        let actor = must_membership(tx, actor_id).await?;
        if actor.guild_id != guild_id {
            return Err(OpError::from(crate::msg!("err-person-elsewhere")));
        }
        let settings = store::settings(tx, guild_id).await?;
        let roles = store::membership_role_ids(tx, &actor).await?;
        if !can_create(&actor, &settings, &roles) {
            return Err(OpError::message(
                "This server lets only some roles make polls, and you don't have one of them.",
            ));
        }
        let clean = clean(tx, guild_id, input, now, true).await?;
        let public_id = crate::ids::event_id();
        let id: i64 = diesel::insert_into(polls::table)
            .values(&NewPoll {
                public_id,
                guild_id,
                channel_id: input.channel_id,
                title: &clean.title,
                description: &clean.description,
                closes_at: input.closes_at,
                multiple: input.multiple,
                mention_everyone: input.mention_everyone,
                mention_role_ids: &input.mention_role_ids,
                restrict_role_ids: &input.restrict_role_ids,
                created_by: Some(actor.id),
                created_at: now,
            })
            .returning(polls::id)
            .get_result(tx)
            .await?;
        for (position, option) in clean.options.iter().enumerate() {
            insert_option(tx, id, &option.label, position as i64).await?;
        }
        log(
            tx,
            guild_id,
            None,
            &format!("{} made the poll {}.", actor.name, clean.title),
        )
        .await?;
        Ok((id, public_id, vec![DiscordJob::poll(id)]))
    })
    .await
}

async fn insert_option(
    conn: &mut Connection,
    poll_id: i64,
    label: &str,
    position: i64,
) -> Result<(), OpError> {
    diesel::insert_into(poll_options::table)
        .values(&NewOption {
            public_id: crate::ids::event_id(),
            poll_id,
            label,
            position,
        })
        .execute(conn)
        .await?;
    Ok(())
}

/// Changes a poll. A posted poll stays in its channel. Options left out go,
/// with their votes; a poll made single-choice keeps each person's first vote.
/// A closed poll keeps its closing time: reopening it sets a new one.
pub async fn update_poll(
    conn: &mut Connection,
    poll_id: i64,
    actor_id: i64,
    input: &PollInput,
    now: DateTime<Utc>,
) -> Result<Vec<DiscordJob>, OpError> {
    store::with_tx(conn, async |tx| {
        let poll = must_poll(tx, poll_id).await?;
        require_manager(tx, &poll, actor_id).await?;
        if input.channel_id != poll.channel_id && poll.discord_message_id.is_some() {
            return Err(OpError::message("A posted poll stays in its channel."));
        }
        let moved = input.closes_at != poll.closes_at;
        let clean = clean(tx, poll.guild_id, input, now, !poll.closed && moved).await?;
        let closes_at = if poll.closed {
            poll.closes_at
        } else {
            input.closes_at
        };
        diesel::update(polls::table.find(poll.id))
            .set((
                polls::channel_id.eq(input.channel_id),
                polls::title.eq(&clean.title),
                polls::description.eq(&clean.description),
                polls::closes_at.eq(closes_at),
                polls::multiple.eq(input.multiple),
                polls::mention_everyone.eq(input.mention_everyone),
                polls::mention_role_ids.eq(&input.mention_role_ids),
                polls::restrict_role_ids.eq(&input.restrict_role_ids),
            ))
            .execute(tx)
            .await?;
        let existing = options_of(tx, poll.id).await?;
        let kept: Vec<i64> = clean
            .options
            .iter()
            .filter_map(|option| option.id)
            .collect();
        if kept
            .iter()
            .any(|id| !existing.iter().any(|option| option.id == *id))
        {
            return Err(OpError::message("That option isn't on this poll."));
        }
        let gone: Vec<i64> = existing
            .iter()
            .map(|option| option.id)
            .filter(|id| !kept.contains(id))
            .collect();
        if !gone.is_empty() {
            diesel::delete(poll_options::table.filter(poll_options::id.eq_any(&gone)))
                .execute(tx)
                .await?;
        }
        for (position, option) in clean.options.iter().enumerate() {
            match option.id {
                Some(id) => {
                    diesel::update(poll_options::table.find(id))
                        .set((
                            poll_options::label.eq(&option.label),
                            poll_options::position.eq(position as i64),
                        ))
                        .execute(tx)
                        .await?;
                }
                None => insert_option(tx, poll.id, &option.label, position as i64).await?,
            }
        }
        if poll.multiple && !input.multiple {
            keep_first_votes(tx, poll.id).await?;
        }
        Ok(vec![DiscordJob::poll(poll.id)])
    })
    .await
}

/// Leaves each voter only their earliest vote on the poll.
async fn keep_first_votes(conn: &mut Connection, poll_id: i64) -> Result<(), OpError> {
    diesel::sql_query(
        "DELETE FROM poll_votes v USING ( \
           SELECT option_id, membership_id, row_number() OVER ( \
             PARTITION BY membership_id ORDER BY created_at, option_id) AS n \
           FROM poll_votes WHERE poll_id = $1) ranked \
         WHERE v.option_id = ranked.option_id AND v.membership_id = ranked.membership_id \
           AND ranked.n > 1",
    )
    .bind::<diesel::sql_types::BigInt, _>(poll_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// A vote for `option_id`, or taking it back when it's there. On a
/// single-choice poll a vote replaces the person's other one.
pub async fn cast_poll(
    conn: &mut Connection,
    poll_id: i64,
    option_id: i64,
    membership_id: i64,
    now: DateTime<Utc>,
) -> Result<Vec<DiscordJob>, OpError> {
    store::with_tx(conn, async |tx| {
        let poll = must_poll(tx, poll_id).await?;
        if !poll.open_at(now) {
            return Err(OpError::from(crate::msg!("err-poll-closed")));
        }
        let on_poll = poll_options::table
            .find(option_id)
            .filter(poll_options::poll_id.eq(poll.id))
            .count()
            .get_result::<i64>(tx)
            .await?
            > 0;
        if !on_poll {
            return Err(OpError::from(crate::msg!("err-poll-option-missing")));
        }
        let user = must_membership(tx, membership_id).await?;
        if user.guild_id != poll.guild_id {
            return Err(OpError::from(crate::msg!("err-person-elsewhere")));
        }
        if has_vote(tx, option_id, membership_id).await? {
            take_vote(tx, option_id, membership_id).await?;
            return Ok(vec![DiscordJob::poll(poll.id)]);
        }
        // Taking a vote back is always allowed; casting one asks for the
        // roles the poll is limited to.
        if !may_vote(tx, &poll, membership_id).await? {
            let names = role_names(tx, &poll.restrict_role_ids).await?;
            return Err(OpError::from(crate::msg!(
                "err-poll-limited",
                roles = crate::i18n::each(|lang| crate::i18n::list_or(lang, &names)),
            )));
        }
        if !poll.multiple {
            diesel::delete(
                poll_votes::table
                    .filter(poll_votes::poll_id.eq(poll.id))
                    .filter(poll_votes::membership_id.eq(membership_id)),
            )
            .execute(tx)
            .await?;
        }
        add_vote(tx, poll.id, option_id, membership_id, now).await?;
        Ok(vec![DiscordJob::poll(poll.id)])
    })
    .await
}

pub(super) async fn has_vote(
    conn: &mut Connection,
    option_id: i64,
    membership_id: i64,
) -> Result<bool, OpError> {
    Ok(poll_votes::table
        .find((option_id, membership_id))
        .count()
        .get_result::<i64>(conn)
        .await?
        > 0)
}

pub(super) async fn take_vote(
    conn: &mut Connection,
    option_id: i64,
    membership_id: i64,
) -> Result<(), OpError> {
    diesel::delete(poll_votes::table.find((option_id, membership_id)))
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) async fn add_vote(
    conn: &mut Connection,
    poll_id: i64,
    option_id: i64,
    membership_id: i64,
    now: DateTime<Utc>,
) -> Result<(), OpError> {
    diesel::insert_into(poll_votes::table)
        .values((
            poll_votes::option_id.eq(option_id),
            poll_votes::membership_id.eq(membership_id),
            poll_votes::poll_id.eq(poll_id),
            poll_votes::created_at.eq(now),
        ))
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

/// Closes a poll now, before its time.
pub async fn close_poll(
    conn: &mut Connection,
    poll_id: i64,
    actor_id: i64,
    now: DateTime<Utc>,
) -> Result<Vec<DiscordJob>, OpError> {
    store::with_tx(conn, async |tx| {
        let poll = must_poll(tx, poll_id).await?;
        require_manager(tx, &poll, actor_id).await?;
        if poll.closed {
            return Ok(Vec::new());
        }
        let actor = must_membership(tx, actor_id).await?;
        shut(tx, &poll, now.min(poll.closes_at)).await?;
        log(
            tx,
            poll.guild_id,
            None,
            &format!("{} closed the poll {}.", actor.name, poll.title),
        )
        .await?;
        Ok(vec![DiscordJob::poll(poll.id)])
    })
    .await
}

async fn shut(conn: &mut Connection, poll: &Poll, at: DateTime<Utc>) -> Result<(), OpError> {
    diesel::update(polls::table.find(poll.id))
        .set((polls::closed.eq(true), polls::closes_at.eq(at)))
        .execute(conn)
        .await?;
    Ok(())
}

/// Opens a closed poll again until `closes_at`, its votes as they were.
pub async fn reopen_poll(
    conn: &mut Connection,
    poll_id: i64,
    actor_id: i64,
    closes_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<DiscordJob>, OpError> {
    store::with_tx(conn, async |tx| {
        let poll = must_poll(tx, poll_id).await?;
        require_manager(tx, &poll, actor_id).await?;
        if closes_at <= now {
            return Err(OpError::message("Pick a closing time that's still ahead."));
        }
        if closes_at > now + Duration::days(MAX_DAYS) {
            return Err(OpError::message(
                "A poll can stay open for at most three months.",
            ));
        }
        let actor = must_membership(tx, actor_id).await?;
        diesel::update(polls::table.find(poll.id))
            .set((polls::closed.eq(false), polls::closes_at.eq(closes_at)))
            .execute(tx)
            .await?;
        if poll.closed {
            log(
                tx,
                poll.guild_id,
                None,
                &format!("{} reopened the poll {}.", actor.name, poll.title),
            )
            .await?;
        }
        Ok(vec![DiscordJob::poll(poll.id)])
    })
    .await
}

/// Deletes a poll, its votes, and its Discord message.
pub async fn delete_poll(
    conn: &mut Connection,
    poll_id: i64,
    actor_id: i64,
) -> Result<Vec<DiscordJob>, OpError> {
    store::with_tx(conn, async |tx| {
        let poll = must_poll(tx, poll_id).await?;
        require_manager(tx, &poll, actor_id).await?;
        let actor = must_membership(tx, actor_id).await?;
        let channel = store::channel(tx, poll.channel_id)
            .await?
            .and_then(|channel| channel.discord_id)
            .filter(|id| !id.is_empty());
        diesel::delete(polls::table.find(poll.id))
            .execute(tx)
            .await?;
        log(
            tx,
            poll.guild_id,
            None,
            &format!("{} deleted the poll {}.", actor.name, poll.title),
        )
        .await?;
        Ok(match (channel, poll.discord_message_id) {
            (Some(channel), Some(message)) => vec![DiscordJob::unpost(channel, message)],
            _ => Vec::new(),
        })
    })
    .await
}

/// Closes a poll whose time is up. The task worker calls this at its time.
pub async fn close_due(
    conn: &mut Connection,
    poll_id: i64,
    now: DateTime<Utc>,
) -> Result<Vec<DiscordJob>, OpError> {
    let Some(poll) = polls::table
        .find(poll_id)
        .filter(polls::routine_run_id.is_null())
        .select(Poll::as_select())
        .first(conn)
        .await
        .optional()?
    else {
        return Ok(Vec::new());
    };
    if poll.closed || poll.closes_at > now {
        return Ok(Vec::new());
    }
    shut(conn, &poll, poll.closes_at).await?;
    log(
        conn,
        poll.guild_id,
        None,
        &format!("The poll {} closed.", poll.title),
    )
    .await?;
    Ok(vec![DiscordJob::poll(poll.id)])
}

/// When an open poll closes, for the task worker; none once it's closed or gone.
pub async fn closing_time(
    conn: &mut Connection,
    poll_id: i64,
) -> Result<Option<(i64, DateTime<Utc>)>, OpError> {
    Ok(polls::table
        .find(poll_id)
        .filter(polls::closed.eq(false))
        .filter(polls::routine_run_id.is_null())
        .select((polls::guild_id, polls::closes_at))
        .first(conn)
        .await
        .optional()?)
}

pub async fn remember_poll_message(
    conn: &mut Connection,
    poll_id: i64,
    message_id: &str,
) -> Result<(), OpError> {
    diesel::update(polls::table.find(poll_id))
        .set(polls::discord_message_id.eq(message_id))
        .execute(conn)
        .await?;
    Ok(())
}

/// What the poll's Discord message says: its options with who voted, and
/// buttons while it's open; the results once it's closed. None when its
/// channel isn't on Discord yet. `now` decides whether it's still open.
pub async fn poll_post(
    conn: &mut Connection,
    poll_id: i64,
    now: DateTime<Utc>,
) -> Result<Option<PollPost>, OpError> {
    let poll = must_poll(conn, poll_id).await?;
    let Some(channel) = store::channel(conn, poll.channel_id).await? else {
        return Ok(None);
    };
    let Some(discord_id) = channel.discord_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let guild = must_guild(conn, poll.guild_id).await?;
    let tz = clock::zone(&guild.timezone)?;
    let settings = store::settings(conn, poll.guild_id).await?;
    let lang = settings.language;
    let rows = tally(conn, poll.id).await?;
    let open = poll.open_at(now);
    let fields = rows
        .iter()
        .map(|row| DiscordField {
            name: format!("**{}** ({})", row.option.label, row.voters.len()),
            value: if row.voters.is_empty() {
                "-".to_string()
            } else {
                row.voters
                    .iter()
                    .map(|name| format!("> {name}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            },
            inline: true,
        })
        .collect();
    let status = if open {
        let when = if settings.localize_time {
            {
                // The date in full, then how far off, each in the reader's own zone.
                let at = poll.closes_at.timestamp();
                format!("<t:{at}:F> (<t:{at}:R>)")
            }
        } else {
            crate::i18n::format_when(lang, poll.closes_at, tz, settings.hour_24)
        };
        let closes = crate::tr!(lang, "poll-closes", when = when);
        // Several choices is the usual; only one choice needs saying.
        if poll.multiple {
            closes
        } else {
            format!("{} {closes}", crate::tr!(lang, "poll-pick-one"))
        }
    } else {
        let leading = leaders(&rows);
        match leading.as_slice() {
            [] => crate::tr!(lang, "poll-closed-none"),
            [one] => crate::tr!(
                lang,
                "poll-closed-won",
                option = one.option.label.as_str(),
                count = one.voters.len() as i64
            ),
            several => crate::tr!(
                lang,
                "poll-closed-tie",
                options = crate::i18n::list(
                    lang,
                    &several
                        .iter()
                        .map(|row| format!("**{}**", row.option.label))
                        .collect::<Vec<_>>()
                ),
                count = several[0].voters.len() as i64
            ),
        }
    };
    let body = if poll.description.is_empty() {
        status
    } else {
        format!("{}\n\n{status}", poll.description)
    };
    let buttons = if open {
        rows.iter()
            .map(|row| PollButton {
                custom_id: format!("marian:p:{}:{}", poll.public_id, row.option.public_id),
                label: row.option.label.clone(),
                tone: ButtonTone::Secondary,
            })
            .collect()
    } else {
        Vec::new()
    };
    let (mention_everyone, mention_roles) = if open {
        (
            poll.mention_everyone,
            mention_role_ids(conn, &poll.mention_role_ids).await?,
        )
    } else {
        (false, Vec::new())
    };
    let title = if open {
        poll.title.clone()
    } else {
        crate::tr!(lang, "poll-results-title", title = &poll.title)
    };
    Ok(Some(PollPost {
        channel_discord_id: discord_id,
        message_id: poll.discord_message_id,
        title,
        body,
        fields,
        buttons,
        mention_everyone,
        mention_roles,
    }))
}

/// A server's polls: the open ones, closing soonest first, then the latest
/// closed ones.
pub async fn guild_polls(conn: &mut Connection, guild_id: i64) -> Result<Vec<Poll>, OpError> {
    let mut open: Vec<Poll> = polls::table
        .filter(polls::guild_id.eq(guild_id))
        .filter(polls::routine_run_id.is_null())
        .filter(polls::closed.eq(false))
        .order((polls::closes_at.asc(), polls::id.asc()))
        .select(Poll::as_select())
        .load(conn)
        .await?;
    let closed: Vec<Poll> = polls::table
        .filter(polls::guild_id.eq(guild_id))
        .filter(polls::routine_run_id.is_null())
        .filter(polls::closed.eq(true))
        .order((polls::closes_at.desc(), polls::id.desc()))
        .limit(50)
        .select(Poll::as_select())
        .load(conn)
        .await?;
    open.extend(closed);
    Ok(open)
}

/// How many polls are open on a server.
pub async fn count_open_polls(conn: &mut Connection, guild_id: i64) -> Result<i64, OpError> {
    Ok(polls::table
        .filter(polls::guild_id.eq(guild_id))
        .filter(polls::routine_run_id.is_null())
        .filter(polls::closed.eq(false))
        .count()
        .get_result(conn)
        .await?)
}

/// The poll a routine's week runs: its options are the days, in order.
/// It opens and locks as the run does, which a trigger keeps it in step with.
#[allow(
    clippy::too_many_arguments,
    reason = "a run's poll takes what its routine and run say"
)]
pub(super) async fn create_run_poll(
    conn: &mut Connection,
    run_id: i64,
    guild_id: i64,
    channel_id: i64,
    title: &str,
    locks_at: DateTime<Utc>,
    days: &[u8],
    created_by: Option<i64>,
    now: DateTime<Utc>,
) -> Result<i64, OpError> {
    let id: i64 = diesel::insert_into(polls::table)
        .values((
            polls::public_id.eq(crate::ids::event_id()),
            polls::guild_id.eq(guild_id),
            polls::channel_id.eq(channel_id),
            polls::title.eq(title),
            polls::closes_at.eq(locks_at),
            polls::created_by.eq(created_by),
            polls::created_at.eq(now),
            polls::routine_run_id.eq(run_id),
        ))
        .returning(polls::id)
        .get_result(conn)
        .await?;
    put_days(conn, id, days).await?;
    Ok(id)
}

/// The poll a routine's run has.
pub(super) async fn run_poll_id(conn: &mut Connection, run_id: i64) -> Result<i64, OpError> {
    polls::table
        .filter(polls::routine_run_id.eq(run_id))
        .select(polls::id)
        .first(conn)
        .await
        .optional()?
        .ok_or(OpError::NotFound)
}

/// The days each run's poll offers, in order.
pub(super) async fn run_days(
    conn: &mut Connection,
    run_ids: &[i64],
) -> Result<HashMap<i64, Vec<u8>>, OpError> {
    let rows: Vec<(Option<i64>, Option<i16>)> = poll_options::table
        .inner_join(polls::table)
        .filter(polls::routine_run_id.eq_any(run_ids))
        .filter(poll_options::weekday.is_not_null())
        .order((poll_options::position.asc(), poll_options::id.asc()))
        .select((polls::routine_run_id, poll_options::weekday))
        .load(conn)
        .await?;
    let mut days: HashMap<i64, Vec<u8>> = HashMap::new();
    for (run, day) in rows {
        if let (Some(run), Some(day)) = (run, day) {
            days.entry(run).or_default().push(day as u8);
        }
    }
    Ok(days)
}

/// Sets the days a run's poll offers: a day taken off goes with its votes.
pub(super) async fn set_run_days(
    conn: &mut Connection,
    run_id: i64,
    days: &[u8],
) -> Result<(), OpError> {
    let poll_id = run_poll_id(conn, run_id).await?;
    let keep: Vec<i16> = days.iter().map(|day| i16::from(*day)).collect();
    diesel::delete(
        poll_options::table
            .filter(poll_options::poll_id.eq(poll_id))
            .filter(
                poll_options::weekday
                    .is_null()
                    .or(poll_options::weekday.ne_all(&keep)),
            ),
    )
    .execute(conn)
    .await?;
    put_days(conn, poll_id, days).await
}

/// Adds the days a poll lacks and puts all of them in `days`' order.
async fn put_days(conn: &mut Connection, poll_id: i64, days: &[u8]) -> Result<(), OpError> {
    for (position, day) in days.iter().enumerate() {
        let day = i16::from(*day);
        let updated = diesel::update(
            poll_options::table
                .filter(poll_options::poll_id.eq(poll_id))
                .filter(poll_options::weekday.eq(day)),
        )
        .set(poll_options::position.eq(position as i64))
        .execute(conn)
        .await?;
        if updated == 0 {
            diesel::insert_into(poll_options::table)
                .values((
                    poll_options::public_id.eq(crate::ids::event_id()),
                    poll_options::poll_id.eq(poll_id),
                    poll_options::label.eq(crate::clock::weekday_name(day as u8)),
                    poll_options::position.eq(position as i64),
                    poll_options::weekday.eq(day),
                ))
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

/// A run's poll and the option for `day`, if the poll offers it.
pub(super) async fn run_option(
    conn: &mut Connection,
    run_id: i64,
    day: u8,
) -> Result<Option<(i64, i64)>, OpError> {
    Ok(poll_options::table
        .inner_join(polls::table)
        .filter(polls::routine_run_id.eq(run_id))
        .filter(poll_options::weekday.eq(i16::from(day)))
        .select((polls::id, poll_options::id))
        .first(conn)
        .await
        .optional()?)
}

/// Who voted for each day of a run's poll, earliest vote first.
pub(super) async fn run_voters(
    conn: &mut Connection,
    run_id: i64,
) -> Result<HashMap<u8, Vec<String>>, OpError> {
    let rows: Vec<(Option<i16>, String)> = poll_votes::table
        .inner_join(poll_options::table)
        .inner_join(schema::memberships::table)
        .inner_join(polls::table.on(polls::id.eq(poll_votes::poll_id)))
        .filter(polls::routine_run_id.eq(run_id))
        .order((
            poll_votes::created_at.asc(),
            poll_votes::membership_id.asc(),
        ))
        .select((poll_options::weekday, schema::memberships::name))
        .load(conn)
        .await?;
    let mut names: HashMap<u8, Vec<String>> = HashMap::new();
    for (day, name) in rows {
        if let Some(day) = day {
            names.entry(day as u8).or_default().push(name);
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use diesel_async::SimpleAsyncConnection;

    async fn world() -> Connection {
        let mut conn = store::open_memory().await.unwrap();
        conn.batch_execute(
            "
            INSERT INTO guilds (id, name, timezone, discord_id) VALUES (1, 'Guild', 'UTC', '99');
            INSERT INTO channels (id, guild_id, name, kind, position, discord_id) VALUES (1, 1, 'play', 'text', 0, '77');
            INSERT INTO roles (id, guild_id, name, color, discord_id) VALUES (501, 1, 'Players', '#000000', '501501');
            INSERT INTO users (discord_id) VALUES ('nell'), ('june'), ('ollie');
            INSERT INTO memberships (id, user_id, guild_id, name, handle, color, reminders_enabled, server_manager)
            SELECT 1, id, 1, 'Nell', 'nell', '#112233', true, true FROM users WHERE discord_id = 'nell'
            UNION ALL
            SELECT 2, id, 1, 'June', 'june', '#112233', true, false FROM users WHERE discord_id = 'june'
            UNION ALL
            SELECT 3, id, 1, 'Ollie', 'ollie', '#112233', true, false FROM users WHERE discord_id = 'ollie';
            ",
        )
        .await
        .unwrap();
        store::insert_default_settings(&mut conn, 1).await.unwrap();
        conn
    }

    fn at(d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, d, h, 0, 0).unwrap()
    }

    fn input(labels: &[&str], closes_at: DateTime<Utc>) -> PollInput {
        PollInput {
            channel_id: 1,
            title: "Snacks".into(),
            description: "For game night.".into(),
            closes_at,
            multiple: true,
            options: labels
                .iter()
                .map(|label| OptionInput {
                    id: None,
                    label: (*label).into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn counts(rows: &[Tally]) -> Vec<(String, usize)> {
        rows.iter()
            .map(|row| (row.option.label.clone(), row.voters.len()))
            .collect()
    }

    #[tokio::test]
    async fn a_poll_takes_votes_until_it_closes_and_then_shows_the_winner() {
        let mut conn = world().await;
        let now = at(20, 12);
        let (id, _, jobs) = create_poll(
            &mut conn,
            1,
            2,
            &input(&["Chips", "Fruit", "Cake"], at(22, 18)),
            now,
        )
        .await
        .unwrap();
        assert_eq!(jobs, vec![DiscordJob::poll(id)]);
        let options = options_of(&mut conn, id).await.unwrap();
        let (chips, cake) = (options[0].id, options[2].id);

        cast_poll(&mut conn, id, chips, 2, now).await.unwrap();
        cast_poll(&mut conn, id, cake, 2, now).await.unwrap();
        cast_poll(&mut conn, id, chips, 3, now).await.unwrap();
        // A second press takes the vote back.
        cast_poll(&mut conn, id, cake, 2, now).await.unwrap();
        let rows = tally(&mut conn, id).await.unwrap();
        assert_eq!(
            counts(&rows),
            vec![("Chips".into(), 2), ("Fruit".into(), 0), ("Cake".into(), 0)]
        );
        assert_eq!(rows[0].voters, vec!["June", "Ollie"]);

        let post = poll_post(&mut conn, id, now).await.unwrap().unwrap();
        assert_eq!(post.buttons.len(), 3);
        assert!(post.body.starts_with("For game night."), "{}", post.body);

        // Nothing closes before its time.
        assert!(
            close_due(&mut conn, id, at(22, 17))
                .await
                .unwrap()
                .is_empty()
        );
        let jobs = close_due(&mut conn, id, at(22, 18)).await.unwrap();
        assert_eq!(jobs, vec![DiscordJob::poll(id)]);
        let refused = cast_poll(&mut conn, id, chips, 1, at(22, 19))
            .await
            .unwrap_err();
        assert_eq!(refused.to_string(), "That poll is closed.");
        let post = poll_post(&mut conn, id, at(22, 19)).await.unwrap().unwrap();
        assert!(post.buttons.is_empty(), "the results have no buttons");
        assert!(post.body.contains("**Chips**"), "{}", post.body);
        assert!(post.title.contains("Snacks"));
    }

    #[tokio::test]
    async fn the_task_worker_closes_a_poll_at_its_time() {
        let mut conn = world().await;
        let now = at(20, 12);
        let (id, _, _) = create_poll(
            &mut conn,
            1,
            2,
            &input(&["Chips", "Fruit"], at(22, 18)),
            now,
        )
        .await
        .unwrap();
        let early = crate::logic::run_tasks(&mut conn, at(22, 17), 10)
            .await
            .unwrap();
        assert_eq!(early.next, Some(at(22, 18)), "its close is the next task");
        assert!(!must_poll(&mut conn, id).await.unwrap().closed);
        let pass = crate::logic::run_tasks(&mut conn, at(22, 18), 10)
            .await
            .unwrap();
        assert!(
            pass.report.jobs.contains(&DiscordJob::poll(id)),
            "{:?}",
            pass.report.jobs
        );
        assert!(pass.report.guilds.contains(&1), "open pages hear about it");
        assert!(must_poll(&mut conn, id).await.unwrap().closed);

        // Reopened, it gets a task again.
        reopen_poll(&mut conn, id, 2, at(24, 18), at(22, 19))
            .await
            .unwrap();
        let pass = crate::logic::run_tasks(&mut conn, at(22, 19), 10)
            .await
            .unwrap();
        assert_eq!(pass.next, Some(at(24, 18)));
    }

    #[tokio::test]
    async fn a_single_choice_vote_replaces_the_last_one() {
        let mut conn = world().await;
        let now = at(20, 12);
        let mut single = input(&["Chips", "Fruit"], at(22, 18));
        single.multiple = false;
        let (id, _, _) = create_poll(&mut conn, 1, 1, &single, now).await.unwrap();
        let options = options_of(&mut conn, id).await.unwrap();
        cast_poll(&mut conn, id, options[0].id, 2, now)
            .await
            .unwrap();
        cast_poll(&mut conn, id, options[1].id, 2, now)
            .await
            .unwrap();
        assert_eq!(
            counts(&tally(&mut conn, id).await.unwrap()),
            vec![("Chips".into(), 0), ("Fruit".into(), 1)]
        );
    }

    #[tokio::test]
    async fn editing_a_poll_keeps_the_votes_of_options_it_keeps() {
        let mut conn = world().await;
        let now = at(20, 12);
        let (id, _, _) = create_poll(
            &mut conn,
            1,
            2,
            &input(&["Chips", "Fruit", "Cake"], at(22, 18)),
            now,
        )
        .await
        .unwrap();
        let options = options_of(&mut conn, id).await.unwrap();
        cast_poll(&mut conn, id, options[0].id, 2, now)
            .await
            .unwrap();
        cast_poll(&mut conn, id, options[1].id, 2, now)
            .await
            .unwrap();
        cast_poll(&mut conn, id, options[2].id, 3, now)
            .await
            .unwrap();

        // Cake goes, Fruit is renamed and moves first, Nuts is new.
        let mut edit = input(&[], at(23, 18));
        edit.options = vec![
            OptionInput {
                id: Some(options[1].id),
                label: "Berries".into(),
            },
            OptionInput {
                id: Some(options[0].id),
                label: "Chips".into(),
            },
            OptionInput {
                id: None,
                label: "Nuts".into(),
            },
        ];
        edit.multiple = false;
        update_poll(&mut conn, id, 2, &edit, now).await.unwrap();
        let rows = tally(&mut conn, id).await.unwrap();
        // June voted Chips first; single-choice keeps that one.
        assert_eq!(
            counts(&rows),
            vec![
                ("Berries".into(), 0),
                ("Chips".into(), 1),
                ("Nuts".into(), 0)
            ]
        );
        assert_eq!(
            must_poll(&mut conn, id).await.unwrap().closes_at,
            at(23, 18)
        );

        // Someone else can't change it; a server manager can.
        assert!(update_poll(&mut conn, id, 3, &edit, now).await.is_err());
        update_poll(&mut conn, id, 1, &edit, now).await.unwrap();
    }

    #[tokio::test]
    async fn a_closed_poll_reopens_with_its_votes() {
        let mut conn = world().await;
        let now = at(20, 12);
        let (id, _, _) = create_poll(
            &mut conn,
            1,
            2,
            &input(&["Chips", "Fruit"], at(22, 18)),
            now,
        )
        .await
        .unwrap();
        let options = options_of(&mut conn, id).await.unwrap();
        cast_poll(&mut conn, id, options[0].id, 3, now)
            .await
            .unwrap();
        assert!(
            close_poll(&mut conn, id, 3, now).await.is_err(),
            "not theirs"
        );
        close_poll(&mut conn, id, 2, now).await.unwrap();
        let closed = must_poll(&mut conn, id).await.unwrap();
        assert!(closed.closed);
        assert_eq!(closed.closes_at, now);
        assert!(
            reopen_poll(&mut conn, id, 2, now, now).await.is_err(),
            "a time ahead"
        );
        reopen_poll(&mut conn, id, 2, at(24, 18), now)
            .await
            .unwrap();
        let open = must_poll(&mut conn, id).await.unwrap();
        assert!(open.open_at(now));
        assert_eq!(counts(&tally(&mut conn, id).await.unwrap())[0].1, 1);
    }

    #[tokio::test]
    async fn a_limited_poll_takes_only_its_roles_votes() {
        let mut conn = world().await;
        let now = at(20, 12);
        let mut limited = input(&["Chips", "Fruit"], at(22, 18));
        limited.restrict_role_ids = vec![501];
        let (id, _, _) = create_poll(&mut conn, 1, 1, &limited, now).await.unwrap();
        let options = options_of(&mut conn, id).await.unwrap();
        let refused = cast_poll(&mut conn, id, options[0].id, 2, now)
            .await
            .unwrap_err();
        assert_eq!(refused.to_string(), "This poll is limited to Players.");
        conn.batch_execute(
            "INSERT INTO membership_roles (membership_id, role_id) VALUES (2, 501);",
        )
        .await
        .unwrap();
        cast_poll(&mut conn, id, options[0].id, 2, now)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_poll_needs_two_distinct_options_and_a_time_ahead() {
        let mut conn = world().await;
        let now = at(20, 12);
        for (labels, closes) in [
            (&["Chips"][..], at(22, 18)),
            (&["Chips", " chips "][..], at(22, 18)),
            (&["Chips", "Fruit"][..], at(20, 11)),
        ] {
            assert!(
                create_poll(&mut conn, 1, 2, &input(labels, closes), now)
                    .await
                    .is_err(),
                "{labels:?} closing {closes}"
            );
        }
    }

    #[tokio::test]
    async fn deleting_a_posted_poll_takes_its_message_down() {
        let mut conn = world().await;
        let now = at(20, 12);
        let (id, _, _) = create_poll(
            &mut conn,
            1,
            2,
            &input(&["Chips", "Fruit"], at(22, 18)),
            now,
        )
        .await
        .unwrap();
        remember_poll_message(&mut conn, id, "555").await.unwrap();
        let jobs = delete_poll(&mut conn, id, 2).await.unwrap();
        assert_eq!(jobs, vec![DiscordJob::unpost("77".into(), "555".into())]);
        assert!(must_poll(&mut conn, id).await.is_err());
    }
}
