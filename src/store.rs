use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use diesel::prelude::*;

use diesel_async::{RunQueryDsl, SimpleAsyncConnection};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::error::OpError;
use crate::i18n::Lang;
use crate::schema;
use crate::values::{
    AccessKind, Cadence, ChannelKind, Digest, EventRoleKind, EventStatus, Permission,
    ReminderPlace, RunStatus, SignupState,
};

pub use diesel_async::AsyncPgConnection as Connection;

/// The pool of connections requests and the workers share.
pub type Db = diesel_async::pooled_connection::deadpool::Pool<Connection>;

/// Why the pool couldn't hand out a connection.
pub type PoolError = diesel_async::pooled_connection::deadpool::PoolError;

static TEST_SCHEMAS: AtomicU64 = AtomicU64::new(0);
static TEST_CLEANUP: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
/// Test schemas already migrated and emptied, ready for the next test.
static TEST_POOL: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The shape of a freshly migrated schema, so one a test changed (a trigger
/// it added, say) isn't handed to the next test.
static TEST_SHAPE: OnceLock<String> = OnceLock::new();

const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");

#[derive(Debug, Clone, HasQuery, Identifiable, AsChangeset)]
#[diesel(table_name = crate::schema::guilds)]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Guild {
    pub id: i64,
    pub name: String,
    pub timezone: String,
    pub discord_id: Option<String>,
}

/// A server's settings row, without the roles each permission names.
#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::settings)]
#[diesel(primary_key(guild_id))]
#[diesel(belongs_to(Guild))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct SettingsRow {
    guild_id: i64,
    default_reminder_minutes: i64,
    thread_reminders: bool,
    auto_archive: bool,
    auto_archive_hours: i64,
    event_threads: bool,
    auto_join_threads: bool,
    show_attendees: bool,
    hour_24: bool,
    localize_time: bool,
    purge_channels: bool,
    temp_roles: bool,
    calendar_auto_sync: bool,
    post_lead_hours: i64,
    digest: Digest,
    waitlist: bool,
    default_preset_id: Option<i64>,
    default_channel_id: Option<i64>,
    language: Lang,
    mention_everyone: bool,
    mention_role_ids: Vec<i64>,
}

/// Who a new event mentions when it's posted, before anyone changes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mention {
    pub everyone: bool,
    pub role_ids: Vec<i64>,
}

/// A server's settings. Each `role_*` list names the roles that may do one
/// thing; an empty list leaves it to the default for that permission.
#[derive(Debug, Clone)]
pub struct Settings {
    pub guild_id: i64,
    pub default_reminder_minutes: i64,
    pub thread_reminders: bool,
    pub auto_archive: bool,
    pub auto_archive_hours: i64,
    pub event_threads: bool,
    pub auto_join_threads: bool,
    pub show_attendees: bool,
    pub hour_24: bool,
    pub localize_time: bool,
    pub purge_channels: bool,
    pub temp_roles: bool,
    pub calendar_auto_sync: bool,
    pub role_event: Vec<i64>,
    pub role_edit: Vec<i64>,
    pub role_delete: Vec<i64>,
    pub role_channel: Vec<i64>,
    pub role_signup: Vec<i64>,
    pub post_lead_hours: i64,
    pub digest: Digest,
    /// A full option takes more signups onto a waitlist that moves up as spots open.
    pub waitlist: bool,
    /// The preset a new event starts with.
    pub default_preset_id: Option<i64>,
    /// The channel a new event starts in, for someone who hasn't made one here.
    pub default_channel_id: Option<i64>,
    /// The language Marian writes in on Discord.
    pub language: Lang,
    /// Who a new event mentions, in a channel without a setting of its own.
    pub mention: Mention,
}

impl Settings {
    /// The roles that may do `kind`.
    fn permission(&self, kind: Permission) -> &[i64] {
        match kind {
            Permission::Event => &self.role_event,
            Permission::Edit => &self.role_edit,
            Permission::Delete => &self.role_delete,
            Permission::Channel => &self.role_channel,
            Permission::Signup => &self.role_signup,
        }
    }

    fn permission_mut(&mut self, kind: Permission) -> &mut Vec<i64> {
        match kind {
            Permission::Event => &mut self.role_event,
            Permission::Edit => &mut self.role_edit,
            Permission::Delete => &mut self.role_delete,
            Permission::Channel => &mut self.role_channel,
            Permission::Signup => &mut self.role_signup,
        }
    }

    fn row(&self) -> SettingsRow {
        SettingsRow {
            guild_id: self.guild_id,
            default_reminder_minutes: self.default_reminder_minutes,
            thread_reminders: self.thread_reminders,
            auto_archive: self.auto_archive,
            auto_archive_hours: self.auto_archive_hours,
            event_threads: self.event_threads,
            auto_join_threads: self.auto_join_threads,
            show_attendees: self.show_attendees,
            hour_24: self.hour_24,
            localize_time: self.localize_time,
            purge_channels: self.purge_channels,
            temp_roles: self.temp_roles,
            calendar_auto_sync: self.calendar_auto_sync,
            post_lead_hours: self.post_lead_hours,
            digest: self.digest,
            waitlist: self.waitlist,
            default_preset_id: self.default_preset_id,
            default_channel_id: self.default_channel_id,
            language: self.language,
            mention_everyone: self.mention.everyone,
            mention_role_ids: self.mention.role_ids.clone(),
        }
    }
}

impl From<SettingsRow> for Settings {
    fn from(row: SettingsRow) -> Self {
        Self {
            guild_id: row.guild_id,
            default_reminder_minutes: row.default_reminder_minutes,
            thread_reminders: row.thread_reminders,
            auto_archive: row.auto_archive,
            auto_archive_hours: row.auto_archive_hours,
            event_threads: row.event_threads,
            auto_join_threads: row.auto_join_threads,
            show_attendees: row.show_attendees,
            hour_24: row.hour_24,
            localize_time: row.localize_time,
            purge_channels: row.purge_channels,
            temp_roles: row.temp_roles,
            calendar_auto_sync: row.calendar_auto_sync,
            role_event: Vec::new(),
            role_edit: Vec::new(),
            role_delete: Vec::new(),
            role_channel: Vec::new(),
            role_signup: Vec::new(),
            post_lead_hours: row.post_lead_hours,
            digest: row.digest,
            waitlist: row.waitlist,
            default_preset_id: row.default_preset_id,
            default_channel_id: row.default_channel_id,
            language: row.language,
            mention: Mention {
                everyone: row.mention_everyone,
                role_ids: row.mention_role_ids,
            },
        }
    }
}

#[derive(Debug, Clone, HasQuery, Identifiable)]
#[diesel(table_name = crate::schema::users)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct User {
    pub id: i64,
    pub discord_id: String,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::memberships)]
#[diesel(belongs_to(User))]
#[diesel(belongs_to(Guild))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Membership {
    pub id: i64,
    pub user_id: i64,
    pub guild_id: i64,
    pub name: String,
    pub handle: String,
    pub color: String,
    pub reminders_enabled: bool,
    pub server_manager: bool,
    /// The id the API shows. The sequential `id` never leaves the server.
    pub public_id: uuid::Uuid,
    /// Their Discord picture's URL, if they have one.
    pub avatar: Option<String>,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::roles)]
#[diesel(belongs_to(Guild))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Role {
    pub id: i64,
    pub guild_id: i64,
    pub name: String,
    pub color: String,
    pub discord_id: Option<String>,
    /// The id the API shows. The sequential `id` never leaves the server.
    pub public_id: uuid::Uuid,
    /// When the Discord role was deleted; the row stays for what names it.
    pub gone_at: Option<DateTime<Utc>>,
    /// Marian made it, as an event's attendee role.
    pub made_by_marian: bool,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::channels)]
#[diesel(belongs_to(Guild))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Channel {
    pub id: i64,
    pub guild_id: i64,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i64,
    pub purged_at: Option<DateTime<Utc>>,
    pub discord_id: Option<String>,
    /// The id the API shows. The sequential `id` never leaves the server.
    pub public_id: uuid::Uuid,
    /// When the Discord channel was deleted; the row stays for its events.
    pub gone_at: Option<DateTime<Utc>>,
    /// Who a new event here mentions, with `mention_role_ids`; both none
    /// follow the server's default.
    pub mention_everyone: Option<bool>,
    pub mention_role_ids: Option<Vec<i64>>,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::events)]
#[diesel(belongs_to(Guild))]
#[diesel(belongs_to(Channel))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Event {
    pub id: i64,
    pub public_id: Uuid,
    pub guild_id: i64,
    pub channel_id: i64,
    pub series_id: Option<i64>,
    pub occurrence_index: Option<i64>,
    pub title: String,
    pub description: String,
    pub starts_at: DateTime<Utc>,
    pub duration_minutes: i64,
    pub status: EventStatus,
    pub post_at: Option<DateTime<Utc>>,
    pub posted_at: Option<DateTime<Utc>>,
    pub archived_at: Option<DateTime<Utc>>,
    pub color: String,
    pub image_url: Option<String>,
    pub cutoff_at: Option<DateTime<Utc>>,
    pub mention_everyone: bool,
    pub attendee_role_id: Option<i64>,
    pub thread_enabled: bool,
    pub multiple_signups: bool,
    pub created_by: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub calendar_synced_at: Option<DateTime<Utc>>,
    pub signups_closed: bool,
    pub post_attempts: i64,
    pub discord_message_id: Option<String>,
    pub location: String,
    /// Who picked the attendee role. A role Marian didn't make is given
    /// only while they manage the server.
    pub attendee_role_by: Option<i64>,
}

#[derive(Debug, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::event_templates)]
#[diesel(belongs_to(Guild))]
#[diesel(belongs_to(Channel))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct StoredTemplate {
    #[allow(dead_code)]
    pub(crate) id: i64,
    pub(crate) guild_id: i64,
    pub(crate) channel_id: i64,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) duration_minutes: i64,
    pub(crate) color: String,
    pub(crate) image_url: Option<String>,
    pub(crate) thread_enabled: bool,
    pub(crate) multiple_signups: bool,
    pub(crate) mention_everyone: bool,
    pub(crate) attendee_role_id: Option<i64>,
    pub(crate) cutoff_offset_minutes: Option<i64>,
    pub(crate) reminders_json: serde_json::Value,
    pub(crate) mention_role_ids: Vec<i64>,
    pub(crate) restrict_role_ids: Vec<i64>,
    #[allow(dead_code)]
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) location: String,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::series)]
#[diesel(belongs_to(Guild))]
#[diesel(belongs_to(StoredTemplate, foreign_key = template_id))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Series {
    pub id: i64,
    pub public_id: Uuid,
    pub guild_id: i64,
    pub cadence: Cadence,
    pub end_on: Option<DateTime<Utc>>,
    pub max_occurrences: Option<i64>,
    pub active: bool,
    pub template_id: i64,
    pub anchor_start: DateTime<Utc>,
    pub post_lead_hours: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::routines)]
#[diesel(belongs_to(Guild))]
#[diesel(belongs_to(StoredTemplate, foreign_key = template_id))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Routine {
    pub id: i64,
    pub public_id: Uuid,
    pub guild_id: i64,
    pub template_id: i64,
    pub prompt: String,
    pub start_minutes: i64,
    pub poll_weekday: i64,
    pub poll_minutes: i64,
    pub lock_weekday: i64,
    pub lock_minutes: i64,
    pub days_json: Vec<i16>,
    pub active: bool,
    pub created_by: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub description: String,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::routine_runs)]
#[diesel(belongs_to(Routine))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct RoutineRun {
    pub id: i64,
    pub routine_id: i64,
    pub opens_at: DateTime<Utc>,
    pub locks_at: DateTime<Utc>,
    pub status: RunStatus,
    pub winner_weekday: Option<i64>,
    pub event_id: Option<i64>,
    pub discord_message_id: Option<String>,
    pub created_at: DateTime<Utc>,
    /// The id its Discord buttons carry. The sequential `id` never leaves the server.
    pub public_id: uuid::Uuid,
    /// The reply with the results, once the poll has locked.
    pub results_message_id: Option<String>,
    /// The position of the routine step this run is on.
    pub step: i64,
    /// The request an approval step posted.
    pub approval_message_id: Option<String>,
    /// When an approval that nobody answered lapses.
    pub decide_by: Option<DateTime<Utc>>,
    /// Who answered the approval.
    pub decided_by: Option<i64>,
}

/// An event's signup option as stored: which library type it is, and what this
/// event sets for it.
#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = crate::schema::signup_options)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct SignupOptionRow {
    id: i64,
    event_id: i64,
    capacity: Option<i64>,
    role_id: Option<i64>,
    position: i64,
    public_id: uuid::Uuid,
    type_id: i64,
    max_guests: i64,
}

/// An event's signup option, with its type's name, emoji, and attending read
/// from the server's library. Renaming the type renames it here too.
#[derive(Debug, Clone)]
pub struct SignupOption {
    pub id: i64,
    pub event_id: i64,
    /// The library type.
    pub type_id: i64,
    pub type_public_id: uuid::Uuid,
    pub name: String,
    pub emoji: String,
    pub capacity: Option<i64>,
    /// Guests one signup may bring; 0 lets none.
    pub max_guests: i64,
    pub role_id: Option<i64>,
    /// Whether the type counts as attending: reminders and the attendee role.
    pub reminders_enabled: bool,
    pub position: i64,
    /// The id the API shows. The sequential `id` never leaves the server.
    pub public_id: uuid::Uuid,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::signups)]
#[diesel(belongs_to(Event))]
#[diesel(belongs_to(SignupOption, foreign_key = option_id))]
#[diesel(belongs_to(Membership))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Signup {
    pub id: i64,
    pub event_id: i64,
    pub option_id: i64,
    pub membership_id: i64,
    pub state: SignupState,
    pub created_at: DateTime<Utc>,
    /// Guests this person brings. The signup takes 1 + guests places.
    pub guests: i64,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::reminders)]
#[diesel(belongs_to(Event))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Reminder {
    pub id: i64,
    pub event_id: i64,
    pub offset_minutes: i64,
    pub message: String,
    pub sent_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::activity)]
#[diesel(belongs_to(Guild))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Activity {
    pub id: i64,
    pub guild_id: i64,
    pub event_id: Option<i64>,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::presets)]
#[diesel(belongs_to(Guild))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Preset {
    pub id: i64,
    pub public_id: Uuid,
    pub guild_id: i64,
    pub name: String,
    pub multiple_signups: bool,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::option_library)]
#[diesel(belongs_to(Guild))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct LibraryOption {
    pub id: i64,
    pub guild_id: i64,
    pub name: String,
    pub emoji: String,
    /// The id the API shows. The sequential `id` never leaves the server.
    pub public_id: Uuid,
    /// People on this type count as attending: reminders and the attendee role.
    pub attending: bool,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations, AsChangeset)]
#[diesel(table_name = crate::schema::thread_messages)]
#[diesel(belongs_to(Event))]
#[diesel(treat_none_as_null = true)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct ThreadMessage {
    pub id: i64,
    pub event_id: i64,
    pub body: String,
    pub place: ReminderPlace,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations)]
