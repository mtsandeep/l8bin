import { API_BASE, fetchWithTimeout, parseErrorMessage } from './client';
import type { DeployType, ProjectStatus } from './types';

export interface ServiceVolumeInfo {
  volume_name?: string;
  container_path: string;
}

export interface ServiceInfo {
  service_name: string;
  image: string;
  port: number | null;
  mapped_port?: number | null;
  is_public: boolean;
  status: ProjectStatus;
  container_id?: string | null;
  cmd?: string | null;
  cpu_percent?: number;
  memory_usage?: number;
  memory_limit_mb?: number | null;
  cpu_limit?: number;
  disk_gb?: number;
  data_gb?: number;
  ephemeral_gb?: number;
  volumes?: ServiceVolumeInfo[];
  /** All container ports this service exposes (compose projects), for route suggestions.
   *  Empty for single-image / scan-imported services — fall back to `port`. */
  ports?: number[];
}

export interface PortMismatch {
  routed_port: number;
  container_ports: number[];
}

export interface Project {
  id: string;
  name: string | null;
  description: string | null;
  is_background: boolean;
  is_staged: boolean;
  demo_mode: boolean;
  node_id: string | null;
  status: ProjectStatus;
  last_active_at: number | null;
  auto_stop_enabled: boolean;
  auto_stop_timeout_mins: number;
  auto_start_enabled: boolean;
  allow_raw_ports: boolean;
  custom_domain: string | null;
  service_count: number | null;
  service_summary: string | null;
  deploy_type: DeployType | null;
  created_at: number;
  updated_at: number;
  public_stats: ServiceInfo | null;
  port_mismatch?: PortMismatch | null;
  /** True when this project was created by adopting existing containers (scan/import). */
  imported?: boolean;
  /** Undo import is available: the services still run the exact containers that were adopted (no redeploy/restart/recreate since import). */
  undoable?: boolean;
}

export interface ProjectStats {
  project_id: string;
  status: ProjectStatus;
  last_active_at?: number | null;
  services: ServiceInfo[];
}

export interface ProjectSettings {
  name?: string;
  description?: string;
  custom_domain?: string;
  auto_stop_enabled?: boolean;
  auto_stop_timeout_mins?: number;
  auto_start_enabled?: boolean;
  allow_raw_ports?: boolean;
  cmd?: string;
  memory_limit_mb?: number | null;
  cpu_limit?: number | null;
  port?: number;
}

export interface DeployPayload {
  project_id: string;
  image: string;
  port?: number;
  is_background: boolean;
  name?: string;
  description?: string;
  grant_capabilities?: string[];
  node_id?: string | null;
  auto_stop_enabled?: boolean;
  auto_stop_timeout_mins?: number;
  auto_start_enabled?: boolean;
  cmd?: string;
  memory_limit_mb?: number | null;
  cpu_limit?: number | null;
  env?: Record<string, string>;
}

export async function fetchProjects(): Promise<Project[]> {
  const res = await fetchWithTimeout(`${API_BASE}/projects`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch projects');
  return res.json();
}

export async function createProject(id: string): Promise<Project> {
  const res = await fetch(`${API_BASE}/projects`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ id }),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to create project');
  }
  return res.json();
}

export async function fetchAllStats(): Promise<ProjectStats[]> {
  const res = await fetchWithTimeout(`${API_BASE}/projects/stats`, { credentials: 'include', cache: 'no-store' });
  if (!res.ok) throw new Error('Failed to fetch stats');
  const data = await res.json();
  return data.stats;
}

export async function deployProject(payload: DeployPayload): Promise<void> {
  const res = await fetch(`${API_BASE}/deploy`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
    },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Deploy failed'));
  }
}

export async function updateProjectSettings(projectId: string, settings: ProjectSettings): Promise<void> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/settings`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(settings),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to update project settings'));
  }
}

export async function redeployProject(
  projectId: string,
  image: string,
  port: number | undefined,
  isBackground: boolean,
  cmd?: string | null,
  memoryLimitMb?: number | null,
  cpuLimit?: number | null,
  forcePull?: boolean,
): Promise<string[] | undefined> {
  const res = await fetch(`${API_BASE}/deploy`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({
      project_id: projectId,
      image,
      port,
      is_background: isBackground,
      cmd: cmd ?? undefined,
      memory_limit_mb: memoryLimitMb ?? undefined,
      cpu_limit: cpuLimit ?? undefined,
      force_pull: forcePull || undefined,
    }),
  });
  if (!res.ok) {
    const text = await res.text();
    let msg = text || 'Redeploy failed';
    try {
      const json = JSON.parse(text);
      if (json.error) msg = json.error;
    } catch {}
    throw new Error(msg);
  }
  return undefined;
}

export async function recreateProject(projectId: string, services?: string[], pullImages?: boolean): Promise<string[]> {
  const hasBody = services || pullImages;
  const res = await fetch(`${API_BASE}/projects/${projectId}/recreate`, {
    method: 'POST',
    headers: hasBody ? { 'Content-Type': 'application/json' } : undefined,
    credentials: 'include',
    body: hasBody ? JSON.stringify({ services, pull_images: pullImages || undefined }) : undefined,
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Restart failed'));
  }
  const data = await res.json();
  return data.warnings ?? [];
}

export async function stopProject(projectId: string): Promise<string[] | undefined> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/stop`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Stop failed'));
  }
  return undefined;
}

