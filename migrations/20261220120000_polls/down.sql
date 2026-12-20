DROP TABLE poll_votes;
DROP TABLE poll_options;
DROP TABLE polls;
DELETE FROM tasks WHERE kind = 'close_poll';
DELETE FROM task_marks WHERE kind = 'poll';
ALTER TABLE tasks DROP CONSTRAINT tasks_kind_check;
ALTER TABLE tasks ADD CONSTRAINT tasks_kind_check CHECK (kind IN ('post', 'remind', 'close_signups', 'archive', 'routine', 'digest', 'fill_series', 'google_sync'));
ALTER TABLE task_marks DROP CONSTRAINT task_marks_kind_check;
ALTER TABLE task_marks ADD CONSTRAINT task_marks_kind_check CHECK (kind IN ('event', 'routine', 'guild', 'fill', 'google', 'member', 'channel', 'people'));
