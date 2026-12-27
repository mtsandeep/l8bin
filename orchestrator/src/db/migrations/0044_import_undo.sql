-- Undo support for imported containers: the original Docker container name
-- and id recorded at scan/import time, so an import can be reverted by
-- renaming back. NULL for services that were not adopted from an existing
-- container. Undo is only offered while `container_id` still equals
-- `imported_container_id` — a redeploy recreates containers and forfeits undo.
ALTER TABLE project_services ADD COLUMN imported_original_name TEXT;
ALTER TABLE project_services ADD COLUMN imported_container_id TEXT;
