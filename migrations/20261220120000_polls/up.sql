-- A poll: a question with options people vote on by button in Discord or on
-- the website, until it closes at its time or someone closes it.
CREATE TABLE polls (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  public_id UUID NOT NULL UNIQUE,
  guild_id BIGINT NOT NULL REFERENCES guilds (id) ON DELETE CASCADE,
  channel_id BIGINT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
  title TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  closes_at TIMESTAMPTZ NOT NULL,
  closed BOOLEAN NOT NULL DEFAULT FALSE,
  -- Whether someone may vote for more than one option.
  multiple BOOLEAN NOT NULL DEFAULT TRUE,
  mention_everyone BOOLEAN NOT NULL DEFAULT FALSE,
  mention_role_ids BIGINT[] NOT NULL DEFAULT '{}',
  -- Who may vote, as an event's signups are limited; none means anyone.
  restrict_role_ids BIGINT[] NOT NULL DEFAULT '{}',
  discord_message_id TEXT,
  created_by BIGINT REFERENCES memberships (id) ON DELETE SET NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX polls_guild ON polls (guild_id, closed, closes_at);

CREATE TABLE poll_options (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  public_id UUID NOT NULL UNIQUE,
  poll_id BIGINT NOT NULL REFERENCES polls (id) ON DELETE CASCADE,
  label TEXT NOT NULL,
  position BIGINT NOT NULL
);
CREATE INDEX poll_options_poll ON poll_options (poll_id, position);

CREATE TABLE poll_votes (
  option_id BIGINT NOT NULL REFERENCES poll_options (id) ON DELETE CASCADE,
  membership_id BIGINT NOT NULL REFERENCES memberships (id) ON DELETE CASCADE,
  poll_id BIGINT NOT NULL REFERENCES polls (id) ON DELETE CASCADE,
  created_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (option_id, membership_id)
);
CREATE INDEX poll_votes_poll ON poll_votes (poll_id, membership_id);

-- A poll closes at its time: one task each while it's open.
ALTER TABLE tasks DROP CONSTRAINT tasks_kind_check;
ALTER TABLE tasks ADD CONSTRAINT tasks_kind_check CHECK (kind IN ('post', 'remind', 'close_signups', 'archive', 'routine', 'digest', 'fill_series', 'google_sync', 'close_poll'));
ALTER TABLE task_marks DROP CONSTRAINT task_marks_kind_check;
ALTER TABLE task_marks ADD CONSTRAINT task_marks_kind_check CHECK (kind IN ('event', 'routine', 'guild', 'fill', 'google', 'member', 'channel', 'people', 'poll'));

CREATE TRIGGER polls_tasks AFTER INSERT OR DELETE ON polls
  FOR EACH ROW EXECUTE FUNCTION mark_row('poll', 'id');
CREATE TRIGGER polls_tasks_update AFTER UPDATE ON polls
  FOR EACH ROW WHEN ((OLD.closes_at, OLD.closed) IS DISTINCT FROM (NEW.closes_at, NEW.closed))
  EXECUTE FUNCTION mark_row('poll', 'id');
