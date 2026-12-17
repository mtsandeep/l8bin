-- Ordered layer diffIDs per image, and the cached union of layer diffIDs on a node.
CREATE TABLE IF NOT EXISTS image_layers (
    image_id   TEXT PRIMARY KEY,   -- sha256:<config digest>
    layers     TEXT NOT NULL,      -- JSON array of diffIDs, bottom → top
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS node_layers (
    node_id      TEXT PRIMARY KEY,
    layers       TEXT NOT NULL,    -- JSON array of diffIDs
    refreshed_at INTEGER NOT NULL  -- unix seconds
);
