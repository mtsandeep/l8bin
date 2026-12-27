import { API_BASE, parseErrorMessage } from './client';

export interface BackupS3Status {
  configured: boolean;
  endpoint: string | null;
  bucket: string | null;
  prefix: string | null;
}

export interface BackupReplicaInfo {
  /** Earliest restorable moment (RFC 3339). */
  coverage_start: string | null;
  file_count: number;
  size_bytes: number;
  last_write: string | null;
}

export interface BackupPoint {
  id: number;
  name: string;
  timestamp: string;
  size_bytes: number;
  available: boolean;
}

export interface DailySnapshot {
  date: string;
  timestamp: string;
  size_bytes: number;
}

export interface BackupStatus {
  enabled: boolean;
  available: boolean;
  sidecar_installed: boolean;
  sidecar_running: boolean;
  last_sync: string | null;
  db_size_bytes: number | null;
  replica: BackupReplicaInfo | null;
  coverage_start: string | null;
  dailies: DailySnapshot[];
  points: BackupPoint[];
  /** When the kept pre-restore database was last live (RFC 3339) — null = no undo. */
  revertible_to: string | null;
  destination_health: {
    ok: boolean;
    checked_at: string;
    failing_since: string | null;
    detail: string | null;
  } | null;
  s3: BackupS3Status;
}

export interface BackupActionResponse {
  status: BackupStatus;
  restarting?: boolean;
}

export interface BackupS3Config {
  endpoint: string;
  bucket: string;
  prefix?: string;
  access_key_id: string;
  secret_access_key: string;
}

export async function fetchBackupStatus(): Promise<BackupStatus> {
  const res = await fetch(`${API_BASE}/backup/status`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch backup status');
  return res.json();
}

async function backupAction(path: string, method: string, body?: unknown): Promise<BackupActionResponse> {
  const res = await fetch(`${API_BASE}${path}`, {
    method,
    headers: body !== undefined ? { 'Content-Type': 'application/json' } : undefined,
    credentials: 'include',
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Backup operation failed'));
  }
  return res.json();
}

export function enableBackup(): Promise<BackupActionResponse> {
  return backupAction('/backup/enable', 'POST');
}

export function disableBackup(): Promise<BackupActionResponse> {
  return backupAction('/backup/disable', 'POST');
}

export function addBackupS3(
  config: BackupS3Config,
  confirmExisting = false,
): Promise<BackupActionResponse & { existing_files?: boolean }> {
  return backupAction('/backup/s3', 'POST', { ...config, confirm_existing: confirmExisting });
}

export function removeBackupS3(): Promise<BackupActionResponse> {
  return backupAction('/backup/s3', 'DELETE');
}

export function createBackupPoint(name: string): Promise<BackupActionResponse> {
  return backupAction('/backup/points', 'POST', { name });
}

export function deleteBackupPoint(id: number): Promise<BackupActionResponse> {
  return backupAction(`/backup/points/${id}`, 'DELETE');
}

export function restoreBackup(timestamp?: string): Promise<BackupActionResponse> {
  return backupAction('/backup/restore', 'POST', { timestamp: timestamp || null });
}

/** Restore a local daily snapshot by date (YYYY-MM-DD) — bypasses R2/S3. */
export function restoreBackupLocal(date: string): Promise<BackupActionResponse> {
  return backupAction('/backup/restore-local', 'POST', { date });
}

/** Restore a named point from its local snapshot file. */
export function restoreBackupPoint(pointId: number): Promise<BackupActionResponse> {
  return backupAction('/backup/restore-point', 'POST', { point_id: pointId });
}

/** Undo the last applied restore (stages litebin.db.pre-restore back in). */
export function revertBackupRestore(): Promise<BackupActionResponse> {
  return backupAction('/backup/revert-restore', 'POST');
}