export async function startProject(projectId: string): Promise<string[] | undefined> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/start`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Start failed'));
  }
  return undefined;
}

export interface MigrateResponse {
  project_id: string;
  message: string;
  status: string;
  warnings?: string[];
}

export async function migrateProject(
  projectId: string,
  targetNodeId: string,
  migrateVolumes: boolean,
): Promise<MigrateResponse> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/migrate`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ target_node_id: targetNodeId, migrate_volumes: migrateVolumes }),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Migration failed');
  }
  return res.json();
}

export interface DuplicateResponse {
  project_id: string;
  status: string;
  warnings: string[];
}

export async function duplicateProject(
  projectId: string,
  payload: {
    new_id?: string;
    name?: string;
    target_node_id?: string;
    copy_volumes: boolean;
    include_env: boolean;
    start_after: boolean;
  },
): Promise<DuplicateResponse> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/duplicate`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Duplication failed');
  }
  return res.json();
}

export async function startService(projectId: string, serviceName: string): Promise<void> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/services/${encodeURIComponent(serviceName)}/start`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Start service failed'));
  }
}

export async function stopService(projectId: string, serviceName: string): Promise<void> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/services/${encodeURIComponent(serviceName)}/stop`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Stop service failed'));
  }
}

export async function restartService(projectId: string, serviceName: string): Promise<void> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/services/${encodeURIComponent(serviceName)}/restart`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Restart service failed'));
  }
}

export async function updateServiceSettings(
  projectId: string,
  serviceName: string,
  settings: { memory_limit_mb?: number | null; cpu_limit?: number | null },
): Promise<void> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/services/${encodeURIComponent(serviceName)}/settings`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(settings),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to update service settings'));
  }
}

/** Delete a project. `volumes` is an explicit allow-list (a subset of the
 * project's scoped and adopted volumes); omitted = the API default
 * (project-scoped volumes only, adopted import volumes kept). */
export async function deleteProject(projectId: string, volumes?: string[]): Promise<string[] | undefined> {
  const res = await fetch(`${API_BASE}/projects/${projectId}`, {
    method: 'DELETE',
    credentials: 'include',
    headers: volumes ? { 'Content-Type': 'application/json' } : undefined,
    body: volumes ? JSON.stringify({ volumes }) : undefined,
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Delete failed'));
  }
  return undefined;
}

export interface LogsResponse {
  project_id: string;
  service_name: string | null;
  lines: string[];
}

export async function fetchLogs(projectId: string, tail = 100, service?: string): Promise<LogsResponse> {
  const params = new URLSearchParams({ tail: String(tail) });
  if (service) params.set('service', service);
  const res = await fetchWithTimeout(`${API_BASE}/projects/${projectId}/logs?${params}`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch logs');
  return res.json();
}

export async function fetchDeployLogs(projectId: string): Promise<{ project_id: string; lines: string[] }> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/deploy-logs`, {
    credentials: 'include',
    cache: 'no-store',
  });
  if (!res.ok) throw new Error('Failed to fetch deploy logs');
  return res.json();
}

// ── Runtime env (write-only values) ───────────────────────────────────────────

export interface EnvVarInfo {
  key: string;
  masked: string;
}

export interface ProjectEnv {
  project_id: string;
  vars: EnvVarInfo[];
  pending_apply: boolean;
}

export async function fetchProjectEnv(projectId: string): Promise<ProjectEnv> {
  const res = await fetch(`/projects/${projectId}/env`, { credentials: 'include' });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to load env');
  }
  return res.json();
}

export interface ProjectCompose {
  project_id: string;
  filename: string;
  compose_path: string;
  content: string;
  redacted: boolean;
}

export async function fetchProjectCompose(projectId: string): Promise<ProjectCompose> {
  const res = await fetch(`/projects/${projectId}/compose`, { credentials: 'include' });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to load compose file');
  }
  return res.json();
}

export async function updateProjectEnv(
  projectId: string,
  payload: { env: Record<string, string>; delete?: string[]; mode?: 'merge' | 'replace' },
): Promise<ProjectEnv> {
  const res = await fetch(`/projects/${projectId}/env`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to update env');
  }
  return res.json();
}
