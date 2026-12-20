-- A routine's weekly poll is a poll of its own: each run has one, its options
-- the run's days and its votes the run's votes. The run still says when the
-- poll opens and locks, and posts it; the poll keeps the days and the votes.
ALTER TABLE polls ADD COLUMN routine_run_id BIGINT UNIQUE REFERENCES routine_runs (id) ON DELETE CASCADE;
-- The weekday a routine poll's option stands for, 0 for Monday.
ALTER TABLE poll_options ADD COLUMN weekday SMALLINT;
ALTER TABLE poll_options ADD CONSTRAINT poll_options_weekday_check CHECK (weekday BETWEEN 0 AND 6);
CREATE UNIQUE INDEX poll_options_weekday ON poll_options (poll_id, weekday);

INSERT INTO polls (public_id, guild_id, channel_id, title, closes_at, closed, multiple, created_by, created_at, routine_run_id)
SELECT marian_uuid_v7(), r.guild_id, t.channel_id, t.title, rr.locks_at,
       rr.status NOT IN ('scheduled', 'open'), TRUE, r.created_by, rr.created_at, rr.id
FROM routine_runs rr
JOIN routines r ON r.id = rr.routine_id
JOIN event_templates t ON t.id = r.template_id;

INSERT INTO poll_options (public_id, poll_id, label, position, weekday)
SELECT marian_uuid_v7(), p.id,
       (ARRAY['Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', 'Sunday'])[d.day + 1],
       d.position - 1, d.day
FROM routine_runs rr
JOIN polls p ON p.routine_run_id = rr.id
CROSS JOIN LATERAL (SELECT DISTINCT ON (day) day, position
                    FROM unnest(rr.days_json) WITH ORDINALITY AS u(day, position)
                    WHERE day BETWEEN 0 AND 6
                    ORDER BY day, position) d;

-- A vote for a day no longer on the poll had already gone with it.
INSERT INTO poll_votes (option_id, membership_id, poll_id, created_at)
SELECT o.id, v.membership_id, p.id, v.created_at
FROM routine_votes v
JOIN polls p ON p.routine_run_id = v.run_id
JOIN poll_options o ON o.poll_id = p.id AND o.weekday::text = v.choice
ON CONFLICT DO NOTHING;

DROP TABLE routine_votes;
ALTER TABLE routine_runs DROP COLUMN days_json;

-- A routine's poll is open and locks as its run does.
CREATE FUNCTION routine_poll_follows_run() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  UPDATE polls
  SET closes_at = NEW.locks_at, closed = NEW.status NOT IN ('scheduled', 'open')
  WHERE routine_run_id = NEW.id;
  RETURN NULL;
END $$;
CREATE TRIGGER routine_runs_poll AFTER UPDATE OF status, locks_at ON routine_runs
  FOR EACH ROW EXECUTE FUNCTION routine_poll_follows_run();
