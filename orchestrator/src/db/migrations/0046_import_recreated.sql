-- Import history: how many services were stopped + recreated at import
-- (recreate-consent, e.g. Docker socket mounts). Groups with recreated
-- services cannot be undone — their original containers no longer exist.
ALTER TABLE import_history ADD COLUMN recreated_services INTEGER NOT NULL DEFAULT 0;
