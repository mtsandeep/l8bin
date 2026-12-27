import { API_BASE } from './client';

// ── Export bundles ────────────────────────────────────────────────────────────

export interface ExportJobInfo {
  id: string;
  project_id: string;
  status: 'running' | 'completed' | 'failed';
  error?: string | null;
  artifact?: string | null;
  directory?: string | null;
  size_bytes?: number | null;
  created_at: number;
  finished_at?: number | null;
}

export interface ExportSummary {
  file: string;
  kind?: 'tar' | 'dir';
  size_bytes: number;
  created_at: number;
}

export async function exportProject(
  projectId: string,
  options: { include_env: boolean; include_volumes: boolean; include_images?: boolean },
): Promise<{ job_id: string; project_id: string; status: string }> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/export`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(options),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Export failed');
  }
  return res.json();
}

export async function getExportJob(jobId: string): Promise<ExportJobInfo> {
  const res = await fetch(`${API_BASE}/exports/jobs/${encodeURIComponent(jobId)}`, {
    credentials: 'include',
  });
  if (!res.ok) throw new Error('Export job not found');
  return res.json();
}

export async function listExports(): Promise<{ exports: ExportSummary[]; folder_path: string | null }> {
  const res = await fetch(`${API_BASE}/exports`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to list exports');
  const data = await res.json();
  return { exports: data.exports ?? [], folder_path: data.folder_path ?? null };
}

export async function deleteExport(file: string): Promise<void> {
  const res = await fetch(`${API_BASE}/exports/${encodeURIComponent(file)}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) throw new Error('Failed to delete export');
}

// Download an export bundle in the browser — fetched as a blob (auth cookies
// apply) and saved via a temporary anchor click.
// Native browser download — the server sets Content-Disposition and streams,
// so the save dialog appears immediately instead of buffering the file first.
export async function downloadExport(file: string): Promise<void> {
  const a = document.createElement('a');
  a.href = `${API_BASE}/exports/${encodeURIComponent(file)}`;
  a.download = file;
  document.body.appendChild(a);
  a.click();
  a.remove();
}

// ── Import bundles ────────────────────────────────────────────────────────────

export interface ImportArchiveSummary {
  file: string;
  size_bytes: number;
  created_at: number;
  project_id?: string | null;
  project_name?: string | null;
  architecture?: string | null;
}

export async function listImportArchives(): Promise<{
  archives: ImportArchiveSummary[];
  folder_path: string | null;
}> {
  const res = await fetch(`${API_BASE}/imports`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to list import bundles');
  const data = await res.json();
  return { archives: data.archives ?? [], folder_path: data.folder_path ?? null };
}

export async function uploadImportArchive(file: File): Promise<{ file: string }> {
  const res = await fetch(`${API_BASE}/imports/upload?name=${encodeURIComponent(file.name)}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/octet-stream' },
    credentials: 'include',
    body: file,
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Upload failed');
  }
  return res.json();
}

export async function deleteImportArchive(file: string): Promise<void> {
  const res = await fetch(`${API_BASE}/imports/${encodeURIComponent(file)}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) throw new Error('Failed to delete bundle');
}

export async function importBundle(payload: {
  file: string;
  new_id?: string;
  name?: string;
  description?: string;
  target_node_id: string;
  include_env: boolean;
  include_volumes: boolean;
  start_after_import: boolean;
  delete_after_import: boolean;
}): Promise<{ project_id: string; status: string; warnings: string[] }> {
  const res = await fetch(`${API_BASE}/imports`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Import failed');
  }
  return res.json();
}

export async function restoreExistingProject(
  projectId: string,
  payload: {
    file: string;
    include_files: boolean;
    include_env: boolean;
    include_volumes: boolean;
    include_images: boolean;
    include_config?: boolean;
    start_after: boolean;
    delete_after_restore: boolean;
    allow_project_mismatch?: boolean;
  },
): Promise<{ project_id: string; status: string; warnings: string[] }> {
  const res = await fetch(`${API_BASE}/project-backup/projects/${encodeURIComponent(projectId)}/restore`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Restore failed');
  }
  return res.json();
}
