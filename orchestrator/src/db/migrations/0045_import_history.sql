-- Import history: one row per project adopted from existing containers.
-- Survives undo and project deletion (no FK) so the import screen can show
-- what was adopted, when, and whether undo is still available.
CREATE TABLE import_history (
    project_id  TEXT PRIMARY KEY,
    node_id     TEXT NOT NULL,
    imported_at INTEGER NOT NULL,
    undone_at   INTEGER
);