#[diesel(table_name = crate::schema::membership_roles)]
#[diesel(primary_key(membership_id, role_id))]
#[diesel(belongs_to(Membership))]
#[diesel(belongs_to(Role))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct MembershipRole {
    pub membership_id: i64,
    pub role_id: i64,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations)]
#[diesel(table_name = crate::schema::event_roles)]
#[diesel(primary_key(event_id, role_id, kind))]
#[diesel(belongs_to(Event))]
#[diesel(belongs_to(Role))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct EventRole {
    pub event_id: i64,
    pub role_id: i64,
    pub kind: EventRoleKind,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations)]
#[diesel(table_name = crate::schema::thread_members)]
#[diesel(primary_key(event_id, membership_id))]
#[diesel(belongs_to(Event))]
#[diesel(belongs_to(Membership))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct ThreadMember {
    pub event_id: i64,
    pub membership_id: i64,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations)]
#[diesel(table_name = crate::schema::role_grants)]
#[diesel(primary_key(event_id, membership_id))]
#[diesel(belongs_to(Event))]
#[diesel(belongs_to(Membership))]
#[diesel(belongs_to(Role))]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct RoleGrant {
    pub event_id: i64,
    pub membership_id: i64,
    pub role_id: i64,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations)]
#[diesel(table_name = crate::schema::web_sessions)]
#[diesel(primary_key(token))]
#[diesel(belongs_to(Membership))]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct SessionRow {
    token: String,
    discord_user_id: String,
    display_name: String,
    guild_id: i64,
    membership_id: i64,
    created_at: DateTime<Utc>,
    discord_access: Option<String>,
    discord_refresh: Option<String>,
    discord_expires_at: Option<DateTime<Utc>>,
    guilds_checked_at: DateTime<Utc>,
    mcp_client: Option<String>,
}

#[derive(Debug, Clone, HasQuery, Identifiable, Associations)]
#[diesel(table_name = crate::schema::web_session_guilds)]
#[diesel(primary_key(token, guild_id))]
#[diesel(belongs_to(SessionRow, foreign_key = token))]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct SessionGuild {
    token: String,
    guild_id: i64,
}

macro_rules! model_query {
    ($alias:ident, $model:ty) => {
        type $alias = diesel::dsl::Select<
            <$model as diesel::prelude::HasQuery<diesel::pg::Pg>>::BaseQuery,
            diesel::dsl::AsSelect<$model, diesel::pg::Pg>,
        >;
    };
}

model_query!(GuildQuery, Guild);
model_query!(RoleQuery, Role);
model_query!(ChannelQuery, Channel);
model_query!(MembershipQuery, Membership);
model_query!(EventQuery, Event);
model_query!(SeriesQuery, Series);
model_query!(RoutineRunQuery, RoutineRun);
model_query!(SignupQuery, Signup);
model_query!(ReminderQuery, Reminder);
model_query!(ActivityQuery, Activity);
model_query!(PresetQuery, Preset);

