-- Migrations run at startup, when no import can be in flight, so any
-- `importing` row is a leftover from a failed import. `degraded` is the
-- recoverable state — undo and start both accept it, and the node stats
-- sync re-derives the truth from live containers.
UPDATE projects SET status = 'degraded' WHERE status = 'importing';
