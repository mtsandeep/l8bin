-- Backup capability on deploy tokens and agent backup runner readiness.
ALTER TABLE deploy_tokens ADD COLUMN backup INTEGER NOT NULL DEFAULT 0;
ALTER TABLE nodes ADD COLUMN backup_capable INTEGER NOT NULL DEFAULT 0;

UPDATE nodes SET backup_capable = 1 WHERE id = 'local';
