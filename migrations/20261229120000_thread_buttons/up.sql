-- Discord shows the post a thread was started from greyed out inside the
-- thread, buttons and all, so the thread gets a message of its own with the
-- same buttons. This is that message, empty until it's posted.
ALTER TABLE threads ADD COLUMN buttons_message_id TEXT;