impl Guild {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let guilds: GuildQuery = Guild::query();
        guilds.filter(schema::guilds::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_discord(discord_id: &str) -> _ {
        let guilds: GuildQuery = Guild::query();
        guilds.filter(schema::guilds::discord_id.eq(discord_id))
    }
}

impl Role {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_guild(guild_id: i64) -> _ {
        let roles: RoleQuery = Role::query();
        roles.filter(schema::roles::guild_id.eq(guild_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let roles: RoleQuery = Role::query();
        roles.filter(schema::roles::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn named(guild_id: i64, name: &str) -> _ {
        let roles: RoleQuery = Role::query();
        roles
            .filter(schema::roles::guild_id.eq(guild_id))
            .filter(schema::roles::gone_at.is_null())
            .filter(schema::lower(schema::roles::name).eq(schema::lower(name)))
    }
}

impl Channel {
    /// Who a new event here mentions, if the channel says; none follows the
    /// server. Nobody at all is a setting of its own.
    pub fn own_mention(&self) -> Option<Mention> {
        Some(Mention {
            everyone: self.mention_everyone?,
            role_ids: self.mention_role_ids.clone()?,
        })
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_guild(guild_id: i64) -> _ {
        let channels: ChannelQuery = Channel::query();
        channels.filter(schema::channels::guild_id.eq(guild_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let channels: ChannelQuery = Channel::query();
        channels.filter(schema::channels::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn named(guild_id: i64, name: &str) -> _ {
        let channels: ChannelQuery = Channel::query();
        channels
            .filter(schema::channels::guild_id.eq(guild_id))
            .filter(schema::channels::gone_at.is_null())
            .filter(schema::lower(schema::channels::name).eq(schema::lower(name)))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_discord(guild_id: i64, discord_id: &str) -> _ {
        let channels: ChannelQuery = Channel::query();
        channels
            .filter(schema::channels::guild_id.eq(guild_id))
            .filter(schema::channels::discord_id.eq(discord_id))
    }
}

impl Membership {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_guild(guild_id: i64) -> _ {
        let memberships: MembershipQuery = Membership::query();
        memberships.filter(schema::memberships::guild_id.eq(guild_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let memberships: MembershipQuery = Membership::query();
        memberships.filter(schema::memberships::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_handle(guild_id: i64, handle: &str) -> _ {
        let memberships: MembershipQuery = Membership::query();
        memberships
            .filter(schema::memberships::guild_id.eq(guild_id))
            .filter(schema::lower(schema::memberships::handle).eq(schema::lower(handle)))
    }
}

impl Event {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let events: EventQuery = Event::query();
        events.filter(schema::events::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_public(public_id: Uuid) -> _ {
        let events: EventQuery = Event::query();
        events.filter(schema::events::public_id.eq(public_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_guild(guild_id: i64) -> _ {
        let events: EventQuery = Event::query();
        events.filter(schema::events::guild_id.eq(guild_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_series(series_id: i64) -> _ {
        let events: EventQuery = Event::query();
        events.filter(schema::events::series_id.eq(series_id))
    }
}

impl Series {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let series: SeriesQuery = Series::query();
        series.filter(schema::series::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_public(public_id: Uuid) -> _ {
        let series: SeriesQuery = Series::query();
        series.filter(schema::series::public_id.eq(public_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_guild(guild_id: i64) -> _ {
        let series: SeriesQuery = Series::query();
        series.filter(schema::series::guild_id.eq(guild_id))
    }
}

impl RoutineRun {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let runs: RoutineRunQuery = RoutineRun::query();
        runs.filter(schema::routine_runs::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn for_routine(routine_id: i64) -> _ {
        let runs: RoutineRunQuery = RoutineRun::query();
        runs.filter(schema::routine_runs::routine_id.eq(routine_id))
    }
}

impl Signup {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn for_event(event_id: i64) -> _ {
        let signups: SignupQuery = Signup::query();
        signups
            .filter(schema::signups::event_id.eq(event_id))
            .order((schema::signups::created_at.asc(), schema::signups::id.asc()))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn for_events(event_ids: &[i64]) -> _ {
        let signups: SignupQuery = Signup::query();
        signups
            .filter(schema::signups::event_id.eq_any(event_ids))
            .order((schema::signups::created_at.asc(), schema::signups::id.asc()))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn for_option_member(option_id: i64, membership_id: i64) -> _ {
        let signups: SignupQuery = Signup::query();
        signups
            .filter(schema::signups::option_id.eq(option_id))
            .filter(schema::signups::membership_id.eq(membership_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn for_event_member(event_id: i64, membership_id: i64) -> _ {
        let signups: SignupQuery = Signup::query();
        signups
            .filter(schema::signups::event_id.eq(event_id))
            .filter(schema::signups::membership_id.eq(membership_id))
    }
}

impl Reminder {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn for_event(event_id: i64) -> _ {
        let reminders: ReminderQuery = Reminder::query();
        reminders
            .filter(schema::reminders::event_id.eq(event_id))
            .order((
                schema::reminders::offset_minutes.desc(),
                schema::reminders::id.asc(),
            ))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn for_events(event_ids: &[i64]) -> _ {
        let reminders: ReminderQuery = Reminder::query();
        reminders
            .filter(schema::reminders::event_id.eq_any(event_ids))
            .order((
                schema::reminders::offset_minutes.desc(),
                schema::reminders::id.asc(),
            ))
    }
}

impl Activity {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_guild(guild_id: i64) -> _ {
        let activity: ActivityQuery = Activity::query();
        activity.filter(schema::activity::guild_id.eq(guild_id))
    }
}

impl Preset {
    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn in_guild(guild_id: i64) -> _ {
        let presets: PresetQuery = Preset::query();
        presets.filter(schema::presets::guild_id.eq(guild_id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_id(id: i64) -> _ {
        let presets: PresetQuery = Preset::query();
        presets.filter(schema::presets::id.eq(id))
    }

    #[diesel::dsl::auto_type(no_type_alias)]
    pub fn by_public(public_id: Uuid) -> _ {
        let presets: PresetQuery = Preset::query();
        presets.filter(schema::presets::public_id.eq(public_id))
    }
}

pub async fn open(database_url: &str) -> Result<Connection, OpError> {
    let url = parse_database_url(database_url)?;
    let conn = connect(&url).await?;
    migrate(conn).await
}

pub async fn pool(database_url: &str) -> Result<Db, OpError> {
    let url = parse_database_url(database_url)?;
    build_pool(&url, None, pool_size()).await
}

pub async fn pool_for(conn: &mut Connection) -> Result<Db, OpError> {
    let schema: String = diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>(
        "current_schema()",
    ))
    .get_result(conn)
    .await?;
    build_pool(&database_url()?, Some(schema), 4).await
}

fn pool_size() -> usize {
    std::env::var("MARIAN_DB_POOL")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|size| *size > 0)
        .unwrap_or(10)
}

async fn build_pool(url: &str, schema: Option<String>, max_size: usize) -> Result<Db, OpError> {
    use diesel_async::pooled_connection::{AsyncDieselConnectionManager, ManagerConfig};

    let target = target(url)?;
    let mut conn = connect_to(&target).await?;
    if let Some(schema) = &schema {
        set_search_path(&mut conn, schema).await?;
    }
    drop(migrate(conn).await?);
    let mut config = ManagerConfig::<Connection>::default();
    config.custom_setup = Box::new(move |_| {
        let (target, schema) = (target.clone(), schema.clone());
        Box::pin(async move {
            let mut conn = connect_to(&target)
                .await
                .map_err(|err| diesel::ConnectionError::BadConnection(err.to_string()))?;
            if let Some(schema) = &schema {
                set_search_path(&mut conn, schema)
                    .await
                    .map_err(diesel::ConnectionError::CouldntSetupConfiguration)?;
            }
            Ok(conn)
        })
    });
    // Callers wait at most this long for a free connection, then fail and
    // try again later. Before a connection is handed out it answers a
    // `SELECT 1`, and one left mid-transaction is closed instead.
    let wait = Some(std::time::Duration::from_secs(5));
    Db::builder(AsyncDieselConnectionManager::new_with_config(url, config))
        .max_size(max_size)
        .wait_timeout(wait)
        .create_timeout(wait)
        .recycle_timeout(wait)
        .runtime(deadpool::Runtime::Tokio1)
        .build()
        .map_err(|err| OpError::internal(format!("Could not open the database: {err}")))
}

async fn set_search_path(conn: &mut Connection, schema: &str) -> Result<(), diesel::result::Error> {
    if !schema
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(diesel::result::Error::QueryBuilderError(
            "The database schema name is not usable.".into(),
        ));
    }
    conn.batch_execute(&format!(
        "SET search_path TO {schema}; SET application_name TO '{schema}'"
    ))
    .await
}

struct SchemaGuard {
    schema: String,
    admin_url: String,
}

impl Drop for SchemaGuard {
    fn drop(&mut self) {
        // Dropped as the test's thread ends, after its runtime is gone: the
        // schema is put away on a thread and runtime of its own.
        let (admin_url, schema) = (self.admin_url.clone(), self.schema.clone());
        let _ = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async {
                if !recycle_schema(&admin_url, &schema).await {
                    drop_schema(&admin_url, &schema).await;
                }
            });
        })
        .join();
    }
}

/// Migrating a fresh schema takes most of a database test's time, so a test's
/// schema is emptied and kept for the next one, unless the test changed its
/// shape or something still holds a connection to it.
async fn recycle_schema(admin_url: &str, schema: &str) -> bool {
    let Some(shape) = TEST_SHAPE.get() else {
        return false;
    };
    let Ok(mut admin) = connect(admin_url).await else {
        return false;
    };
    // The test's connections closed with its runtime; Postgres may take a
    // moment to see them go.
    let mut still_used = 1;
    for _ in 0..200 {
        still_used = match diesel::select(diesel::dsl::sql::<diesel::sql_types::BigInt>(&format!(
            "(SELECT count(*) FROM pg_stat_activity \
                  WHERE application_name = '{schema}' AND pid <> pg_backend_pid())"
        )))
        .get_result::<i64>(&mut admin)
        .await
        {
            Ok(count) => count,
            Err(_) => return false,
        };
        if still_used == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    if still_used > 0 || schema_shape(&mut admin, schema).await.as_deref() != Some(shape) {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let emptied = admin
        .batch_execute(&format!(
            "DO $$ DECLARE tables text; BEGIN
           SELECT string_agg(format('%I.%I', schemaname, tablename), ', ') INTO tables
             FROM pg_tables
            WHERE schemaname = '{schema}' AND tablename <> '__diesel_schema_migrations';
           IF tables IS NOT NULL THEN
             EXECUTE 'TRUNCATE ' || tables || ' RESTART IDENTITY CASCADE';
           END IF;
         END $$;
         COMMENT ON SCHEMA {schema} IS 'pooled {now}'"
        ))
        .await;
    if emptied.is_err() {
        return false;
    }
    TEST_POOL
        .lock()
        .map(|mut pool| pool.push(schema.to_string()))
        .is_ok()
}

/// A fingerprint of everything in `schema` but its rows: tables and columns
/// with their types and defaults, constraints, indexes, triggers (and whether
/// they're on), functions, and sequences.
async fn schema_shape(conn: &mut Connection, schema: &str) -> Option<String> {
    diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>(&format!(
        "md5(replace(concat_ws('|',
           (SELECT string_agg(c.relname || '.' || a.attname || ':' || format_type(a.atttypid, a.atttypmod)
                              || ':' || a.attnotnull || ':' || coalesce(pg_get_expr(d.adbin, d.adrelid), ''),
                              ',' ORDER BY c.relname, a.attnum)
              FROM pg_attribute a
              JOIN pg_class c ON c.oid = a.attrelid
              JOIN pg_namespace n ON n.oid = c.relnamespace
              LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE n.nspname = '{schema}' AND a.attnum > 0 AND NOT a.attisdropped),
           (SELECT string_agg(k.conname || ':' || pg_get_constraintdef(k.oid), ',' ORDER BY k.conname)
              FROM pg_constraint k JOIN pg_namespace n ON n.oid = k.connamespace
             WHERE n.nspname = '{schema}'),
           (SELECT string_agg(i.indexname || ':' || i.indexdef, ',' ORDER BY i.indexname)
              FROM pg_indexes i WHERE i.schemaname = '{schema}'),
           (SELECT string_agg(t.tgname || ':' || t.tgenabled::text, ',' ORDER BY t.tgname)
              FROM pg_trigger t
              JOIN pg_class c ON c.oid = t.tgrelid
              JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = '{schema}' AND NOT t.tgisinternal),
           (SELECT string_agg(p.proname || ':' || md5(p.prosrc), ',' ORDER BY p.proname)
              FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = '{schema}'),
           (SELECT string_agg(s.sequencename, ',' ORDER BY s.sequencename)
              FROM pg_sequences s WHERE s.schemaname = '{schema}')), '{schema}.', ''))"
    )))
    .get_result(conn)
    .await
    .ok()
}

thread_local! {
    static TEST_GUARDS: RefCell<Vec<SchemaGuard>> = const { RefCell::new(Vec::new()) };
}

pub async fn open_memory() -> Result<Connection, OpError> {
    let admin_url = database_url()?;
    if let Some(conn) = reuse_schema(&admin_url).await {
        return Ok(conn);
    }
    let schema = format!(
        "marian_t{}_{}",
        std::process::id(),
        TEST_SCHEMAS.fetch_add(1, Ordering::Relaxed)
    );
    let mut admin = connect(&admin_url).await?;
    let pid = std::process::id();
    // Schemas an earlier run left behind: this process id's, which a run
    // that ended before cleaning up left, and kept ones idle a while. Each is
    // dropped on its own, since one transaction dropping them all can run out
    // of lock slots and fail every test opening a schema meanwhile.
    TEST_CLEANUP
        .get_or_init(|| async {
            let names = async |admin: &mut Connection, which: &str| -> Vec<String> {
                diesel::select(diesel::dsl::sql::<
                    diesel::sql_types::Array<diesel::sql_types::Text>,
                >(&format!(
                    "ARRAY(SELECT nspname::text FROM pg_namespace WHERE {which})"
                )))
                .get_result(admin)
                .await
                .unwrap_or_default()
            };
            // This process id's could clash with the schemas about to be made.
            for name in names(&mut admin, &format!("nspname LIKE 'marian_t{pid}_%'")).await {
                let _ = admin
                    .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{name}\" CASCADE"))
                    .await;
            }
            // Idle ones can't, so they go on a thread of their own while the
            // tests run.
            let idle = names(
                &mut admin,
                "nspname LIKE 'marian_t%'
                 AND obj_description(oid, 'pg_namespace') ~ '^pooled [0-9]+$'
                 AND split_part(obj_description(oid, 'pg_namespace'), ' ', 2)::bigint
                     < extract(epoch FROM now()) - 900",
            )
            .await;
            if !idle.is_empty() {
                let admin_url = admin_url.clone();
                std::thread::spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    runtime.block_on(async {
                        let Ok(mut admin) = connect(&admin_url).await else {
                            return;
                        };
                        for name in idle {
                            let _ = admin
                                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{name}\" CASCADE"))
                                .await;
                        }
                    });
                });
            }
        })
        .await;
    admin
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .map_err(|err| OpError::internal(format!("Could not open the database: {err}")))?;
    drop(admin);
    let mut conn = match connect(&admin_url).await {
        Ok(conn) => conn,
        Err(err) => {
            drop_schema(&admin_url, &schema).await;
            return Err(err);
        }
    };
    if let Err(err) = set_search_path(&mut conn, &schema).await {
        drop(conn);
        drop_schema(&admin_url, &schema).await;
        return Err(OpError::internal(format!(
            "Could not open the database: {err}"
        )));
    }
    let conn = match migrate(conn).await {
        Ok(conn) => conn,
        Err(err) => {
            drop_schema(&admin_url, &schema).await;
            return Err(err);
        }
    };
    // Measured from outside the schema, the way recycling measures it, so
    // names read the same.
    if TEST_SHAPE.get().is_none()
        && let Ok(mut admin) = connect(&admin_url).await
        && let Some(shape) = schema_shape(&mut admin, &schema).await
    {
        let _ = TEST_SHAPE.set(shape);
    }
    let guard = SchemaGuard { schema, admin_url };
    TEST_GUARDS.with(|guards| guards.borrow_mut().push(guard));
    Ok(conn)
}

/// A schema an earlier test left migrated and empty, if there is one.
async fn reuse_schema(admin_url: &str) -> Option<Connection> {
    let schema = TEST_POOL.lock().ok()?.pop()?;
    let mut conn = connect(admin_url).await.ok()?;
    if set_search_path(&mut conn, &schema).await.is_err() {
        drop(conn);
        drop_schema(admin_url, &schema).await;
        return None;
    }
    let guard = SchemaGuard {
        schema,
        admin_url: admin_url.to_string(),
    };
    TEST_GUARDS.with(|guards| guards.borrow_mut().push(guard));
    Some(conn)
}

/// Opens a connection of its own, outside any pool, as `DATABASE_URL` asks:
/// with TLS per its `sslmode`, and with its queries traced.
pub async fn connect(url: &str) -> Result<Connection, OpError> {
    connect_to(&target(url)?).await
}

fn target(url: &str) -> Result<crate::pg_tls::Target, OpError> {
    crate::pg_tls::Target::parse(url).map_err(OpError::message)
}

async fn connect_to(target: &crate::pg_tls::Target) -> Result<Connection, OpError> {
    let mut conn = target
        .connect()
        .await
        .map_err(|err| OpError::internal(format!("Could not open the database: {err}")))?;
    crate::observe::install_query_trace(&mut conn, "postgresql");
    Ok(conn)
}

async fn drop_schema(admin_url: &str, schema: &str) {
    if admin_url.is_empty() || schema.is_empty() {
        return;
    }
    let Ok(mut admin) = connect(admin_url).await else {
        return;
    };
    let _ = admin
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await;
}

fn parse_database_url(database_url: &str) -> Result<String, OpError> {
    let database_url = database_url.trim();
    if database_url.is_empty() {
        return Err(OpError::message(
            "Set DATABASE_URL to a Postgres connection string, such as postgres://marian:marian@127.0.0.1:5432/marian.",
        ));
    }
    let database_url = normalize_scheme(database_url);
    let Some((scheme, _)) = database_url.split_once("://") else {
        return Err(OpError::message(
            "Set DATABASE_URL to a Postgres connection string, such as postgres://marian:marian@127.0.0.1:5432/marian.",
        ));
    };
    if scheme != "postgres" && scheme != "postgresql" {
        return Err(OpError::message(format!(
            "Set DATABASE_URL to a Postgres connection string, such as postgres://marian:marian@127.0.0.1:5432/marian. The scheme is {scheme}."
        )));
    }
    Ok(database_url)
}

fn normalize_scheme(database_url: &str) -> String {
    let Some((scheme, rest)) = database_url.split_once(':') else {
        return database_url.to_string();
    };
    if scheme.is_empty() || !scheme.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return database_url.to_string();
    }
    format!("{}:{rest}", scheme.to_ascii_lowercase())
}

pub fn load_dotenv() {
    let Ok(text) = std::fs::read_to_string(".env") else {
        return;
    };
    for line in text.lines() {
        let Some((key, value)) = parse_dotenv_line(line) else {
            continue;
        };
        if env_value(&key).is_some() {
            continue;
        }
        // SAFETY: startup runs this before any other thread reads the environment.
        unsafe { std::env::set_var(key, value) };
    }
}

pub fn database_url() -> Result<String, OpError> {
    let raw = env_value("DATABASE_URL")
        .or_else(|| dotenv_value("DATABASE_URL"))
        .ok_or_else(|| {
            OpError::message(
                "Set DATABASE_URL to a Postgres connection string, such as postgres://marian:marian@127.0.0.1:5432/marian.",
            )
        })?;
    parse_database_url(&raw)
}

fn env_value(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn dotenv_value(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(".env").ok()?;
    text.lines().find_map(|line| {
        let (name, value) = parse_dotenv_line(line)?;
        (name == key).then_some(value)
    })
}

fn parse_dotenv_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let line = line.strip_prefix("export ").unwrap_or(line);
    let (name, value) = line.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim().trim_matches(|ch| ch == '"' || ch == '\'');
    if value.is_empty() {
        return None;
    }
    Some((name.to_string(), value.to_string()))
}

/// The advisory lock replicas starting together take turns on, so only one
/// runs migrations at a time and the rest find them done: "mari" and the
/// schema they run in, so test schemas don't wait on each other.
const MIGRATION_LOCK: &str = "1835102825, hashtext(current_schema())";

/// Runs diesel's migration harness, which only speaks to blocking connections,
/// on a blocking thread over `conn`, and gives the connection back after.
async fn with_harness<T: Send + 'static>(
    conn: Connection,
    work: impl FnOnce(&mut Harness) -> T + Send + 'static,
) -> Result<(Connection, T), OpError> {
    tokio::task::spawn_blocking(move || {
        let mut harness = Harness::from(conn);
        let done = work(&mut harness);
        (harness.into_inner(), done)
    })
    .await
    .map_err(|err| OpError::internal(format!("Could not update the database: {err}")))
}

type Harness = diesel_async::async_connection_wrapper::AsyncConnectionWrapper<Connection>;

/// Brings the schema `conn` is in up to date, and gives the connection back.
pub async fn migrate(conn: Connection) -> Result<Connection, OpError> {
    let failed = |err: &dyn std::fmt::Display| {
        OpError::internal(format!("Could not update the database: {err}"))
    };
    let (conn, done) = with_harness(conn, |conn| {
        use diesel::connection::SimpleConnection;
        SimpleConnection::batch_execute(
            conn,
            &format!("SELECT pg_advisory_lock({MIGRATION_LOCK})"),
        )
        .map_err(|err| err.to_string())?;
        let ran = conn
            .run_pending_migrations(MIGRATIONS)
            .map(drop)
            .map_err(|err| err.to_string());
        // Closing the connection would let it go too, but pool connections stay open.
        let unlocked = SimpleConnection::batch_execute(
            conn,
            &format!("SELECT pg_advisory_unlock({MIGRATION_LOCK})"),
        )
        .map_err(|err| err.to_string());
        ran.and(unlocked)
    })
    .await?;
    done.map_err(|err| failed(&err))?;
    Ok(conn)
}

/// Takes a server's tick lock for the rest of the transaction. Tasks for one
/// server then take turns, so a replica that still thinks it leads for a
/// moment after another took over can't post an event twice: the second
/// sees what the first did. The key, "tick" and the server's id, is the one
/// the five-second tick took, so during an upgrade the old version's tick
/// and the new version's tasks take turns too.
pub async fn lock_tick(conn: &mut Connection, guild_id: i64) -> Result<(), OpError> {
    conn.batch_execute(&format!(
        "SELECT pg_advisory_xact_lock(1953065835, {})",
        guild_id.rem_euclid(1 << 31)
    ))
    .await?;
    Ok(())
}

/// Runs `body` in a transaction: committed if it returns `Ok`, rolled back
/// if it returns `Err` or is dropped part way (the connection is then closed
/// rather than handed out again). Inside another transaction it is a
/// savepoint.
pub async fn with_tx<'c, T, F>(conn: &'c mut Connection, body: F) -> Result<T, OpError>
where
    F: for<'r> Work<'r, Result<T, OpError>> + Send + 'c,
    T: Send + 'c,
{
    use diesel_async::AsyncConnection;
    conn.transaction(body).await
}

/// Database work handed to a helper, such as `with_tx`: an async closure,
/// `async |conn| { ... }`, whose future is `Send` so it can run in any task.
/// (diesel-async has the same bound for its transactions, but doesn't export
/// it.)
pub trait Work<'r, T>:
    AsyncFnOnce(&'r mut Connection) -> T + FnOnce(&'r mut Connection) -> <Self as Work<'r, T>>::Fut
{
    type Fut: std::future::Future<Output = T> + Send;
}

impl<'r, T, F, Fut> Work<'r, T> for F
where
    F: AsyncFnOnce(&'r mut Connection) -> T + FnOnce(&'r mut Connection) -> Fut,
    Fut: std::future::Future<Output = T> + Send,
{
    type Fut = Fut;
}

pub async fn meta(conn: &mut Connection, key: &str) -> Result<Option<String>, OpError> {
    Ok(schema::meta::table
        .filter(schema::meta::key.eq(key))
        .select(schema::meta::value)
        .first(conn)
        .await
        .optional()?)
}

#[derive(Insertable)]
#[diesel(table_name = schema::meta)]
struct NewMeta<'a> {
    key: &'a str,
    value: &'a str,
}

pub async fn set_meta(conn: &mut Connection, key: &str, value: &str) -> Result<(), OpError> {
    diesel::insert_into(schema::meta::table)
        .values(&NewMeta { key, value })
        .on_conflict(schema::meta::key)
        .do_update()
        .set(schema::meta::value.eq(value))
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn list_guilds(conn: &mut Connection) -> Result<Vec<Guild>, OpError> {
    Ok(Guild::query()
        .order(schema::guilds::id.asc())
        .load(conn)
        .await?)
}

pub async fn guild(conn: &mut Connection, id: i64) -> Result<Option<Guild>, OpError> {
    Ok(Guild::by_id(id).first(conn).await.optional()?)
}

pub async fn guild_by_discord(
    conn: &mut Connection,
    discord_id: &str,
) -> Result<Option<Guild>, OpError> {
    Ok(Guild::by_discord(discord_id).first(conn).await.optional()?)
}

pub fn default_settings(guild_id: i64) -> Settings {
    Settings {
        guild_id,
        default_reminder_minutes: 15,
        thread_reminders: true,
        auto_archive: true,
        auto_archive_hours: 12,
        event_threads: true,
        auto_join_threads: false,
        show_attendees: true,
        hour_24: false,
        localize_time: true,
        purge_channels: true,
        temp_roles: false,
        calendar_auto_sync: true,
        role_event: Vec::new(),
        role_edit: Vec::new(),
        role_delete: Vec::new(),
        role_channel: Vec::new(),
        role_signup: Vec::new(),
        post_lead_hours: 48,
        digest: Digest::Off,
        waitlist: false,
        default_preset_id: None,
        default_channel_id: None,
        language: Lang::En,
        mention: Mention::default(),
    }
}

#[derive(Insertable)]
#[diesel(table_name = schema::settings)]
struct NewSettings {
    guild_id: i64,
}

/// A new server's settings, and the attendance it starts with: Accepted,
/// Declined, and Tentative in the library, and a Standard preset listing them
/// as the default.
pub async fn has_settings(conn: &mut Connection, guild_id: i64) -> Result<bool, OpError> {
    Ok(diesel::select(diesel::dsl::exists(
        schema::settings::table.filter(schema::settings::guild_id.eq(guild_id)),
    ))
    .get_result(conn)
    .await?)
}

pub async fn insert_default_settings(conn: &mut Connection, guild_id: i64) -> Result<(), OpError> {
    diesel::insert_into(schema::settings::table)
        .values(&NewSettings { guild_id })
        .execute(conn)
        .await?;
    seed_attendance(conn, guild_id).await
}

/// The types every server starts with: name, emoji, and whether they count as attending.
pub const STARTING_TYPES: [(&str, &str, bool); 3] = [
    ("Accepted", "✅", true),
    ("Declined", "❌", false),
    ("Tentative", "❔", false),
];

/// Puts the starting types in the library and, when the server has no default
/// preset, makes a Standard one with them. What is already there stays.
pub async fn seed_attendance(conn: &mut Connection, guild_id: i64) -> Result<(), OpError> {
    let mut types = Vec::new();
    for (name, emoji, attending) in STARTING_TYPES {
        types.push(insert_type(conn, guild_id, name, emoji, attending).await?);
    }
    if settings(conn, guild_id).await?.default_preset_id.is_some() {
        return Ok(());
    }
    let preset_id: i64 = diesel::insert_into(schema::presets::table)
        .values((
            schema::presets::public_id.eq(crate::ids::preset_id()),
            schema::presets::guild_id.eq(guild_id),
            schema::presets::name.eq("Standard"),
            schema::presets::multiple_signups.eq(false),
        ))
        .returning(schema::presets::id)
        .get_result(conn)
        .await?;
    let rows: Vec<_> = types
        .iter()
        .enumerate()
        .map(|(position, type_id)| {
            (
                schema::preset_options::preset_id.eq(preset_id),
                schema::preset_options::type_id.eq(*type_id),
                schema::preset_options::position.eq(position as i64),
            )
        })
        .collect();
    diesel::insert_into(schema::preset_options::table)
        .values(&rows)
        .execute(conn)
        .await?;
    set_default_preset(conn, guild_id, Some(preset_id)).await
}

/// The library type with this name (any case), made if missing.
pub async fn insert_type(
    conn: &mut Connection,
    guild_id: i64,
    name: &str,
    emoji: &str,
    attending: bool,
) -> Result<i64, OpError> {
    if let Some(found) = library_type_named(conn, guild_id, name).await? {
        return Ok(found.id);
    }
    Ok(diesel::insert_into(schema::option_library::table)
        .values((
            schema::option_library::guild_id.eq(guild_id),
            schema::option_library::name.eq(name),
            schema::option_library::emoji.eq(emoji),
            schema::option_library::attending.eq(attending),
        ))
        .returning(schema::option_library::id)
        .get_result(conn)
        .await?)
}

pub async fn set_default_preset(
    conn: &mut Connection,
    guild_id: i64,
    preset_id: Option<i64>,
) -> Result<(), OpError> {
    diesel::update(schema::settings::table.filter(schema::settings::guild_id.eq(guild_id)))
        .set(schema::settings::default_preset_id.eq(preset_id))
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn library_type(
    conn: &mut Connection,
    id: i64,
) -> Result<Option<LibraryOption>, OpError> {
    Ok(LibraryOption::query()
        .filter(schema::option_library::id.eq(id))
        .first(conn)
        .await
        .optional()?)
}

pub async fn library_type_named(
    conn: &mut Connection,
    guild_id: i64,
    name: &str,
) -> Result<Option<LibraryOption>, OpError> {
    Ok(LibraryOption::query()
        .filter(schema::option_library::guild_id.eq(guild_id))
        .filter(schema::lower(schema::option_library::name).eq(name.trim().to_lowercase()))
        .first(conn)
        .await
        .optional()?)
}

pub async fn library_type_by_public(
    conn: &mut Connection,
    guild_id: i64,
    public_id: &str,
) -> Result<Option<LibraryOption>, OpError> {
    let Ok(public_id) = Uuid::parse_str(public_id.trim()) else {
        return Ok(None);
    };
    Ok(LibraryOption::query()
        .filter(schema::option_library::guild_id.eq(guild_id))
        .filter(schema::option_library::public_id.eq(public_id))
        .first(conn)
        .await
        .optional()?)
}

/// Where a library type is used: events still open, presets, and series or routine templates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypeUsage {
    pub events: i64,
    pub presets: i64,
    pub templates: i64,
}

impl TypeUsage {
    pub fn total(&self) -> i64 {
        self.events + self.presets + self.templates
    }

    /// "3 events and 1 preset", for a refusal.
    pub fn describe(&self) -> String {
        self.describe_in(crate::i18n::Lang::En)
    }

    pub fn describe_in(&self, lang: crate::i18n::Lang) -> String {
        let mut parts = Vec::new();
        if self.events > 0 {
            parts.push(crate::tr!(lang, "usage-events", count = self.events));
        }
        if self.presets > 0 {
            parts.push(crate::tr!(lang, "usage-presets", count = self.presets));
        }
        if self.templates > 0 {
            parts.push(crate::tr!(lang, "usage-templates", count = self.templates));
        }
        if parts.is_empty() {
            return crate::tr!(lang, "usage-nothing");
        }
        crate::i18n::list(lang, &parts)
    }
}

/// Every library type of a server that is in use, and where.
pub async fn type_usage(
    conn: &mut Connection,
    guild_id: i64,
) -> Result<std::collections::HashMap<i64, TypeUsage>, OpError> {
    let mut usage: std::collections::HashMap<i64, TypeUsage> = std::collections::HashMap::new();
    let events: Vec<(i64, i64)> = schema::signup_options::table
        .inner_join(schema::events::table)
        .filter(schema::events::guild_id.eq(guild_id))
        .group_by(schema::signup_options::type_id)
        .select((schema::signup_options::type_id, diesel::dsl::count_star()))
        .load(conn)
        .await?;
    for (type_id, count) in events {
        usage.entry(type_id).or_default().events = count;
    }
    let presets: Vec<(i64, i64)> = schema::preset_options::table
        .inner_join(schema::presets::table)
        .filter(schema::presets::guild_id.eq(guild_id))
        .group_by(schema::preset_options::type_id)
        .select((schema::preset_options::type_id, diesel::dsl::count_star()))
        .load(conn)
        .await?;
    for (type_id, count) in presets {
        usage.entry(type_id).or_default().presets = count;
    }
    let templates: Vec<(i64, i64)> = schema::template_options::table
        .inner_join(schema::event_templates::table)
        .filter(schema::event_templates::guild_id.eq(guild_id))
        .group_by(schema::template_options::type_id)
        .select((schema::template_options::type_id, diesel::dsl::count_star()))
        .load(conn)
        .await?;
    for (type_id, count) in templates {
        usage.entry(type_id).or_default().templates = count;
    }
    Ok(usage)
}

pub async fn settings(conn: &mut Connection, guild_id: i64) -> Result<Settings, OpError> {
    let row: SettingsRow = SettingsRow::query()
        .filter(schema::settings::guild_id.eq(guild_id))
        .first(conn)
        .await
        .optional()?
        .ok_or_else(|| OpError::message("This server has no settings yet."))?;
    let mut settings = Settings::from(row);
    let granted: Vec<(Permission, i64)> = schema::permission_roles::table
        .filter(schema::permission_roles::guild_id.eq(guild_id))
        .order(schema::permission_roles::role_id.asc())
        .select((
            schema::permission_roles::kind,
            schema::permission_roles::role_id,
        ))
        .load(conn)
        .await?;
    for (kind, role_id) in granted {
        settings.permission_mut(kind).push(role_id);
    }
    Ok(settings)
}

#[derive(Insertable)]
#[diesel(table_name = schema::permission_roles)]
struct NewPermissionRole {
    guild_id: i64,
    kind: Permission,
    role_id: i64,
}

/// Saves the settings row and replaces the roles each permission names.
pub async fn update_settings(conn: &mut Connection, settings: &Settings) -> Result<(), OpError> {
    with_tx(conn, async |tx| update_settings_tx(tx, settings).await).await
}

async fn update_settings_tx(conn: &mut Connection, settings: &Settings) -> Result<(), OpError> {
    let row = settings.row();
    diesel::update(&row).set(&row).execute(conn).await?;
    diesel::delete(
        schema::permission_roles::table
            .filter(schema::permission_roles::guild_id.eq(settings.guild_id)),
    )
    .execute(conn)
    .await?;
    let mut rows = Vec::new();
    for &kind in Permission::ALL {
        let mut ids = settings.permission(kind).to_vec();
        ids.sort_unstable();
        ids.dedup();
        rows.extend(ids.into_iter().map(|role_id| NewPermissionRole {
            guild_id: settings.guild_id,
            kind,
            role_id,
        }));
    }
    if !rows.is_empty() {
        diesel::insert_into(schema::permission_roles::table)
            .values(&rows)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Who a new event in `channel_id` mentions: the channel's own setting, or the
/// server's where it has none. Roles deleted in Discord drop out.
pub async fn new_event_mention(
    conn: &mut Connection,
    guild_id: i64,
    channel_id: i64,
) -> Result<Mention, OpError> {
    let channel: Option<Channel> = Channel::in_guild(guild_id)
        .filter(schema::channels::id.eq(channel_id))
        .first(conn)
        .await
        .optional()?;
    let mention = match channel.and_then(|channel| channel.own_mention()) {
        Some(own) => own,
        None => settings(conn, guild_id).await?.mention,
    };
    live_mention(conn, guild_id, mention).await
}

/// `mention` without the roles Discord no longer has.
pub async fn live_mention(
    conn: &mut Connection,
    guild_id: i64,
    mention: Mention,
) -> Result<Mention, OpError> {
    if mention.role_ids.is_empty() {
        return Ok(mention);
    }
    let live: Vec<i64> = list_roles(conn, guild_id)
        .await?
        .into_iter()
        .map(|role| role.id)
        .collect();
    Ok(Mention {
        everyone: mention.everyone,
        role_ids: mention
            .role_ids
            .into_iter()
            .filter(|id| live.contains(id))
            .collect(),
    })
}

/// Sets who a new event in the channel mentions; none follows the server.
pub async fn set_channel_mention(
    conn: &mut Connection,
    channel_id: i64,
    mention: Option<&Mention>,
) -> Result<(), OpError> {
    diesel::update(schema::channels::table.filter(schema::channels::id.eq(channel_id)))
        .set((
            schema::channels::mention_everyone.eq(mention.map(|m| m.everyone)),
            schema::channels::mention_role_ids.eq(mention.map(|m| m.role_ids.clone())),
        ))
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn set_guild_timezone(
    conn: &mut Connection,
    guild_id: i64,
    timezone: &str,
) -> Result<(), OpError> {
    diesel::update(schema::guilds::table.filter(schema::guilds::id.eq(guild_id)))
        .set(schema::guilds::timezone.eq(timezone))
        .execute(conn)
        .await?;
    Ok(())
}

/// The server's roles that still exist in Discord.
pub async fn list_roles(conn: &mut Connection, guild_id: i64) -> Result<Vec<Role>, OpError> {
    Ok(Role::in_guild(guild_id)
        .filter(schema::roles::gone_at.is_null())
        .order(schema::roles::id.asc())
        .load(conn)
        .await?)
}

pub async fn role_by_discord(
    conn: &mut Connection,
    guild_id: i64,
    discord_id: &str,
) -> Result<Option<Role>, OpError> {
    Ok(Role::in_guild(guild_id)
        .filter(schema::roles::discord_id.eq(discord_id))
        .first(conn)
        .await
        .optional()?)
}

pub async fn role(conn: &mut Connection, id: i64) -> Result<Option<Role>, OpError> {
    Ok(Role::by_id(id).first(conn).await.optional()?)
}

pub async fn role_by_name(
    conn: &mut Connection,
    guild_id: i64,
    name: &str,
) -> Result<Option<Role>, OpError> {
    Ok(Role::named(guild_id, name).first(conn).await.optional()?)
}

/// The channels `membership_id` made their newest events in, newest first,
/// each once, without channels Discord deleted.
pub async fn recent_event_channels(
    conn: &mut Connection,
    guild_id: i64,
    membership_id: i64,
) -> Result<Vec<i64>, OpError> {
    let recent: Vec<i64> = schema::events::table
        .inner_join(schema::channels::table)
        .filter(schema::events::guild_id.eq(guild_id))
        .filter(schema::events::created_by.eq(membership_id))
        .filter(schema::channels::gone_at.is_null())
        .order((schema::events::created_at.desc(), schema::events::id.desc()))
        .select(schema::events::channel_id)
        .limit(20)
        .load(conn)
        .await?;
    let mut out = Vec::new();
    for id in recent {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// The server's channels that still exist, for picking where to post.
pub async fn list_channels(conn: &mut Connection, guild_id: i64) -> Result<Vec<Channel>, OpError> {
    Ok(Channel::in_guild(guild_id)
        .filter(schema::channels::gone_at.is_null())
        .order((schema::channels::position.asc(), schema::channels::id.asc()))
        .load(conn)
        .await?)
}

/// Every channel the server has had, including deleted ones events still point at.
pub async fn all_channels(conn: &mut Connection, guild_id: i64) -> Result<Vec<Channel>, OpError> {
    Ok(Channel::in_guild(guild_id)
        .order((schema::channels::position.asc(), schema::channels::id.asc()))
        .load(conn)
        .await?)
}

pub async fn channel(conn: &mut Connection, id: i64) -> Result<Option<Channel>, OpError> {
    Ok(Channel::by_id(id).first(conn).await.optional()?)
}

pub async fn channel_by_name(
    conn: &mut Connection,
    guild_id: i64,
    name: &str,
) -> Result<Option<Channel>, OpError> {
    let name = name.trim_start_matches('#');
    Ok(Channel::named(guild_id, name)
        .first(conn)
        .await
        .optional()?)
}

pub async fn channel_by_discord(
    conn: &mut Connection,
    guild_id: i64,
    discord_id: &str,
) -> Result<Option<Channel>, OpError> {
    Ok(Channel::by_discord(guild_id, discord_id)
        .first(conn)
        .await
        .optional()?)
}

pub async fn list_memberships(
    conn: &mut Connection,
    guild_id: i64,
) -> Result<Vec<Membership>, OpError> {
    Ok(Membership::in_guild(guild_id)
        .order(schema::memberships::name.asc())
        .load(conn)
        .await?)
}

pub async fn membership(conn: &mut Connection, id: i64) -> Result<Option<Membership>, OpError> {
    Ok(Membership::by_id(id).first(conn).await.optional()?)
}

pub async fn membership_by_handle(
    conn: &mut Connection,
    guild_id: i64,
    handle: &str,
) -> Result<Option<Membership>, OpError> {
    let handle = handle.trim_start_matches('@');
    Ok(Membership::by_handle(guild_id, handle)
        .first(conn)
        .await
        .optional()?)
}

#[derive(Insertable)]
#[diesel(table_name = schema::users)]
struct NewUser<'a> {
    discord_id: &'a str,
}

pub async fn ensure_user(conn: &mut Connection, discord_id: &str) -> Result<i64, OpError> {
    diesel::insert_into(schema::users::table)
        .values(&NewUser { discord_id })
        .on_conflict(schema::users::discord_id)
        .do_nothing()
        .execute(conn)
        .await?;
    schema::users::table
        .filter(schema::users::discord_id.eq(discord_id))
        .select(schema::users::id)
        .first(conn)
        .await
        .map_err(Into::into)
}

pub async fn discord_id_for_membership(
    conn: &mut Connection,
    membership_id: i64,
) -> Result<String, OpError> {
    schema::memberships::table
        .inner_join(schema::users::table)
        .filter(schema::memberships::id.eq(membership_id))
        .select(schema::users::discord_id)
        .first(conn)
        .await
        .optional()?
        .ok_or(OpError::NotFound)
}

pub async fn membership_by_discord(
    conn: &mut Connection,
    guild_id: i64,
    discord_id: &str,
) -> Result<Option<Membership>, OpError> {
    Ok(schema::memberships::table
        .inner_join(schema::users::table)
        .filter(schema::memberships::guild_id.eq(guild_id))
        .filter(schema::users::discord_id.eq(discord_id))
        .select(Membership::as_select())
        .first(conn)
        .await
        .optional()?)
}

pub async fn membership_role_ids(
    conn: &mut Connection,
    membership: &Membership,
) -> Result<Vec<i64>, OpError> {
    let roles: Vec<Role> = MembershipRole::belonging_to(membership)
        .inner_join(schema::roles::table)
        .select(Role::as_select())
        .load(conn)
        .await?;
    Ok(roles.into_iter().map(|role| role.id).collect())
}

pub async fn membership_has_role(
    conn: &mut Connection,
    membership_id: i64,
    role_id: i64,
) -> Result<bool, OpError> {
    let n: i64 = schema::membership_roles::table
        .filter(schema::membership_roles::membership_id.eq(membership_id))
        .filter(schema::membership_roles::role_id.eq(role_id))
        .count()
        .get_result(conn)
        .await?;
    Ok(n > 0)
}

pub async fn replace_discord_roles(
    conn: &mut Connection,
    guild_id: i64,
    membership_id: i64,
    discord_role_ids: &[String],
) -> Result<(), OpError> {
    let known = list_roles(conn, guild_id).await?;
    let role_ids: Vec<i64> = known
        .into_iter()
        .filter(|role| {
            role.discord_id
                .as_deref()
                .is_some_and(|id| discord_role_ids.iter().any(|wanted| wanted == id))
        })
        .map(|role| role.id)
        .collect();
    // Requests and the gateway may replace the same member's roles at once:
    // the transaction keeps readers from seeing them roleless in between, and
    // the insert skips rows another replacement has just written.
    with_tx(conn, async |conn| {
        diesel::delete(
            schema::membership_roles::table
                .filter(schema::membership_roles::membership_id.eq(membership_id)),
        )
        .execute(conn)
        .await?;
        insert_membership_roles(conn, membership_id, &role_ids).await
    })
    .await
}

#[derive(Insertable)]
#[diesel(table_name = schema::membership_roles)]
struct NewMembershipRole {
    membership_id: i64,
    role_id: i64,
}

pub async fn insert_membership_roles(
    conn: &mut Connection,
    membership_id: i64,
    role_ids: &[i64],
) -> Result<(), OpError> {
    let mut ids = role_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let rows: Vec<_> = ids
        .into_iter()
        .map(|role_id| NewMembershipRole {
            membership_id,
            role_id,
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    diesel::insert_into(schema::membership_roles::table)
        .values(&rows)
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn event(conn: &mut Connection, id: i64) -> Result<Option<Event>, OpError> {
    Ok(Event::by_id(id).first(conn).await.optional()?)
}

pub async fn event_by_public(
    conn: &mut Connection,
    public_id: &str,
) -> Result<Option<Event>, OpError> {
    let Some(public_id) = crate::ids::parse_event_id(public_id) else {
        return Ok(None);
    };
    Ok(Event::by_public(public_id).first(conn).await.optional()?)
}

pub async fn discord_server_id(conn: &mut Connection, guild_id: i64) -> Result<String, OpError> {
    let guild = guild(conn, guild_id).await?.ok_or(OpError::NotFound)?;
    guild
        .discord_id
        .filter(|id| !id.is_empty())
        .ok_or(OpError::NotFound)
}

pub async fn list_events(conn: &mut Connection, guild_id: i64) -> Result<Vec<Event>, OpError> {
    Ok(Event::in_guild(guild_id)
        .order((schema::events::starts_at.asc(), schema::events::id.asc()))
        .load(conn)
        .await?)
}

/// The server's events in `status`, soonest first.
pub async fn events_with_status(
    conn: &mut Connection,
    guild_id: i64,
    status: EventStatus,
) -> Result<Vec<Event>, OpError> {
    Ok(Event::in_guild(guild_id)
        .filter(schema::events::status.eq(status))
        .order((schema::events::starts_at.asc(), schema::events::id.asc()))
        .load(conn)
        .await?)
}

pub async fn events_in_series(
    conn: &mut Connection,
    series_id: i64,
) -> Result<Vec<Event>, OpError> {
    Ok(Event::in_series(series_id)
        .order((
            schema::events::occurrence_index.asc(),
            schema::events::id.asc(),
        ))
        .load(conn)
        .await?)
}

pub async fn list_series(conn: &mut Connection, guild_id: i64) -> Result<Vec<Series>, OpError> {
    Ok(Series::in_guild(guild_id)
        .order(schema::series::id.desc())
        .load(conn)
        .await?)
}

pub async fn series(conn: &mut Connection, id: i64) -> Result<Option<Series>, OpError> {
    Ok(Series::by_id(id).first(conn).await.optional()?)
}

pub async fn series_by_public(
    conn: &mut Connection,
    public_id: &str,
) -> Result<Option<Series>, OpError> {
    let Some(public_id) = crate::ids::parse_event_id(public_id) else {
        return Ok(None);
    };
    Ok(Series::by_public(public_id).first(conn).await.optional()?)
}

pub async fn options_for(
    conn: &mut Connection,
    event: &Event,
) -> Result<Vec<SignupOption>, OpError> {
    load_options(conn, OptionsOf::Events(&[event.id])).await
}

enum OptionsOf<'a> {
    Events(&'a [i64]),
    One(i64),
}

/// Options with their library type, in each event's order.
async fn load_options(
    conn: &mut Connection,
    of: OptionsOf<'_>,
) -> Result<Vec<SignupOption>, OpError> {
    let mut query = schema::signup_options::table
        .inner_join(schema::option_library::table)
        .select((
            SignupOptionRow::as_select(),
            (
                schema::option_library::name,
                schema::option_library::emoji,
                schema::option_library::attending,
                schema::option_library::public_id,
            ),
        ))
        .order((
            schema::signup_options::position.asc(),
            schema::signup_options::id.asc(),
        ))
        .into_boxed();
    query = match of {
        OptionsOf::Events(ids) => query.filter(schema::signup_options::event_id.eq_any(ids)),
        OptionsOf::One(id) => query.filter(schema::signup_options::id.eq(id)),
    };
    let rows: Vec<(SignupOptionRow, (String, String, bool, Uuid))> = query.load(conn).await?;
    Ok(rows
        .into_iter()
        .map(
            |(row, (name, emoji, attending, type_public_id))| SignupOption {
                id: row.id,
                event_id: row.event_id,
                type_id: row.type_id,
                type_public_id,
                name,
                emoji,
                capacity: row.capacity,
                max_guests: row.max_guests,
                role_id: row.role_id,
                reminders_enabled: attending,
                position: row.position,
                public_id: row.public_id,
            },
        )
        .collect())
}

pub async fn options_by_event(
    conn: &mut Connection,
    events: &[Event],
) -> Result<Vec<Vec<SignupOption>>, OpError> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = events.iter().map(|event| event.id).collect();
    let rows = load_options(conn, OptionsOf::Events(&ids)).await?;
    Ok(events
        .iter()
        .map(|event| {
            rows.iter()
                .filter(|opt| opt.event_id == event.id)
                .cloned()
                .collect()
        })
        .collect())
}

pub async fn option(conn: &mut Connection, id: i64) -> Result<Option<SignupOption>, OpError> {
    Ok(load_options(conn, OptionsOf::One(id))
        .await?
        .into_iter()
        .next())
}

pub async fn signups_for(conn: &mut Connection, event: &Event) -> Result<Vec<Signup>, OpError> {
    Ok(Signup::for_event(event.id).load(conn).await?)
}

pub async fn signups_by_event(
    conn: &mut Connection,
    events: &[Event],
) -> Result<Vec<Vec<Signup>>, OpError> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = events.iter().map(|event| event.id).collect();
    let rows = Signup::for_events(&ids).load(conn).await?;
    Ok(rows.grouped_by(events))
}

pub async fn reminders_for(conn: &mut Connection, event: &Event) -> Result<Vec<Reminder>, OpError> {
    Ok(Reminder::for_event(event.id).load(conn).await?)
}

pub async fn reminders_by_event(
    conn: &mut Connection,
    events: &[Event],
) -> Result<Vec<Vec<Reminder>>, OpError> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = events.iter().map(|event| event.id).collect();
    let rows = Reminder::for_events(&ids).load(conn).await?;
    Ok(rows.grouped_by(events))
}

pub async fn events_in_active_series(
    conn: &mut Connection,
    guild_id: i64,
) -> Result<Vec<Event>, OpError> {
    Ok(schema::events::table
        .inner_join(schema::series::table)
        .filter(schema::events::guild_id.eq(guild_id))
        .filter(schema::series::active.eq(true))
        .order((
            schema::events::series_id.asc(),
            schema::events::occurrence_index.asc(),
            schema::events::id.asc(),
        ))
        .select(Event::as_select())
        .load(conn)
        .await?)
}

pub async fn event_role_ids(
    conn: &mut Connection,
    event: &Event,
    kind: EventRoleKind,
) -> Result<Vec<i64>, OpError> {
    let roles: Vec<Role> = EventRole::belonging_to(event)
        .filter(schema::event_roles::kind.eq(kind))
        .inner_join(schema::roles::table)
        .select(Role::as_select())
        .load(conn)
        .await?;
    Ok(roles.into_iter().map(|role| role.id).collect())
}

/// A server's activity, or only one of its events'.
/// The server's activity, or one event's, leaving out the `hidden` events'.
pub async fn count_activity(
    conn: &mut Connection,
    guild_id: i64,
    event_id: Option<i64>,
    hidden: &[i64],
) -> Result<i64, OpError> {
    let mut query = Activity::in_guild(guild_id).into_boxed();
    if let Some(event_id) = event_id {
        query = query.filter(schema::activity::event_id.eq(event_id));
    }
    if !hidden.is_empty() {
        query = query.filter(
            schema::activity::event_id
                .is_null()
                .or(schema::activity::event_id.ne_all(hidden.to_vec())),
        );
    }
    Ok(query.count().get_result(conn).await?)
}

pub async fn list_activity(
    conn: &mut Connection,
    guild_id: i64,
    event_id: Option<i64>,
    hidden: &[i64],
    limit: i64,
    offset: i64,
) -> Result<Vec<Activity>, OpError> {
    let mut query = Activity::in_guild(guild_id).into_boxed();
    if let Some(event_id) = event_id {
        query = query.filter(schema::activity::event_id.eq(event_id));
    }
    if !hidden.is_empty() {
        query = query.filter(
            schema::activity::event_id
                .is_null()
                .or(schema::activity::event_id.ne_all(hidden.to_vec())),
        );
    }
    Ok(query
        .order(schema::activity::id.desc())
        .limit(limit)
        .offset(offset)
        .load(conn)
        .await?)
}

pub async fn list_presets(conn: &mut Connection, guild_id: i64) -> Result<Vec<Preset>, OpError> {
    Ok(Preset::in_guild(guild_id)
        .order(schema::presets::name.asc())
        .load(conn)
        .await?)
}

pub async fn preset(conn: &mut Connection, id: i64) -> Result<Option<Preset>, OpError> {
    Ok(Preset::by_id(id).first(conn).await.optional()?)
}

pub async fn preset_by_public(
    conn: &mut Connection,
    public_id: &str,
) -> Result<Option<Preset>, OpError> {
    let Some(public_id) = crate::ids::parse_event_id(public_id) else {
        return Ok(None);
    };
    Ok(Preset::by_public(public_id).first(conn).await.optional()?)
}

pub async fn list_library(
    conn: &mut Connection,
    guild_id: i64,
) -> Result<Vec<LibraryOption>, OpError> {
    Ok(LibraryOption::query()
        .filter(schema::option_library::guild_id.eq(guild_id))
        .order(schema::option_library::name.asc())
        .load(conn)
        .await?)
}

pub async fn thread_member_ids(conn: &mut Connection, event: &Event) -> Result<Vec<i64>, OpError> {
    let members: Vec<Membership> = ThreadMember::belonging_to(event)
        .inner_join(schema::memberships::table)
        .select(Membership::as_select())
        .load(conn)
        .await?;
    Ok(members.into_iter().map(|member| member.id).collect())
}

pub async fn grant_membership_ids(
    conn: &mut Connection,
    event: &Event,
) -> Result<Vec<i64>, OpError> {
    let members: Vec<Membership> = RoleGrant::belonging_to(event)
        .inner_join(schema::memberships::table)
        .select(Membership::as_select())
        .load(conn)
        .await?;
    Ok(members.into_iter().map(|member| member.id).collect())
}

pub async fn thread_discord_id(
    conn: &mut Connection,
    event_id: i64,
) -> Result<Option<String>, OpError> {
    Ok(schema::threads::table
        .filter(schema::threads::event_id.eq(event_id))
        .select(schema::threads::discord_id)
        .first(conn)
        .await
        .optional()?
        .flatten())
}

/// The message in an event's thread that carries the post's buttons, if one
/// was posted.
pub async fn thread_buttons_message_id(
    conn: &mut Connection,
    event_id: i64,
) -> Result<Option<String>, OpError> {
    Ok(schema::threads::table
        .filter(schema::threads::event_id.eq(event_id))
        .select(schema::threads::buttons_message_id)
        .first(conn)
        .await
        .optional()?
        .flatten())
}

/// Remembers the thread's buttons message, or forgets it with None.
pub async fn set_thread_buttons_message_id(
    conn: &mut Connection,
    event_id: i64,
    message_id: Option<&str>,
) -> Result<(), OpError> {
    diesel::update(schema::threads::table.filter(schema::threads::event_id.eq(event_id)))
        .set(schema::threads::buttons_message_id.eq(message_id))
        .execute(conn)
        .await?;
    Ok(())
}

/// Remembers an event's Discord thread, whether or not Marian kept a row for it yet.
pub async fn set_thread_discord_id(
    conn: &mut Connection,
    event_id: i64,
    name: &str,
    discord_id: &str,
) -> Result<(), OpError> {
    diesel::insert_into(schema::threads::table)
        .values((
            schema::threads::event_id.eq(event_id),
            schema::threads::name.eq(name),
            schema::threads::discord_id.eq(discord_id),
        ))
        .on_conflict(schema::threads::event_id)
        .do_update()
        .set((
            schema::threads::name.eq(name),
            schema::threads::discord_id.eq(discord_id),
            // A buttons message belongs to the thread it was posted in.
            schema::threads::buttons_message_id.eq(None::<String>),
        ))
        .execute(conn)
        .await?;
    Ok(())
}

/// An event's thread: the name Discord has for it, and its Discord id once
/// it has one.
pub async fn thread(
    conn: &mut Connection,
    event_id: i64,
) -> Result<Option<(String, Option<String>)>, OpError> {
    Ok(schema::threads::table
        .filter(schema::threads::event_id.eq(event_id))
        .select((schema::threads::name, schema::threads::discord_id))
        .first(conn)
        .await
        .optional()?)
}

/// Remembers the name an event's thread was renamed to in Discord.
pub async fn set_thread_name(
    conn: &mut Connection,
    event_id: i64,
    name: &str,
) -> Result<(), OpError> {
    diesel::update(schema::threads::table.filter(schema::threads::event_id.eq(event_id)))
        .set(schema::threads::name.eq(name))
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn set_role_discord_id(
    conn: &mut Connection,
    role_id: i64,
    discord_id: &str,
) -> Result<(), OpError> {
    diesel::update(schema::roles::table.filter(schema::roles::id.eq(role_id)))
        .set(schema::roles::discord_id.eq(discord_id))
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn discord_ids_for_memberships(
    conn: &mut Connection,
    membership_ids: &[i64],
) -> Result<Vec<String>, OpError> {
    let mut ids: Vec<String> = schema::memberships::table
        .inner_join(schema::users::table)
        .filter(schema::memberships::id.eq_any(membership_ids))
        .select(schema::users::discord_id)
        .load(conn)
        .await?;
    ids.sort();
    ids.dedup();
    Ok(ids)
}

pub async fn applied_membership_ids(
    conn: &mut Connection,
    event_id: i64,
    kind: AccessKind,
) -> Result<Vec<String>, OpError> {
    Ok(schema::applied_access::table
        .filter(schema::applied_access::event_id.eq(event_id))
        .filter(schema::applied_access::kind.eq(kind))
        .order(schema::applied_access::discord_user_id.asc())
        .select(schema::applied_access::discord_user_id)
        .load(conn)
        .await?)
}

#[derive(Insertable)]
#[diesel(table_name = schema::applied_access)]
struct NewApplied<'a> {
    event_id: i64,
    discord_user_id: &'a str,
    kind: AccessKind,
}

pub async fn mark_applied(
    conn: &mut Connection,
    event_id: i64,
    kind: AccessKind,
    discord_user_id: &str,
) -> Result<(), OpError> {
    diesel::insert_into(schema::applied_access::table)
        .values(&NewApplied {
            event_id,
            discord_user_id,
            kind,
        })
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn clear_applied(
    conn: &mut Connection,
    event_id: i64,
    kind: AccessKind,
    discord_user_id: &str,
) -> Result<(), OpError> {
    diesel::delete(
        schema::applied_access::table
            .filter(schema::applied_access::event_id.eq(event_id))
            .filter(schema::applied_access::kind.eq(kind))
            .filter(schema::applied_access::discord_user_id.eq(discord_user_id)),
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn count_status(
    conn: &mut Connection,
    guild_id: i64,
    status: EventStatus,
) -> Result<i64, OpError> {
    Ok(schema::events::table
        .filter(schema::events::guild_id.eq(guild_id))
        .filter(schema::events::status.eq(status))
        .count()
        .get_result(conn)
        .await?)
}

/// Posted events that have not ended, plus scheduled posts.
pub async fn count_upcoming(conn: &mut Connection, guild_id: i64) -> Result<i64, OpError> {
    let now = Utc::now();
    let rows: Vec<(EventStatus, DateTime<Utc>, i64)> = schema::events::table
        .filter(schema::events::guild_id.eq(guild_id))
        .filter(schema::events::status.eq_any([EventStatus::Posted, EventStatus::Scheduled]))
        .select((
            schema::events::status,
            schema::events::starts_at,
            schema::events::duration_minutes,
        ))
        .load(conn)
        .await?;
    Ok(rows
        .into_iter()
        .filter(|(status, starts, minutes)| match status {
            EventStatus::Posted => *starts + chrono::Duration::minutes(*minutes) >= now,
            EventStatus::Scheduled => true,
            _ => false,
        })
        .count() as i64)
}

pub async fn count_active_series(conn: &mut Connection, guild_id: i64) -> Result<i64, OpError> {
    Ok(schema::series::table
        .filter(schema::series::guild_id.eq(guild_id))
        .filter(schema::series::active.eq(true))
        .filter(schema::series::cadence.ne(Cadence::Once))
        .count()
        .get_result(conn)
        .await?)
}

pub struct WebSession {
    pub token: String,
    pub discord_user_id: String,
    pub display_name: String,
    pub guild_id: i64,
    pub membership_id: i64,
    pub created_at: DateTime<Utc>,
    pub guilds: Vec<i64>,
    pub grant: Option<DiscordGrant>,
    pub guilds_checked_at: DateTime<Utc>,
    /// The MCP client holding it; `None` for a browser sign-in.
    pub mcp_client: Option<String>,
}

/// The member's Discord OAuth grant, kept to re-read their server list.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscordGrant {
    pub access: String,
    pub refresh: String,
    pub expires_at: DateTime<Utc>,
}

/// How long a web session lasts after sign-in.
pub const SESSION_DAYS: i64 = 30;

#[derive(Insertable)]
#[diesel(table_name = schema::web_sessions)]
struct NewWebSession<'a> {
    token: &'a str,
    discord_user_id: &'a str,
    display_name: &'a str,
    guild_id: i64,
    membership_id: i64,
    created_at: DateTime<Utc>,
    discord_access: Option<&'a str>,
    discord_refresh: Option<&'a str>,
    discord_expires_at: Option<DateTime<Utc>>,
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_web_session(
    conn: &mut Connection,
    token: &str,
    discord_user_id: &str,
    display_name: &str,
    guild_id: i64,
    membership_id: i64,
    guilds: &[i64],
    grant: Option<&DiscordGrant>,
) -> Result<(), OpError> {
    let token = token.to_string();
    let discord_user_id = discord_user_id.to_string();
    let display_name = display_name.to_string();
    let guilds = guilds.to_vec();
    with_tx(conn, async |conn| {
        diesel::insert_into(schema::web_sessions::table)
            .values(&NewWebSession {
                token: &token,
                discord_user_id: &discord_user_id,
                display_name: &display_name,
                guild_id,
                membership_id,
                created_at: Utc::now(),
                discord_access: grant.map(|grant| grant.access.as_str()),
                discord_refresh: grant.map(|grant| grant.refresh.as_str()),
                discord_expires_at: grant.map(|grant| grant.expires_at),
            })
            .execute(conn)
            .await?;
        insert_session_guilds(conn, &token, &guilds).await?;
        Ok(())
    })
    .await
}

#[derive(Insertable)]
#[diesel(table_name = schema::web_session_guilds)]
struct NewSessionGuild<'a> {
    token: &'a str,
    guild_id: i64,
}

async fn insert_session_guilds(
    conn: &mut Connection,
    token: &str,
    guilds: &[i64],
) -> Result<(), OpError> {
    let rows: Vec<_> = guilds
        .iter()
        .map(|guild_id| NewSessionGuild {
            token,
            guild_id: *guild_id,
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    diesel::insert_into(schema::web_session_guilds::table)
        .values(&rows)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn web_session(
    conn: &mut Connection,
    token: &str,
) -> Result<Option<WebSession>, OpError> {
    let Some(row) = SessionRow::query()
        .filter(schema::web_sessions::token.eq(token))
        .first(conn)
        .await
        .optional()?
    else {
        return Ok(None);
    };
    let guilds = SessionGuild::belonging_to(&row)
        .select(SessionGuild::as_select())
        .load(conn)
        .await?
        .into_iter()
        .map(|link| link.guild_id)
        .collect();
    let grant = match (
        row.discord_access,
        row.discord_refresh,
        row.discord_expires_at,
    ) {
        (Some(access), Some(refresh), Some(expires_at)) => Some(DiscordGrant {
            access,
            refresh,
            expires_at,
        }),
        _ => None,
    };
    Ok(Some(WebSession {
        token: row.token,
        discord_user_id: row.discord_user_id,
        display_name: row.display_name,
        guild_id: row.guild_id,
        membership_id: row.membership_id,
        created_at: row.created_at,
        guilds,
        grant,
        guilds_checked_at: row.guilds_checked_at,
        mcp_client: row.mcp_client,
    }))
}

/// Notes that the session's servers were just looked at, so a burst of
/// requests asks Discord once.
/// Claims the session's next server check: true for exactly one caller once
/// the last check is older than `checked_before`, across requests and replicas.
pub async fn claim_session_guilds_check(
    conn: &mut Connection,
    token: &str,
    checked_before: DateTime<Utc>,
) -> Result<bool, OpError> {
    let claimed = diesel::update(
        schema::web_sessions::table
            .filter(schema::web_sessions::token.eq(token))
            .filter(schema::web_sessions::guilds_checked_at.lt(checked_before)),
    )
    .set(schema::web_sessions::guilds_checked_at.eq(Utc::now()))
    .execute(conn)
    .await?;
    Ok(claimed == 1)
}

/// Replaces the session's grant; `None` forgets it once Discord stops honouring it.
pub async fn set_session_grant(
    conn: &mut Connection,
    token: &str,
    grant: Option<&DiscordGrant>,
) -> Result<(), OpError> {
    diesel::update(schema::web_sessions::table.filter(schema::web_sessions::token.eq(token)))
        .set((
            schema::web_sessions::discord_access.eq(grant.map(|grant| grant.access.as_str())),
            schema::web_sessions::discord_refresh.eq(grant.map(|grant| grant.refresh.as_str())),
            schema::web_sessions::discord_expires_at.eq(grant.map(|grant| grant.expires_at)),
        ))
        .execute(conn)
        .await?;
    Ok(())
}

/// Swaps the session's servers for `guilds`, landing on `home` when the one it
/// pointed at is no longer among them.
pub async fn replace_session_guilds(
    conn: &mut Connection,
    token: &str,
    guilds: &[i64],
    home: (i64, i64),
) -> Result<(), OpError> {
    with_tx(conn, async |conn| {
        diesel::delete(
            schema::web_session_guilds::table.filter(schema::web_session_guilds::token.eq(token)),
        )
        .execute(conn)
        .await?;
        insert_session_guilds(conn, token, guilds).await?;
        let current: i64 = schema::web_sessions::table
            .filter(schema::web_sessions::token.eq(token))
            .select(schema::web_sessions::guild_id)
            .first(conn)
            .await?;
        let sessions = schema::web_sessions::table.filter(schema::web_sessions::token.eq(token));
        if guilds.contains(&current) {
            diesel::update(sessions)
                .set(schema::web_sessions::guilds_checked_at.eq(Utc::now()))
                .execute(conn)
                .await?;
        } else {
            diesel::update(sessions)
                .set((
                    schema::web_sessions::guild_id.eq(home.0),
                    schema::web_sessions::membership_id.eq(home.1),
                    schema::web_sessions::guilds_checked_at.eq(Utc::now()),
                ))
                .execute(conn)
                .await?;
        }
        Ok(())
    })
    .await
}

/// Live sessions that can't open this server yet, as (token, Discord user id,
/// display name); only `user`'s when given.
pub async fn sessions_without_guild(
    conn: &mut Connection,
    guild_id: i64,
    user: Option<&str>,
) -> Result<Vec<(String, String, String)>, OpError> {
    let has_it = schema::web_session_guilds::table
        .filter(schema::web_session_guilds::guild_id.eq(guild_id))
        .select(schema::web_session_guilds::token);
    let mut query = schema::web_sessions::table
        .filter(
            schema::web_sessions::created_at.gt(Utc::now() - chrono::Duration::days(SESSION_DAYS)),
        )
        .filter(diesel::dsl::not(schema::web_sessions::token.eq_any(has_it)))
        .into_boxed();
    if let Some(user) = user {
        query = query.filter(schema::web_sessions::discord_user_id.eq(user.to_string()));
    }
    Ok(query
        .select((
            schema::web_sessions::token,
            schema::web_sessions::discord_user_id,
            schema::web_sessions::display_name,
        ))
        .order(schema::web_sessions::discord_user_id.asc())
        .load(conn)
        .await?)
}

/// Takes a server out of the member's sessions once they leave it. A session
/// that was on it moves to another of its servers, or ends with none left.
pub async fn drop_session_guild(
    conn: &mut Connection,
    discord_user_id: &str,
    guild_id: i64,
) -> Result<(), OpError> {
    with_tx(conn, async |conn| {
        let tokens: Vec<String> = schema::web_sessions::table
            .filter(schema::web_sessions::discord_user_id.eq(discord_user_id))
            .select(schema::web_sessions::token)
            .load(conn)
            .await?;
        diesel::delete(
            schema::web_session_guilds::table
                .filter(schema::web_session_guilds::token.eq_any(&tokens))
                .filter(schema::web_session_guilds::guild_id.eq(guild_id)),
        )
        .execute(conn)
        .await?;
        let stranded: Vec<String> = schema::web_sessions::table
            .filter(schema::web_sessions::token.eq_any(&tokens))
            .filter(schema::web_sessions::guild_id.eq(guild_id))
            .select(schema::web_sessions::token)
            .load(conn)
            .await?;
        for token in stranded {
            let next = schema::web_session_guilds::table
                .inner_join(
                    schema::memberships::table
                        .on(schema::memberships::guild_id.eq(schema::web_session_guilds::guild_id)),
                )
                .inner_join(
                    schema::users::table.on(schema::users::id.eq(schema::memberships::user_id)),
                )
                .filter(schema::web_session_guilds::token.eq(&token))
                .filter(schema::users::discord_id.eq(discord_user_id))
                .order(schema::web_session_guilds::guild_id.asc())
                .select((
                    schema::web_session_guilds::guild_id,
                    schema::memberships::id,
                ))
                .first::<(i64, i64)>(conn)
                .await
                .optional()?;
            let session =
                schema::web_sessions::table.filter(schema::web_sessions::token.eq(&token));
            match next {
                Some((next_guild, membership_id)) => {
                    diesel::update(session)
                        .set((
                            schema::web_sessions::guild_id.eq(next_guild),
                            schema::web_sessions::membership_id.eq(membership_id),
                        ))
                        .execute(conn)
                        .await?;
                }
                None => {
                    diesel::delete(session).execute(conn).await?;
                }
            }
        }
        Ok(())
    })
    .await
}

pub async fn add_session_guild(
    conn: &mut Connection,
    token: &str,
    guild_id: i64,
) -> Result<(), OpError> {
    diesel::insert_into(schema::web_session_guilds::table)
        .values(&NewSessionGuild { token, guild_id })
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

/// Deletes sign-ins older than `SESSION_DAYS`, with the Discord tokens they
/// hold. Returns how many went.
pub async fn delete_expired_sessions(
    conn: &mut Connection,
    now: DateTime<Utc>,
) -> Result<usize, OpError> {
    let cutoff = now - chrono::Duration::days(SESSION_DAYS);
    Ok(diesel::delete(
        schema::web_sessions::table.filter(schema::web_sessions::created_at.le(cutoff)),
    )
    .execute(conn)
    .await?)
}

/// An MCP client that registered itself.
#[derive(Debug, Clone, PartialEq, HasQuery)]
#[diesel(table_name = schema::mcp_clients)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct McpClient {
    pub id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Insertable)]
#[diesel(table_name = schema::mcp_clients)]
struct NewMcpClient<'a> {
    id: &'a str,
    name: &'a str,
    redirect_uris: &'a [String],
    created_at: DateTime<Utc>,
}

pub async fn insert_mcp_client(
    conn: &mut Connection,
    id: &str,
    name: &str,
    redirect_uris: &[String],
) -> Result<(), OpError> {
    diesel::insert_into(schema::mcp_clients::table)
        .values(&NewMcpClient {
            id,
            name,
            redirect_uris,
            created_at: Utc::now(),
        })
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn mcp_client(conn: &mut Connection, id: &str) -> Result<Option<McpClient>, OpError> {
    Ok(McpClient::query()
        .filter(schema::mcp_clients::id.eq(id))
        .first(conn)
        .await
        .optional()?)
}

/// An MCP client someone let act for them, with their newest sign-in for it.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectedMcpClient {
    pub id: String,
    pub name: String,
    pub allowed_at: DateTime<Utc>,
}

/// The MCP clients `discord_user_id` has a live sign-in for, newest first.
pub async fn connected_mcp_clients(
    conn: &mut Connection,
    discord_user_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<ConnectedMcpClient>, OpError> {
    let rows: Vec<(String, String, DateTime<Utc>)> = schema::web_sessions::table
        .inner_join(schema::mcp_clients::table)
        .filter(schema::web_sessions::discord_user_id.eq(discord_user_id))
        .filter(schema::web_sessions::created_at.gt(now - chrono::Duration::days(SESSION_DAYS)))
        .select((
            schema::mcp_clients::id,
            schema::mcp_clients::name,
            schema::web_sessions::created_at,
        ))
        .load(conn)
        .await?;
    let mut clients: Vec<ConnectedMcpClient> = Vec::new();
    for (id, name, allowed_at) in rows {
        match clients.iter_mut().find(|client| client.id == id) {
            Some(client) => client.allowed_at = client.allowed_at.max(allowed_at),
            None => clients.push(ConnectedMcpClient {
                id,
                name,
                allowed_at,
            }),
        }
    }
    clients.sort_by(|a, b| {
        b.allowed_at
            .cmp(&a.allowed_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(clients)
}

/// Ends every sign-in `discord_user_id` gave the MCP client `client_id`, and
/// says how many there were.
pub async fn delete_mcp_sessions(
    conn: &mut Connection,
    discord_user_id: &str,
    client_id: &str,
) -> Result<usize, OpError> {
    Ok(diesel::delete(
        schema::web_sessions::table
            .filter(schema::web_sessions::discord_user_id.eq(discord_user_id))
            .filter(schema::web_sessions::mcp_client.eq(client_id)),
    )
    .execute(conn)
    .await?)
}

/// An MCP client's sign-in, from its authorize request until its code is used.
#[derive(Debug, Clone, PartialEq, HasQuery, Insertable)]
#[diesel(table_name = schema::mcp_authorizations)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct McpAuthorization {
    pub id: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub state: Option<String>,
    pub created_at: DateTime<Utc>,
    pub code: Option<String>,
    pub session_token: Option<String>,
    pub discord_access: Option<String>,
    pub discord_refresh: Option<String>,
    pub discord_expires_at: Option<DateTime<Utc>>,
}

impl McpAuthorization {
    /// The Discord grant Discord gave the client when the person allowed it.
    pub fn grant(&self) -> Option<DiscordGrant> {
        Some(DiscordGrant {
            access: self.discord_access.clone()?,
            refresh: self.discord_refresh.clone()?,
            expires_at: self.discord_expires_at?,
        })
    }
}

/// How long an MCP sign-in may take, from the authorize request until the
/// code is swapped for a token.
pub const MCP_AUTHORIZATION_MINUTES: i64 = 10;

pub async fn insert_mcp_authorization(
    conn: &mut Connection,
    authorization: &McpAuthorization,
) -> Result<(), OpError> {
    diesel::insert_into(schema::mcp_authorizations::table)
        .values(authorization)
        .execute(conn)
        .await?;
    Ok(())
}

/// The sign-in waiting for the person's answer, while it's fresh.
pub async fn pending_mcp_authorization(
    conn: &mut Connection,
    id: &str,
    now: DateTime<Utc>,
) -> Result<Option<McpAuthorization>, OpError> {
    use schema::mcp_authorizations as a;
    Ok(McpAuthorization::query()
        .filter(a::id.eq(id))
        .filter(a::code.is_null())
        .filter(a::created_at.gt(now - chrono::Duration::minutes(MCP_AUTHORIZATION_MINUTES)))
        .first(conn)
        .await
        .optional()?)
}

/// Gives a pending sign-in its code, for the browser sign-in that allowed it.
/// False when it was already answered or has expired.
pub async fn approve_mcp_authorization(
    conn: &mut Connection,
    id: &str,
    code: &str,
    session_token: &str,
    grant: &DiscordGrant,
    now: DateTime<Utc>,
) -> Result<bool, OpError> {
    use schema::mcp_authorizations as a;
    let changed = diesel::update(
        a::table
            .filter(a::id.eq(id))
            .filter(a::code.is_null())
            .filter(a::created_at.gt(now - chrono::Duration::minutes(MCP_AUTHORIZATION_MINUTES))),
    )
    .set((
        a::code.eq(code),
        a::session_token.eq(session_token),
        a::discord_access.eq(&grant.access),
        a::discord_refresh.eq(&grant.refresh),
        a::discord_expires_at.eq(grant.expires_at),
    ))
    .execute(conn)
    .await?;
    Ok(changed == 1)
}

/// Forgets a pending sign-in the person turned down.
pub async fn delete_mcp_authorization(conn: &mut Connection, id: &str) -> Result<(), OpError> {
    use schema::mcp_authorizations as a;
    diesel::delete(a::table.filter(a::id.eq(id)))
        .execute(conn)
        .await?;
    Ok(())
}

/// Takes an allowed sign-in by its code, once: the code can't be used again.
pub async fn take_mcp_code(
    conn: &mut Connection,
    code: &str,
    now: DateTime<Utc>,
) -> Result<Option<McpAuthorization>, OpError> {
    use schema::mcp_authorizations as a;
    let taken: Option<McpAuthorization> = diesel::delete(a::table.filter(a::code.eq(code)))
        .returning(McpAuthorization::as_returning())
        .get_result(conn)
        .await
        .optional()?;
    Ok(taken.filter(|taken| {
        taken.created_at > now - chrono::Duration::minutes(MCP_AUTHORIZATION_MINUTES)
    }))
}

/// A sign-in for an MCP client, as the person in `from`, with a Discord grant
/// of its own. It starts with their servers as `from` knows them, due a
/// re-read on its first request.
pub async fn insert_mcp_session(
    conn: &mut Connection,
    token: &str,
    from: &WebSession,
    client_id: &str,
    grant: &DiscordGrant,
) -> Result<(), OpError> {
    let token = token.to_string();
    let guilds = from.guilds.clone();
    let client_id = client_id.to_string();
    with_tx(conn, async |conn| {
        insert_web_session(
            conn,
            &token,
            &from.discord_user_id,
            &from.display_name,
            from.guild_id,
            from.membership_id,
            &guilds,
            Some(grant),
        )
        .await?;
        diesel::update(schema::web_sessions::table.filter(schema::web_sessions::token.eq(&token)))
            .set((
                schema::web_sessions::mcp_client.eq(&client_id),
                schema::web_sessions::guilds_checked_at.eq(DateTime::<Utc>::UNIX_EPOCH),
            ))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await
}

/// Forgets MCP sign-ins nobody finished, and registered clients that never
/// got a token, a day on.
pub async fn delete_stale_mcp(conn: &mut Connection, now: DateTime<Utc>) -> Result<usize, OpError> {
    use schema::{mcp_authorizations as a, mcp_clients as c, web_sessions as w};
    let authorizations = diesel::delete(
        a::table
            .filter(a::created_at.le(now - chrono::Duration::minutes(MCP_AUTHORIZATION_MINUTES))),
    )
    .execute(conn)
    .await?;
    let clients = diesel::delete(
        c::table
            .filter(c::created_at.le(now - chrono::Duration::days(1)))
            .filter(diesel::dsl::not(diesel::dsl::exists(
                w::table.filter(w::mcp_client.eq(c::id.nullable())),
            )))
            .filter(diesel::dsl::not(diesel::dsl::exists(
                a::table.filter(a::client_id.eq(c::id)),
            ))),
    )
    .execute(conn)
    .await?;
    Ok(authorizations + clients)
}

pub async fn delete_web_session(conn: &mut Connection, token: &str) -> Result<(), OpError> {
    diesel::delete(schema::web_sessions::table.filter(schema::web_sessions::token.eq(token)))
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(Insertable)]
#[diesel(table_name = schema::calendar_feeds)]
struct NewCalendarFeed<'a> {
    token: &'a str,
    user_id: i64,
    created_at: DateTime<Utc>,
}

pub async fn ensure_calendar_token(conn: &mut Connection, user_id: i64) -> Result<String, OpError> {
    let existing: Option<String> = schema::calendar_feeds::table
        .filter(schema::calendar_feeds::user_id.eq(user_id))
        .select(schema::calendar_feeds::token)
        .first(conn)
        .await
        .optional()?;
    if let Some(token) = existing {
        return Ok(token);
    }
    let token = crate::auth::random_token()?;
    diesel::insert_into(schema::calendar_feeds::table)
        .values(&NewCalendarFeed {
            token: &token,
            user_id,
            created_at: Utc::now(),
        })
        .execute(conn)
        .await?;
    Ok(token)
}

pub async fn calendar_user_id(conn: &mut Connection, token: &str) -> Result<Option<i64>, OpError> {
    Ok(schema::calendar_feeds::table
        .filter(schema::calendar_feeds::token.eq(token))
        .select(schema::calendar_feeds::user_id)
        .first(conn)
        .await
        .optional()?)
}

#[cfg(test)]
mod tests {
    use diesel::prelude::{Insertable, QueryableByName};
    use diesel::sql_query;
    use diesel_async::RunQueryDsl;

    use super::*;

    #[derive(Insertable)]
    #[diesel(table_name = schema::guilds)]
    struct SeedGuild<'a> {
        id: i64,
        name: &'a str,
        timezone: &'a str,
    }

    #[test]
    fn a_connection_string_names_the_database() {
        let url = parse_database_url("postgres://marian:marian@127.0.0.1/marian").unwrap();
        assert_eq!(url, "postgres://marian:marian@127.0.0.1/marian");

        let url = parse_database_url("  PostgreSQL://marian@localhost/marian ").unwrap();
        assert_eq!(url, "postgresql://marian@localhost/marian");

        let err = parse_database_url("sqlite://data/marian.db").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("sqlite"));
        assert!(!text.contains("marian.db"));

        let err = parse_database_url("mysql://user:secret@localhost/marian").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("mysql"));
        assert!(!text.contains("secret"));

        assert!(parse_database_url("").is_err());
        assert!(parse_database_url("/data/marian.db").is_err());
    }

    #[test]
    fn dotenv_lines_keep_the_value_after_the_first_equals() {
        assert_eq!(
            parse_dotenv_line("  export DATABASE_URL=postgres://marian:marian@127.0.0.1/marian  "),
            Some((
                "DATABASE_URL".to_string(),
                "postgres://marian:marian@127.0.0.1/marian".to_string()
            ))
        );
        assert_eq!(
            parse_dotenv_line("DISCORD_TOKEN=\"bot.token\""),
            Some(("DISCORD_TOKEN".to_string(), "bot.token".to_string()))
        );
        assert_eq!(parse_dotenv_line("# PORT=1"), None);
        assert_eq!(parse_dotenv_line("PORT="), None);
    }

    #[tokio::test]
    async fn migrations_wait_for_a_replica_already_running_them() {
        let mut conn = open_memory().await.unwrap();
        let schema: String = diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>(
            "current_schema()",
        ))
        .get_result(&mut conn)
        .await
        .unwrap();
        // Another replica, starting at the same moment, is migrating.
        conn.batch_execute(&format!("SELECT pg_advisory_lock({MIGRATION_LOCK})"))
            .await
            .unwrap();
        let url = database_url().unwrap();
        let mut starting = tokio::spawn(async move {
            let mut other = connect(&url).await.unwrap();
            set_search_path(&mut other, &schema).await.unwrap();
            migrate(other).await.map(drop)
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut starting)
                .await
                .is_err(),
            "migrations wait for the lock"
        );
        conn.batch_execute(&format!("SELECT pg_advisory_unlock({MIGRATION_LOCK})"))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), starting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn open_applies_the_migrations() {
        let mut conn = open_memory().await.unwrap();
        diesel::insert_into(schema::guilds::table)
            .values(&SeedGuild {
                id: 1,
                name: "Guild",
                timezone: "UTC",
            })
            .execute(&mut conn)
            .await
            .unwrap();
        let mut conn = migrate(conn).await.unwrap();
        let guilds = list_guilds(&mut conn).await.unwrap();
        assert_eq!(guilds.len(), 1);
        assert_eq!(guilds[0].name, "Guild");
        #[derive(QueryableByName)]
        struct VersionRow {
            #[diesel(sql_type = diesel::sql_types::Text)]
            version: String,
        }
        let versions = sql_query("SELECT version FROM __diesel_schema_migrations")
            .load::<VersionRow>(&mut conn)
            .await
            .unwrap();
        let mut versions: Vec<_> = versions.into_iter().map(|row| row.version).collect();
        versions.sort();
        assert_eq!(
            versions,
            vec![
                "20261015131400".to_string(),
                "20261015164600".to_string(),
                "20261015170700".to_string(),
                "20261017033000".to_string(),
                "20261017040000".to_string(),
                "20261017053000".to_string(),
                "20261017060000".to_string(),
                "20261017070000".to_string(),
                "20261017080000".to_string(),
                "20261017090000".to_string(),
                "20261017100000".to_string(),
                "20261017160000".to_string(),
                "20261017170000".to_string(),
                "20261018090000".to_string(),
                "20261018100000".to_string(),
                "20261018110000".to_string(),
                "20261019090000".to_string(),
                "20261019130000".to_string(),
                "20261019150000".to_string(),
                "20261019170000".to_string(),
                "20261021090000".to_string(),
                "20261024090000".to_string(),
                "20261024120000".to_string(),
                "20261026090000".to_string(),
                "20261026100000".to_string(),
                "20261026110000".to_string(),
                "20261102090000".to_string(),
                "20261109090000".to_string(),
                "20261110090000".to_string(),
                "20261111100000".to_string(),
                "20261114090000".to_string(),
                "20261115120000".to_string(),
                "20261115140000".to_string(),
                "20261115150000".to_string(),
                "20261115160000".to_string(),
                "20261115170000".to_string(),
                "20261115180000".to_string(),
                "20261116190000".to_string(),
                "20261121120000".to_string(),
                "20261123120000".to_string(),
                "20261123130000".to_string(),
                "20261125120000".to_string(),
                "20261220120000".to_string(),
                "20261221120000".to_string(),
                "20261229120000".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn a_discord_role_list_replaces_the_stored_roles() {
        let mut conn = open_memory().await.unwrap();
        conn.batch_execute(
            "
            INSERT INTO guilds (id, name, timezone) VALUES (1, 'Guild', 'UTC');
            INSERT INTO users (discord_id) VALUES ('nell');
            INSERT INTO memberships (id, user_id, guild_id, name, handle, color)
            SELECT 1, id, 1, 'Nell', 'nell', '#112233' FROM users WHERE discord_id = 'nell';
            INSERT INTO roles (id, guild_id, name, color, discord_id) VALUES
              (1, 1, 'Raiders', '#112233', '111'),
              (2, 1, 'Officers', '#112233', '222'),
              (3, 1, 'Local', '#112233', NULL);
            INSERT INTO membership_roles (membership_id, role_id) VALUES (1, 1), (1, 3);
            ",
        )
        .await
        .unwrap();
        replace_discord_roles(&mut conn, 1, 1, &["222".into()])
            .await
            .unwrap();
        let person = membership(&mut conn, 1).await.unwrap().unwrap();
        let roles = membership_role_ids(&mut conn, &person).await.unwrap();
        assert_eq!(roles, vec![2]);
        // A replacement running alongside writes the same row first.
        insert_membership_roles(&mut conn, 1, &[2]).await.unwrap();
        assert_eq!(
            membership_role_ids(&mut conn, &person).await.unwrap(),
            vec![2]
        );
        replace_discord_roles(&mut conn, 1, 1, &[]).await.unwrap();
        let person = membership(&mut conn, 1).await.unwrap().unwrap();
        assert!(
            membership_role_ids(&mut conn, &person)
                .await
                .unwrap()
                .is_empty()
        );
    }

    async fn two_servers() -> Connection {
        let mut conn = open_memory().await.unwrap();
        conn.batch_execute(
            "
            INSERT INTO guilds (id, name, timezone, discord_id) VALUES (1, 'One', 'UTC', '10'), (2, 'Two', 'UTC', '20');
            INSERT INTO users (discord_id) VALUES ('u1');
            INSERT INTO memberships (id, user_id, guild_id, name, handle, color, reminders_enabled, server_manager)
            SELECT 1, id, 1, 'Nell', 'nell', '#112233', true, false FROM users WHERE discord_id = 'u1'
            UNION ALL
            SELECT 2, id, 2, 'Nell', 'nell', '#112233', true, false FROM users WHERE discord_id = 'u1';
            ",
        )
        .await.unwrap();
        conn
    }

    #[tokio::test]
    async fn a_session_keeps_its_discord_grant() {
        let mut conn = two_servers().await;
        let grant = DiscordGrant {
            access: "access".into(),
            refresh: "refresh".into(),
            expires_at: Utc::now(),
        };
        insert_web_session(&mut conn, "t", "u1", "Nell", 1, 1, &[1], Some(&grant))
            .await
            .unwrap();
        let stored = web_session(&mut conn, "t")
            .await
            .unwrap()
            .unwrap()
            .grant
            .unwrap();
        assert_eq!(stored.access, "access");
        assert_eq!(stored.refresh, "refresh");

        set_session_grant(&mut conn, "t", None).await.unwrap();
        assert!(
            web_session(&mut conn, "t")
                .await
                .unwrap()
                .unwrap()
                .grant
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_new_event_mentions_its_channels_default_or_the_servers() {
        let mut conn = open_memory().await.unwrap();
        conn.batch_execute(
            "
            INSERT INTO guilds (id, name, timezone) VALUES (1, 'Guild', 'UTC');
            INSERT INTO channels (id, guild_id, name, kind, position) VALUES
              (1, 1, 'social', 'text', 0), (2, 1, 'raids', 'text', 1), (3, 1, 'quiet', 'text', 2);
            INSERT INTO roles (id, guild_id, name, color) VALUES
              (7, 1, 'Crew', '#888888'), (8, 1, 'Raiders', '#888888'), (9, 1, 'Gone', '#888888');
            ",
        )
        .await
        .unwrap();
        insert_default_settings(&mut conn, 1).await.unwrap();
        let nobody = Mention::default();
        assert_eq!(new_event_mention(&mut conn, 1, 1).await.unwrap(), nobody);

        let mut settings = settings(&mut conn, 1).await.unwrap();
        settings.mention = Mention {
            everyone: false,
            role_ids: vec![7, 9],
        };
        update_settings(&mut conn, &settings).await.unwrap();
        let raiders = Mention {
            everyone: false,
            role_ids: vec![8],
        };
        set_channel_mention(&mut conn, 2, Some(&raiders))
            .await
            .unwrap();
        set_channel_mention(&mut conn, 3, Some(&nobody))
            .await
            .unwrap();
        conn.batch_execute("UPDATE roles SET gone_at = now() WHERE id = 9")
            .await
            .unwrap();

        assert_eq!(
            new_event_mention(&mut conn, 1, 1).await.unwrap(),
            Mention {
                everyone: false,
                role_ids: vec![7],
            },
            "the server's, without the role Discord deleted"
        );
        assert_eq!(new_event_mention(&mut conn, 1, 2).await.unwrap(), raiders);
        assert_eq!(
            new_event_mention(&mut conn, 1, 3).await.unwrap(),
            nobody,
            "nobody, though the server mentions a role"
        );
        set_channel_mention(&mut conn, 3, None).await.unwrap();
        assert_eq!(
            new_event_mention(&mut conn, 1, 3).await.unwrap().role_ids,
            [7],
            "back to the server's"
        );
    }

    #[tokio::test]
    async fn replacing_servers_moves_off_one_the_member_left() {
        let mut conn = two_servers().await;
        insert_web_session(&mut conn, "t", "u1", "Nell", 1, 1, &[1], None)
            .await
            .unwrap();

        replace_session_guilds(&mut conn, "t", &[1, 2], (1, 1))
            .await
            .unwrap();
        let session = web_session(&mut conn, "t").await.unwrap().unwrap();
        assert_eq!(session.guilds, vec![1, 2]);
        assert_eq!(session.guild_id, 1);

        replace_session_guilds(&mut conn, "t", &[2], (2, 2))
            .await
            .unwrap();
        let session = web_session(&mut conn, "t").await.unwrap().unwrap();
        assert_eq!(session.guilds, vec![2]);
        assert_eq!((session.guild_id, session.membership_id), (2, 2));
    }

    #[tokio::test]
    async fn a_new_server_is_offered_to_sessions_without_it() {
        let mut conn = two_servers().await;
        insert_web_session(&mut conn, "a", "u1", "Nell", 1, 1, &[1], None)
            .await
            .unwrap();
        insert_web_session(&mut conn, "b", "u1", "Nell", 1, 1, &[1, 2], None)
            .await
            .unwrap();

        let waiting = sessions_without_guild(&mut conn, 2, None).await.unwrap();
        assert_eq!(waiting, vec![("a".into(), "u1".into(), "Nell".into())]);
        assert!(
            sessions_without_guild(&mut conn, 2, Some("u2"))
                .await
                .unwrap()
                .is_empty()
        );

        add_session_guild(&mut conn, "a", 2).await.unwrap();
        add_session_guild(&mut conn, "a", 2).await.unwrap();
        assert_eq!(
            web_session(&mut conn, "a").await.unwrap().unwrap().guilds,
            vec![1, 2]
        );
        assert!(
            sessions_without_guild(&mut conn, 2, None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn one_request_claims_a_sessions_server_check() {
        let mut conn = two_servers().await;
        insert_web_session(&mut conn, "t", "u1", "Nell", 1, 1, &[1], None)
            .await
            .unwrap();
        let stale = Utc::now() - chrono::Duration::minutes(5);
        conn.batch_execute(
            "UPDATE web_sessions SET guilds_checked_at = now() - interval '6 minutes'",
        )
        .await
        .unwrap();
        // A page's requests arrive together; only the first asks Discord.
        let mut claims = Vec::new();
        for _ in 0..5 {
            claims.push(
                claim_session_guilds_check(&mut conn, "t", stale)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(claims, [true, false, false, false, false]);
        assert!(
            !claim_session_guilds_check(&mut conn, "missing", stale)
                .await
                .unwrap()
        );
        // Five minutes on, the next request claims it again.
        let later = Utc::now() + chrono::Duration::seconds(1);
        assert!(
            claim_session_guilds_check(&mut conn, "t", later)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn leaving_a_server_takes_it_out_of_the_members_sessions() {
        let mut conn = two_servers().await;
        insert_web_session(&mut conn, "both", "u1", "Nell", 1, 1, &[1, 2], None)
            .await
            .unwrap();
        insert_web_session(&mut conn, "only", "u1", "Nell", 1, 1, &[1], None)
            .await
            .unwrap();

        drop_session_guild(&mut conn, "u1", 1).await.unwrap();
        let both = web_session(&mut conn, "both").await.unwrap().unwrap();
        assert_eq!(both.guilds, vec![2]);
        assert_eq!((both.guild_id, both.membership_id), (2, 2));
        assert!(web_session(&mut conn, "only").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_role_stored_twice_is_folded_into_one() {
        let conn = two_servers().await;
        // Back to before the migration that folds the duplicates.
        let (mut conn, ()) = with_harness(conn, |conn| {
            while conn.revert_last_migration(MIGRATIONS).unwrap().to_string() != "20261026110000" {}
        })
        .await
        .unwrap();
        conn.batch_execute(
            "
            INSERT INTO channels (id, guild_id, name, kind, position) VALUES (81, 1, 'raids', 'text', 1);
            INSERT INTO roles (id, guild_id, name, color, discord_id) VALUES
              (91, 1, 'Raider', '#112233', '700'), (92, 1, 'Raiders', '#112233', '700'), (93, 1, 'Healer', '#112233', '701');
            INSERT INTO membership_roles (membership_id, role_id) VALUES (1, 91), (1, 92), (2, 92);
            INSERT INTO permission_roles (guild_id, kind, role_id) VALUES (1, 'event', 92);
            INSERT INTO event_templates (id, guild_id, channel_id, title, duration_minutes, created_at, mention_role_ids, restrict_role_ids)
            VALUES (95, 1, 81, 'Raid', 60, now(), '{92,93,91}', '{93}');
            ",
        )
        .await.unwrap();
        let mut conn = migrate(conn).await.unwrap();

        let ids: Vec<i64> = schema::roles::table
            .order(schema::roles::id.asc())
            .select(schema::roles::id)
            .load(&mut conn)
            .await
            .unwrap();
        assert_eq!(ids, vec![91, 93]);
        let held: Vec<(i64, i64)> = schema::membership_roles::table
            .order(schema::membership_roles::membership_id.asc())
            .select((
                schema::membership_roles::membership_id,
                schema::membership_roles::role_id,
            ))
            .load(&mut conn)
            .await
            .unwrap();
        assert_eq!(held, vec![(1, 91), (2, 91)]);
        let granted: Vec<i64> = schema::permission_roles::table
            .select(schema::permission_roles::role_id)
            .load(&mut conn)
            .await
            .unwrap();
        assert_eq!(granted, vec![91]);
        let (mention, restrict): (Vec<i64>, Vec<i64>) = schema::event_templates::table
            .select((
                schema::event_templates::mention_role_ids,
                schema::event_templates::restrict_role_ids,
            ))
            .first(&mut conn)
            .await
            .unwrap();
        assert_eq!(mention, vec![91, 93]);
        assert_eq!(restrict, vec![93]);
    }

    #[tokio::test]
    async fn a_routine_runs_votes_move_into_its_poll_and_back() {
        let conn = two_servers().await;
        // Back to before routine polls were polls of their own.
        let (mut conn, ()) = with_harness(conn, |conn| {
            while conn.revert_last_migration(MIGRATIONS).unwrap().to_string() != "20261221120000" {}
        })
        .await
        .unwrap();
        conn.batch_execute(
            "
            INSERT INTO channels (id, guild_id, name, kind, position) VALUES (81, 1, 'raids', 'text', 1);
            INSERT INTO event_templates (id, guild_id, channel_id, title, duration_minutes, created_at)
              VALUES (95, 1, 81, 'Raid', 60, now());
            INSERT INTO routines (id, public_id, guild_id, template_id, prompt, start_minutes, poll_weekday,
              poll_minutes, lock_weekday, lock_minutes, days_json, created_by, created_at)
              VALUES (7, marian_uuid_v7(), 1, 95, '', 1140, 6, 600, 1, 1080, '{2,3}', 1, now());
            INSERT INTO routine_runs (id, routine_id, opens_at, locks_at, status, days_json, created_at) VALUES
              (70, 7, '2026-12-13T10:00:00Z', '2026-12-15T18:00:00Z', 'locked', '{2,3}', now()),
              (71, 7, '2026-12-20T10:00:00Z', '2026-12-22T18:00:00Z', 'open', '{4,2}', now());
            INSERT INTO routine_votes (run_id, choice, membership_id, created_at) VALUES
              (70, '3', 1, '2026-12-14T10:00:00Z'),
              (71, '4', 1, '2026-12-20T11:00:00Z'), (71, '2', 1, '2026-12-20T12:00:00Z'),
              (71, '4', 2, '2026-12-20T13:00:00Z'), (71, '6', 2, '2026-12-20T14:00:00Z');
            ",
        )
        .await
        .unwrap();
        let mut conn = migrate(conn).await.unwrap();

        type PollRow = (Option<i64>, String, i64, bool, DateTime<Utc>);
        let polls: Vec<PollRow> = schema::polls::table
            .order(schema::polls::routine_run_id.asc())
            .select((
                schema::polls::routine_run_id,
                schema::polls::title,
                schema::polls::channel_id,
                schema::polls::closed,
                schema::polls::closes_at,
            ))
            .load(&mut conn)
            .await
            .unwrap();
        let locks = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            polls,
            vec![
                (
                    Some(70),
                    "Raid".into(),
                    81,
                    true,
                    locks("2026-12-15T18:00:00Z")
                ),
                (
                    Some(71),
                    "Raid".into(),
                    81,
                    false,
                    locks("2026-12-22T18:00:00Z")
                ),
            ]
        );
        // Each run's days in its order, and each vote on its day; the vote for
        // a day off the poll is gone.
        let votes: Vec<(Option<i64>, Option<i16>, i64, i64)> = schema::poll_options::table
            .inner_join(schema::polls::table)
            .left_join(schema::poll_votes::table)
            .order((
                schema::polls::routine_run_id.asc(),
                schema::poll_options::position.asc(),
                schema::poll_votes::membership_id.asc(),
            ))
            .select((
                schema::polls::routine_run_id,
                schema::poll_options::weekday,
                schema::poll_options::position,
                schema::poll_votes::membership_id
                    .nullable()
                    .assume_not_null(),
            ))
            .filter(schema::poll_votes::membership_id.is_not_null())
            .load(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            votes,
            vec![
                (Some(70), Some(3), 1, 1),
                (Some(71), Some(4), 0, 1),
                (Some(71), Some(4), 0, 2),
                (Some(71), Some(2), 1, 1),
            ]
        );

        // A run's poll locks with its run.
        conn.batch_execute("UPDATE routine_runs SET status = 'approval' WHERE id = 71;")
            .await
            .unwrap();
        let closed: bool = schema::polls::table
            .filter(schema::polls::routine_run_id.eq(71))
            .select(schema::polls::closed)
            .first(&mut conn)
            .await
            .unwrap();
        assert!(closed);

        // And back down, the votes are the run's again.
        let (mut conn, ()) = with_harness(conn, |conn| {
            while conn.revert_last_migration(MIGRATIONS).unwrap().to_string() != "20261221120000" {}
        })
        .await
        .unwrap();
        #[derive(QueryableByName, Debug, PartialEq)]
        struct Back {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            run_id: i64,
            #[diesel(sql_type = diesel::sql_types::Text)]
            choice: String,
        }
        let back: Vec<Back> =
            sql_query("SELECT run_id, choice FROM routine_votes ORDER BY run_id, created_at")
                .load(&mut conn)
                .await
                .unwrap();
        let back: Vec<(i64, &str)> = back
            .iter()
            .map(|row| (row.run_id, row.choice.as_str()))
            .collect();
        assert_eq!(back, vec![(70, "3"), (71, "4"), (71, "2"), (71, "4")]);
    }
}
