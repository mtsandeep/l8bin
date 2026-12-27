const API_BASE = '';

/** fetch with a hard timeout so a hung request can't stall a polling loop. */
async function fetchWithTimeout(url: string, init: RequestInit = {}, timeoutMs = 10_000): Promise<Response> {
  return fetch(url, { ...init, signal: AbortSignal.timeout(timeoutMs) });
}

// ── Shared Types ──────────────────────────────────────────────────────────────

export const ProjectStatus = {
  Pending: 'pending',
  Running: 'running',
  Stopped: 'stopped',
  Starting: 'starting',
  Deploying: 'deploying',
  Importing: 'importing',
  Stopping: 'stopping',
  Migrating: 'migrating',
  Exporting: 'exporting',
  Error: 'error',
  Degraded: 'degraded',
  Unconfigured: 'unconfigured',
  Waking: 'waking',
  Completed: 'completed',
} as const;
export type ProjectStatus = (typeof ProjectStatus)[keyof typeof ProjectStatus];

export const NodeStatus = {
  Online: 'online',
  Offline: 'offline',
  PendingSetup: 'pending_setup',
  Decommissioned: 'decommissioned',
} as const;
export type NodeStatus = (typeof NodeStatus)[keyof typeof NodeStatus];

export const DeployType = { Image: 'image', Compose: 'compose' } as const;
export type DeployType = (typeof DeployType)[keyof typeof DeployType];

export const RoutingMode = { MasterProxy: 'master_proxy', CloudflareDns: 'cloudflare_dns' } as const;
export type RoutingMode = (typeof RoutingMode)[keyof typeof RoutingMode];

export const RouteType = { Path: 'path', Alias: 'alias' } as const;
export type RouteType = (typeof RouteType)[keyof typeof RouteType];

function parseErrorMessage(text: string, fallback: string): string {
  try {
    const json = JSON.parse(text);
    if (json.error) return json.error;
  } catch {}
  return text || fallback;
}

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
  /** Adopted from existing containers via scan/import; undo-import available. */
  imported?: boolean;
}

export interface ProjectStats {
  project_id: string;
  status: ProjectStatus;
  last_active_at?: number | null;
  services: ServiceInfo[];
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

export interface GlobalSettings {
  default_memory_limit_mb: number;
  default_cpu_limit: number;
  projects_dir: string;
  domain: string;
  dns_target: string;
  routing_mode: RoutingMode;
  cloudflare_api_token: string;
  cloudflare_zone_id: string;
  dashboard_subdomain: string;
  poke_subdomain: string;
  tryout?: boolean;
  previous_domain?: string | null;
  previous_domain_retire_at?: number | null;
  public_ip?: string;
}

export interface PreflightCheck {
  id: string;
  status: 'ok' | 'warn' | 'error' | 'skipped';
  detail?: string;
}

export interface DnsPlanPreview {
  created: string[];
  repointed: string[];
  conflicts: string[];
  unchanged: string[];
  skipped: string[];
}

export interface DomainPreflightResult {
  ok: boolean;
  domain: string;
  errors: string[];
  warnings: string[];
  checks: PreflightCheck[];
  detected_public_ip?: string | null;
  sslip: boolean;
  plan?: DnsPlanPreview | null;
}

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

export type DomainJobStatus = 'pending' | 'running' | 'failed' | 'completed';
export type DomainStepStatus = 'pending' | 'running' | 'done' | 'failed' | 'skipped';

export interface DomainJobStep {
  id: string;
  label: string;
  status: DomainStepStatus;
  error?: string;
}

export interface DomainJob {
  id: string;
  status: DomainJobStatus;
  domain: string;
  old_domain: string;
  steps: DomainJobStep[];
  error?: string;
  resume_from: number;
  dashboard_url: string;
}

export async function fetchGlobalSettings(): Promise<GlobalSettings> {
  const res = await fetch(`${API_BASE}/settings`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch settings');
  return res.json();
}

export interface SplitDnsStatus {
  enabled: boolean;
  healthy: boolean;
  bind_ip: string;
  zone_sha256?: string | null;
  error?: string | null;
}

export async function fetchSplitDns(): Promise<SplitDnsStatus> {
  const res = await fetch(`${API_BASE}/settings/split-dns`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch split DNS status');
  return res.json();
}

export async function updateSplitDns(enabled: boolean): Promise<SplitDnsStatus> {
  const res = await fetch(`${API_BASE}/settings/split-dns`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ enabled }),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to update split DNS'));
  }
  return res.json();
}

export async function updateGlobalSettings(patch: Partial<GlobalSettings>): Promise<GlobalSettings> {
  const res = await fetch(`${API_BASE}/settings`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(patch),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to update settings'));
  }
  return res.json();
}

export async function domainPreflight(
  domain: string,
  options: { routing_mode?: string; cloudflare_api_token?: string; cloudflare_zone_id?: string } = {},
): Promise<DomainPreflightResult> {
  const res = await fetch(`${API_BASE}/settings/domain/preflight`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ domain, ...options }),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Domain preflight failed'));
  }
  return res.json();
}

export interface DomainApplyOptions {
  routing_mode?: string;
  cloudflare_api_token?: string;
  cloudflare_zone_id?: string;
}

export async function domainApply(
  domain: string,
  acknowledgeDns: boolean,
  options: DomainApplyOptions = {},
): Promise<{ job_id: string }> {
  const res = await fetch(`${API_BASE}/settings/domain/apply`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ domain, acknowledge_dns: acknowledgeDns, ...options }),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to start domain change'));
  }
  return res.json();
}

export async function fetchActiveDomainJob(): Promise<DomainJob | null> {
  const res = await fetch(`${API_BASE}/settings/domain/jobs/active`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch active domain job');
  const data = await res.json();
  return data.job ?? null;
}

export async function fetchDomainJob(jobId: string): Promise<DomainJob> {
  const res = await fetch(`${API_BASE}/settings/domain/jobs/${jobId}`, { credentials: 'include' });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to fetch domain job'));
  }
  return res.json();
}

export async function retryDomainJob(jobId: string): Promise<{ job_id: string }> {
  const res = await fetch(`${API_BASE}/settings/domain/jobs/${jobId}/retry`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to retry domain job'));
  }
  return res.json();
}

export async function sslipDomainPreview(): Promise<{ domain: string | null }> {
  const res = await fetch(`${API_BASE}/settings/domain/sslip`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to compute sslip domain');
  return res.json();
}

export async function validateCloudflare(body: {
  cloudflare_api_token?: string;
  cloudflare_zone_id?: string;
}): Promise<{ ok: boolean; zone_name?: string | null; errors: string[] }> {
  const res = await fetch(`${API_BASE}/settings/cloudflare/validate`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Validation failed'));
  }
  return res.json();
}

export async function retirePreviousDomain(): Promise<{ retired: boolean }> {
  const res = await fetch(`${API_BASE}/settings/domain/retire-previous`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to retire previous domain'));
  }
  return res.json();
}
export async function cleanupDnsRecords(): Promise<{ deleted_count: number }> {
  const res = await fetch(`${API_BASE}/settings/cleanup-dns`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to cleanup DNS records'));
  }
  return res.json();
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

export interface BackupS3Config {
  endpoint: string;
  bucket: string;
  prefix?: string;
  access_key_id: string;
  secret_access_key: string;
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

export async function syncDnsRecords(force = false): Promise<{
  created: number;
  deleted: number;
  repointed: number;
  unchanged: number;
  errors: number;
  skipped: number;
  conflicts: { name: string; current_ip: string; desired_ip: string }[];
}> {
  const res = await fetch(`${API_BASE}/settings/sync-dns`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ force }),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to sync DNS records'));
  }
  return res.json();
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

// ── Demo mode ────────────────────────────────────────────────────────────────

export interface DemoConfig {
  mode: 'shared' | 'session';
  max_instances: number;
  session_ttl_minutes: number;
  prewarm: number;
  reset_interval_minutes: number | null;
  banner_text: string;
  bar_enabled: boolean;
  last_reset_at: number | null;
  baseline_captured_at: number | null;
  edit_instance_id: string | null;
  shared_instance_id: string | null;
}

export interface DemoState {
  enabled: boolean;
  config?: DemoConfig;
  baseline_captured?: boolean;
  active_sessions?: number;
  instances?: number;
}

async function demoFetch<T>(
  projectId: string,
  path: string,
  init?: RequestInit,
  fallback: string = 'Demo request failed',
): Promise<T> {
  const res = await fetch(`${API_BASE}/projects/${projectId}${path}`, {
    credentials: 'include',
    ...init,
    headers: { 'Content-Type': 'application/json', ...(init?.headers ?? {}) },
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, fallback));
  }
  return res.json() as Promise<T>;
}

export function getDemoState(projectId: string): Promise<DemoState> {
  return demoFetch<DemoState>(projectId, '/demo', undefined, 'Failed to load demo state');
}

export function putDemoConfig(projectId: string, body: Record<string, unknown>): Promise<DemoState> {
  return demoFetch<DemoState>(
    projectId,
    '/demo',
    { method: 'PUT', body: JSON.stringify(body) },
    'Failed to update demo settings',
  );
}

export function resetDemo(projectId: string): Promise<unknown> {
  return demoFetch(projectId, '/demo/reset', { method: 'POST' }, 'Failed to reset demo');
}

export function captureDemoBaseline(projectId: string): Promise<unknown> {
  return demoFetch(projectId, '/demo/baseline', { method: 'POST' }, 'Failed to capture demo baseline');
}

export function removeDemoBaseline(projectId: string): Promise<unknown> {
  return demoFetch(projectId, '/demo/baseline', { method: 'DELETE' }, 'Failed to remove demo baseline');
}

export interface DemoSession {
  id: string;
  instance_project_id: string;
  created_at: number;
  expires_at: number;
  last_seen_at: number;
  status: string;
  instance_status: string | null;
  /** In-memory visitor details — null after an orchestrator restart. */
  ip: string | null;
  user_agent: string | null;
  browser: string | null;
  os: string | null;
  device: string | null;
  bot: boolean | null;
  referer: string | null;
  landing: string | null;
  hits: number | null;
  pages: { path: string; hits: number }[] | null;
}

export interface DemoLongLived {
  id: string;
  kind: 'edit' | 'shared';
  status: string | null;
}

export interface DemoPoolInstance {
  id: string;
  status: string;
  created_at: number;
}

export interface DemoSharedIp {
  ip: string;
  hits: number;
  first_seen: number;
  last_seen: number;
  user_agent?: string | null;
  browser?: string | null;
  os?: string | null;
  device?: string | null;
  bot?: boolean | null;
  referer?: string | null;
  landing?: string | null;
  pages?: { path: string; hits: number }[] | null;
}

export interface DemoSharedTraffic {
  unique_ips: number;
  total_hits: number;
  ips: DemoSharedIp[];
}

export interface DemoSessionsResponse {
  sessions: DemoSession[];
  long_lived: DemoLongLived[];
  pool?: DemoPoolInstance[];
  traffic?: DemoSharedTraffic | null;
}

export async function getDemoSessions(projectId: string): Promise<DemoSessionsResponse> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/demo/sessions`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to load demo sessions');
  return (await res.json()) as DemoSessionsResponse;
}

export async function killDemoSession(projectId: string, sessionId: string): Promise<void> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/demo/sessions/${sessionId}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) throw new Error('Failed to end demo session');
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

export async function deleteProject(projectId: string): Promise<string[] | undefined> {
  const res = await fetch(`${API_BASE}/projects/${projectId}`, {
    method: 'DELETE',
    credentials: 'include',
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

export function formatBytes(bytes: number): string {
  if (bytes === 0) return '0 B';
  const k = 1024;
  const sizes = ['B', 'KB', 'MB', 'GB', 'TB'];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return `${(bytes / k ** i).toFixed(1)} ${sizes[i]}`;
}

// --- System Stats (LiteBin stack services) ---

export interface ServiceStats {
  name: string;
  memory_usage: number;
  cpu_percent: number;
  disk_usage: number;
}

export async function fetchSystemStats(): Promise<ServiceStats[]> {
  const res = await fetchWithTimeout(`${API_BASE}/system/stats`, { credentials: 'include' });
  if (!res.ok) return [];
  const data = await res.json();
  return data.services;
}

export async function fetchVersion(): Promise<string> {
  try {
    const res = await fetch(`${API_BASE}/status`, { credentials: 'include' });
    if (!res.ok) return '';
    const data = await res.json();
    return data.version || '';
  } catch {
    return '';
  }
}

export interface LatestVersionInfo {
  /** e.g. `0.4.27` — null when the GitHub check could not run. */
  latest_version: string | null;
  /** Release page for the latest version; the releases list when unknown. */
  release_url: string;
  /** Unix seconds of the last successful check; null when none succeeded. */
  checked_at: number | null;
}

export async function fetchLatestVersion(): Promise<LatestVersionInfo | null> {
  try {
    const res = await fetch(`${API_BASE}/version/latest`, { credentials: 'include' });
    if (!res.ok) return null;
    return await res.json();
  } catch {
    return null;
  }
}

export function timeAgo(timestamp: number | null): string {
  if (!timestamp) return 'never';
  const seconds = Math.max(0, Math.floor(Date.now() / 1000 - timestamp));
  if (seconds < 60) return `${seconds}s ago`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ago`;
  return `${Math.floor(seconds / 86400)}d ago`;
}

export interface Node {
  id: string;
  name: string;
  host: string;
  architecture: string | null;
  version: string | null;
  recommended: boolean;
  public_ip: string | null;
  agent_port: number;
  region: string | null;
  status: NodeStatus;
  total_memory: number | null;
  available_memory: number | null;
  total_cpu: number | null;
  disk_free: number | null;
  disk_total: number | null;
  container_count: number;
  last_seen_at: number | null;
  fail_count: number;
  created_at: number;
  updated_at: number;
}

export interface AddNodePayload {
  name: string;
  host: string;
  agent_port?: number;
  region?: string;
  public_ip?: string;
}

export interface UpdateNodePayload {
  name?: string;
  host?: string;
  agent_port?: number;
  region?: string;
  public_ip?: string;
}

export async function fetchNodes(): Promise<Node[]> {
  const res = await fetch(`${API_BASE}/nodes`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch nodes');
  return res.json();
}

export async function addNode(payload: AddNodePayload): Promise<Node> {
  const res = await fetch(`${API_BASE}/nodes`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to add agent');
  }
  return res.json();
}

export async function updateNode(nodeId: string, payload: UpdateNodePayload): Promise<Node> {
  const res = await fetch(`${API_BASE}/nodes/${nodeId}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to update node');
  }
  return res.json();
}

export async function connectNode(nodeId: string): Promise<Node> {
  const res = await fetch(`${API_BASE}/nodes/${nodeId}/connect`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to connect to agent');
  }
  return res.json();
}

export async function deleteNode(nodeId: string): Promise<void> {
  const res = await fetch(`${API_BASE}/nodes/${nodeId}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to remove node');
  }
}

export interface AgentUpdateInfo {
  id: string;
  name: string;
  status: NodeStatus;
  current_version: string | null;
  update_available: boolean;
  updating: boolean;
  pending_restart: boolean;
}

export interface UpdateCheckResponse {
  current_version: string;
  latest_version: string | null;
  update_available: boolean;
  release_url: string | null;
  can_self_update_master: boolean;
  updating: boolean;
  pending_restart: boolean;
  check_error: string | null;
  agents: AgentUpdateInfo[];
}

const UPDATE_CHECK_TTL = 5 * 60_000;
const updateChecks = new Map<string, { at: number; value: UpdateCheckResponse }>();

export function invalidateUpdateChecks(): void {
  updateChecks.clear();
}

export async function checkUpdates(force = false, agents = true): Promise<UpdateCheckResponse> {
  const key = agents ? 'agents' : 'version';
  if (!force) {
    const hit = updateChecks.get(key);
    if (hit && Date.now() - hit.at < UPDATE_CHECK_TTL) return hit.value;
  }
  const params = new URLSearchParams();
  if (force) params.set('force', 'true');
  if (!agents) params.set('agents', 'false');
  const qs = params.toString();
  const res = await fetch(`${API_BASE}/updates${qs ? `?${qs}` : ''}`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to check for updates');
  const data: UpdateCheckResponse = await res.json();
  updateChecks.set(key, { at: Date.now(), value: data });
  return data;
}

export async function triggerMasterUpdate(): Promise<{ status: string }> {
  invalidateUpdateChecks();
  const res = await fetch(`${API_BASE}/updates/master`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to start master update');
  }
  return res.json();
}

export async function triggerMasterRestart(): Promise<{ status: string }> {
  invalidateUpdateChecks();
  const res = await fetch(`${API_BASE}/updates/master/restart`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to restart master');
  }
  return res.json();
}

export interface MasterUpdateLogsResponse {
  lines: string[];
  running: boolean;
  exit_code: number | null;
}

export async function fetchMasterUpdateLogs(): Promise<MasterUpdateLogsResponse> {
  const res = await fetch(`${API_BASE}/updates/master/logs`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch update logs');
  return res.json();
}

export async function triggerAgentUpdate(nodeId: string): Promise<{ status: string; node_id: string }> {
  invalidateUpdateChecks();
  const res = await fetch(`${API_BASE}/nodes/${nodeId}/update`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to start agent update');
  }
  return res.json();
}

export async function triggerAgentRestart(nodeId: string): Promise<{ status: string; node_id: string }> {
  invalidateUpdateChecks();
  const res = await fetch(`${API_BASE}/nodes/${nodeId}/restart`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to restart agent');
  }
  return res.json();
}

export async function fetchAgentUpdateLogs(nodeId: string): Promise<MasterUpdateLogsResponse> {
  const res = await fetch(`${API_BASE}/nodes/${nodeId}/update/logs`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch agent update logs');
  return res.json();
}

// --- Compose compatibility & capabilities ---

export type FindingDisposition =
  | 'supported'
  | 'translated'
  | 'overridden'
  | 'permission_required'
  | 'ignored'
  | 'unsupported';

export interface CompatibilityFinding {
  path: string;
  service: string | null;
  disposition: FindingDisposition;
  message: string;
  capability: string | null;
}

export interface CompatibilityReport {
  findings: CompatibilityFinding[];
  ok: boolean;
  required_capabilities: string[];
}

export interface CapabilityInfo {
  id: string;
  label: string;
  description: string;
  risk: string;
  requires_recreate: boolean;
}

export interface ValidateComposeResponse {
  report: CompatibilityReport;
  missing_capabilities: string[];
  catalog: CapabilityInfo[];
}

export interface ProjectCapabilityStatus extends CapabilityInfo {
  granted: boolean;
  granted_at: number | null;
  requested_reason: string | null;
}

export async function validateCompose(
  compose: string,
  opts?: { project_id?: string; public_service?: string; is_background?: boolean },
): Promise<ValidateComposeResponse> {
  const res = await fetch(`${API_BASE}/compose/validate`, {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      compose,
      project_id: opts?.project_id,
      public_service: opts?.public_service,
      is_background: opts?.is_background,
    }),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Compose validation failed');
  }
  return res.json();
}

export async function fetchProjectCapabilities(projectId: string): Promise<ProjectCapabilityStatus[]> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/capabilities`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch capabilities');
  return res.json();
}

export async function grantProjectCapabilities(
  projectId: string,
  capabilities: string[],
): Promise<ProjectCapabilityStatus[]> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/capabilities`, {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ capabilities }),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to grant capabilities');
  }
  return res.json();
}

export async function revokeProjectCapability(
  projectId: string,
  capability: string,
): Promise<ProjectCapabilityStatus[]> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/capabilities/${encodeURIComponent(capability)}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to revoke capability');
  }
  return res.json();
}

/** Rewrite the stored compose's HOST:CONTAINER mappings to container-only so
 *  the project stops requiring raw-ports. */
export async function stripProjectHostPorts(projectId: string): Promise<ProjectCapabilityStatus[]> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/capabilities/strip-host-ports`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to remove host ports');
  }
  return res.json();
}

// --- Compose Deploy ---

export interface ComposeDeployPayload {
  project_id: string;
  compose: string;
  is_background: boolean;
  name?: string;
  description?: string;
  node_id?: string | null;
  auto_stop_enabled?: boolean;
  auto_stop_timeout_mins?: number;
  auto_start_enabled?: boolean;
  /** @deprecated prefer grant_capabilities */
  allow_raw_ports?: boolean;
  grant_capabilities?: string[];
  /** Required capabilities to defer: stage without granting; start stays blocked until granted. */
  defer_capabilities?: string[];
  /** Rewrite HOST:CONTAINER mappings to container-only so the compose stops
   *  requiring the raw-ports capability. */
  strip_host_ports?: boolean;
  memory_limit_mb?: number | null;
  cpu_limit?: number | null;
  env?: Record<string, string>;
}

export async function deployComposeProject(payload: ComposeDeployPayload): Promise<string[]> {
  const form = new FormData();
  form.append('project_id', payload.project_id);
  form.append('is_background', String(payload.is_background));
  form.append('compose', new Blob([payload.compose], { type: 'text/yaml' }), 'compose.yaml');
  if (payload.name) form.append('name', payload.name);
  if (payload.description) form.append('description', payload.description);
  if (payload.node_id) form.append('node_id', payload.node_id);
  if (payload.auto_stop_enabled !== undefined) form.append('auto_stop_enabled', String(payload.auto_stop_enabled));
  if (payload.auto_stop_timeout_mins !== undefined)
    form.append('auto_stop_timeout_mins', String(payload.auto_stop_timeout_mins));
  if (payload.auto_start_enabled !== undefined) form.append('auto_start_enabled', String(payload.auto_start_enabled));
  if (payload.allow_raw_ports !== undefined) form.append('allow_raw_ports', String(payload.allow_raw_ports));
  if (payload.grant_capabilities && payload.grant_capabilities.length > 0) {
    form.append('grant_capabilities', payload.grant_capabilities.join(','));
  }
  if (payload.defer_capabilities && payload.defer_capabilities.length > 0) {
    form.append('defer_capabilities', payload.defer_capabilities.join(','));
  }
  if (payload.strip_host_ports) {
    form.append('strip_host_ports', 'true');
  }
  if (payload.memory_limit_mb !== undefined && payload.memory_limit_mb !== null) {
    form.append('memory_limit_mb', String(payload.memory_limit_mb));
  }
  if (payload.cpu_limit !== undefined && payload.cpu_limit !== null) {
    form.append('cpu_limit', String(payload.cpu_limit));
  }
  if (payload.env && Object.keys(payload.env).length > 0) {
    form.append('env', JSON.stringify(payload.env));
  }

  const res = await fetch(`${API_BASE}/deploy/compose`, {
    method: 'POST',
    credentials: 'include',
    body: form,
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Compose deploy failed'));
  }
  const data = await res.json();
  return data.warnings ?? [];
}

// --- Image Stats ---

export interface ImageStats {
  dangling_count: number;
  dangling_size: number;
  in_use_count: number;
  in_use_size: number;
  total_count: number;
  total_size: number;
}

export interface NodeImageStats {
  node_id: string;
  node_name: string;
  image_stats: ImageStats;
}

export async function fetchNodeImageStats(): Promise<NodeImageStats[]> {
  const res = await fetch(`${API_BASE}/nodes/image-stats`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch image stats');
  return res.json();
}

export async function pruneNodeImages(nodeId: string): Promise<{ bytes_reclaimed: number }> {
  const res = await fetch(`${API_BASE}/nodes/${nodeId}/images/prune`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to prune images');
  }
  return res.json();
}

export interface BackupCacheUsage {
  image_cache_bytes: number;
  rustic_cache_bytes: number;
}

export interface BackupCacheCleanResponse {
  bytes_reclaimed: number;
  image_cache_bytes: number;
  rustic_cache_bytes: number;
}

export async function fetchNodeBackupCache(nodeId: string): Promise<BackupCacheUsage> {
  const res = await fetch(`${API_BASE}/nodes/${nodeId}/backup-cache`, {
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to fetch backup cache usage');
  }
  return res.json();
}

export async function cleanNodeBackupCache(
  nodeId: string,
  opts: { image_cache: boolean; rustic_cache: boolean },
): Promise<BackupCacheCleanResponse> {
  const res = await fetch(`${API_BASE}/nodes/${nodeId}/backup-cache/clean`, {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(opts),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to clear backup cache');
  }
  return res.json();
}

// --- Access Tokens (deploy-tokens API) ---

export type TokenScopeId = 'read' | 'deploy' | 'manage' | 'admin';

export interface DeployTokenInfo {
  id: string;
  name: string | null;
  label: string | null;
  project_id: string | null;
  scope: TokenScopeId;
  backup: boolean;
  last_used_at: number | null;
  expires_at: number | null;
  created_at: number;
}

export interface CreateTokenResponse {
  token: string;
  token_info: DeployTokenInfo;
}

export async function fetchDeployTokens(projectId: string): Promise<DeployTokenInfo[]> {
  const res = await fetch(`${API_BASE}/deploy-tokens?project_id=${encodeURIComponent(projectId)}`, {
    credentials: 'include',
  });
  if (!res.ok) throw new Error('Failed to fetch access tokens');
  return res.json();
}

export async function createDeployToken(
  projectId: string | null,
  name?: string,
  scope: TokenScopeId = 'deploy',
  label?: string,
  backup: boolean = false,
): Promise<CreateTokenResponse> {
  const res = await fetch(`${API_BASE}/deploy-tokens`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({
      project_id: projectId || undefined,
      name: name || undefined,
      label: label || undefined,
      scope,
      backup,
    }),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to create deploy token');
  }
  return res.json();
}

export async function updateDeployTokenLabel(tokenId: string, label: string | null): Promise<DeployTokenInfo> {
  const res = await fetch(`${API_BASE}/deploy-tokens/${encodeURIComponent(tokenId)}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ label }),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to update token label');
  }
  return res.json();
}

export async function revokeDeployToken(tokenId: string): Promise<void> {
  const res = await fetch(`${API_BASE}/deploy-tokens/${encodeURIComponent(tokenId)}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to revoke deploy token');
  }
}

// --- Registries ---

export interface MirrorInfo {
  url: string;
  has_auth: boolean;
  auth_hint?: string | null;
}

export interface RegistryInfo {
  id: string;
  name: string;
  url: string;
  has_auth: boolean;
  auth_hint?: string | null;
  mirrors: MirrorInfo[];
  is_default: boolean;
  is_push_default: boolean;
  is_builtin: boolean;
  created_at: number;
  updated_at: number;
}

export interface RegistryTestResult {
  status: 'ok' | 'unauthorized' | 'unexpected_status' | 'unreachable';
  http_status?: number | null;
  message: string;
}

export interface MirrorInput {
  url: string;
  username?: string;
  password?: string;
}

export interface RegistryCredentials {
  username: string;
  password: string;
}

export interface RegistryChanges {
  name?: string;
  url?: string;
  credentials?: RegistryCredentials;
  clear_auth?: boolean;
  mirrors?: MirrorInput[];
  is_default?: boolean;
  is_push_default?: boolean;
}

export async function fetchRegistries(): Promise<RegistryInfo[]> {
  const res = await fetch(`${API_BASE}/registries`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch registries');
  return res.json();
}

export async function createRegistry(
  name: string,
  url: string,
  credentials?: RegistryCredentials,
  mirrors?: MirrorInput[],
  isDefault?: boolean,
): Promise<RegistryInfo> {
  const res = await fetch(`${API_BASE}/registries`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({
      name,
      url,
      username: credentials?.username,
      password: credentials?.password,
      mirrors: mirrors?.filter((m) => m.url.trim()),
      is_default: isDefault || undefined,
    }),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to create registry');
  }
  return res.json();
}

export async function updateRegistry(id: string, changes: RegistryChanges): Promise<RegistryInfo> {
  const res = await fetch(`${API_BASE}/registries/${encodeURIComponent(id)}`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(changes),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to update registry');
  }
  return res.json();
}

export async function deleteRegistry(id: string): Promise<void> {
  const res = await fetch(`${API_BASE}/registries/${encodeURIComponent(id)}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to delete registry');
  }
}

export async function testRegistry(id: string): Promise<RegistryTestResult> {
  const res = await fetch(`${API_BASE}/registries/${encodeURIComponent(id)}/test`, {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to test registry');
  }
  return res.json();
}

// --- Volumes ---

export interface VolumeMount {
  path: string;
  name?: string;
}

// --- Custom Routes ---

export interface ProjectRoute {
  id: string;
  project_id: string;
  route_type: RouteType;
  path: string | null;
  subdomain: string | null;
  upstream: string;
  priority: number;
  created_at: number;
}

export async function fetchProjectRoutes(projectId: string): Promise<ProjectRoute[]> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/routes`, { credentials: 'include' });
  if (!res.ok) throw new Error('Failed to fetch routes');
  return res.json();
}

export async function createProjectRoute(
  projectId: string,
  payload: { route_type: RouteType; path?: string; subdomain?: string; upstream: string; priority?: number },
): Promise<ProjectRoute> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/routes`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to create route');
  }
  return res.json();
}

export async function deleteProjectRoute(projectId: string, routeId: string): Promise<void> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/routes/${encodeURIComponent(routeId)}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Failed to delete route');
  }
}

// ── Scan & Import ─────────────────────────────────────────────────────────────

export interface ScannedPort {
  internal: number;
  external: number | null;
  protocol: string;
}

export interface ScannedVolume {
  source: string;
  destination: string;
  volume_type: 'bind' | 'volume' | 'other';
}

export interface ScanContainer {
  container_id: string;
  original_name: string;
  service_name: string;
  image: string;
  state: string;
  ports: ScannedPort[];
  volumes: ScannedVolume[];
  suggested_public: boolean;
  image_is_local: boolean;
}

export interface ScanGroup {
  group_key: string;
  suggested_project_id: string;
  deploy_type: DeployType;
  compose_working_dir: string | null;
  compose_file_found: boolean;
  env_file_found: boolean;
  containers: ScanContainer[];
}

export interface ScanResult {
  local: ScanGroup[];
  nodes: Record<string, ScanGroup[]>;
}

export async function scanContainers(nodeId?: string): Promise<ScanResult> {
  const params = nodeId ? `?node_id=${encodeURIComponent(nodeId)}` : '';
  const res = await fetch(`${API_BASE}/scan${params}`, { credentials: 'include' });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Scan failed'));
  }
  return res.json();
}

export interface ImportGroupPayload {
  node_id: string;
  project_id: string;
  group_key: string;
  public_service: string | null;
  setup_routing: boolean;
  containers: ScanContainer[];
  deploy_type: DeployType;
  compose_working_dir: string | null;
  compose_file_found: boolean;
  env_file_found: boolean;
  name?: string;
  description?: string;
  /** Idle auto-stop for the imported project (default: true). */
  auto_stop?: boolean | null;
}

export interface ImportedGroup {
  project_id: string;
  node_id: string;
  containers_imported: string[];
  warnings: string[];
}

export interface ImportResponse {
  imported: ImportedGroup[];
  errors: string[];
}

export interface UndoImportSummary {
  project_id: string;
  renamed: string[];
  warnings: string[];
}

export async function undoImport(projectId: string): Promise<UndoImportSummary> {
  const res = await fetch(`${API_BASE}/projects/${projectId}/undo-import`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Undo import failed'));
  }
  return res.json();
}

export interface ImportHistoryEntry {
  project_id: string;
  node_id: string;
  name: string | null;
  imported_at: number;
  undone_at: number | null;
  /** Project still exists (not undone, not deleted). */
  live: boolean;
  /** Adopted containers are still the live ones — undo is possible. */
  undoable: boolean;
}

export async function fetchImportHistory(): Promise<ImportHistoryEntry[]> {
  const res = await fetch(`${API_BASE}/scan/imports`, { credentials: 'include' });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to load import history'));
  }
  return res.json();
}

export async function importContainers(groups: ImportGroupPayload[]): Promise<ImportResponse> {
  const res = await fetch(`${API_BASE}/scan/import`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ groups }),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Import failed'));
  }
  return res.json();
}

// ── Device pairing (l8b login) ────────────────────────────────────────────────

export interface DeviceRequestInfo {
  user_code: string;
  client_name?: string | null;
  suggested_scope: 'read' | 'deploy' | 'manage' | 'admin';
  expires_at: number;
}

export async function lookupDeviceRequest(userCode: string): Promise<DeviceRequestInfo> {
  const res = await fetch(`/auth/device?user_code=${encodeURIComponent(userCode)}`, {
    credentials: 'include',
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'No pending request for that code');
  }
  return res.json();
}

export async function approveDeviceRequest(payload: {
  user_code: string;
  approve: boolean;
  scope: 'read' | 'deploy' | 'manage' | 'admin';
  project_id?: string;
}): Promise<void> {
  const res = await fetch('/auth/device/approve', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || 'Approval failed');
  }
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

// ── GitHub integration ──

export interface GitHubConnection {
  connected: boolean;
  mode: 'app' | 'pat' | null;
  login: string | null;
  status: 'active' | 'pending' | 'degraded' | 'disconnected' | null;
  status_message: string | null;
}

export interface GitHubRepo {
  id: number;
  full_name: string;
  description: string | null;
  private: boolean;
  default_branch: string;
  pushed_at: string | null;
  html_url: string;
  owner_login: string;
  owner_avatar: string | null;
}

export interface GitHubRepoPage {
  repos: GitHubRepo[];
  total_count: number | null;
  page: number;
}

export interface GitHubRepoDetail {
  id: number;
  full_name: string;
  private: boolean;
  default_branch: string;
  html_url: string;
  kind: 'compose' | 'single';
  compose_file: string | null;
  dockerfile_present: boolean;
  detected_port: number | null;
}

export interface GitHubBranch {
  name: string;
  protected: boolean;
}

export interface GitHubWorkflowInputs {
  port: number | null;
  cmd: string | null;
  dockerfile: string | null;
  memory_limit_mb: number | null;
  cpu_limit: number | null;
  node_id: string | null;
  /** Subdirectory of the repo the app lives in (null = repo root). */
  path: string | null;
  compose_services: string[];
}

export interface ProjectGithubConfig {
  project_id: string;
  repo_full_name: string;
  branch: string;
  workflow_path: string;
  deploy_kind: 'single' | 'compose';
  compose_file: string | null;
  auto_deploy: boolean;
  inputs: GitHubWorkflowInputs;
}

export interface GitHubRun {
  id: number;
  run_number: number;
  status: string | null;
  conclusion: string | null;
  head_branch: string | null;
  head_sha: string | null;
  html_url: string;
  created_at: string | null;
  updated_at: string | null;
}

export interface GitHubProjectRuns {
  project_id: string;
  repo_full_name: string;
  runs: GitHubRun[];
}

export interface GitHubBulkRunStatus {
  project_id: string;
  repo_full_name: string;
  status: string | null;
  conclusion: string | null;
  run_url: string | null;
  run_at: number | null;
}

async function ghFetch<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(path, { credentials: 'include', ...init });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || data.github_error || `Request failed (${res.status})`);
  }
  return res.status === 204 ? (undefined as T) : res.json();
}

export function fetchGithubConnection(): Promise<GitHubConnection> {
  return ghFetch('/github/connection');
}

export function connectGithubPat(token: string): Promise<{ login: string; warnings: string[] }> {
  return ghFetch('/github/pat', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token }),
  });
}

export function disconnectGithub(connectionId: number): Promise<void> {
  return ghFetch(`/github/connections/${connectionId}`, { method: 'DELETE' });
}

export function listGithubRepos(page = 1, installationId?: number, connectionId?: number): Promise<GitHubRepoPage> {
  const q = installationId
    ? `&installation_id=${installationId}`
    : connectionId
      ? `&connection_id=${connectionId}`
      : '';
  return ghFetch(`/github/repos?page=${page}${q}`);
}

export function getGithubRepoDetail(
  owner: string,
  repo: string,
  path?: string,
  installationId?: number,
  connectionId?: number,
): Promise<GitHubRepoDetail> {
  const params = new URLSearchParams();
  if (path) params.set('path', path);
  if (installationId) params.set('installation_id', String(installationId));
  if (connectionId) params.set('connection_id', String(connectionId));
  const q = params.size > 0 ? `?${params.toString()}` : '';
  return ghFetch(`/github/repos/${owner}/${repo}${q}`);
}

export function listGithubBranches(
  owner: string,
  repo: string,
  installationId?: number,
  connectionId?: number,
): Promise<GitHubBranch[]> {
  const params = new URLSearchParams();
  if (installationId) params.set('installation_id', String(installationId));
  if (connectionId) params.set('connection_id', String(connectionId));
  const q = params.size > 0 ? `?${params.toString()}` : '';
  return ghFetch(`/github/repos/${owner}/${repo}/branches${q}`);
}

export function getProjectGithubConfig(projectId: string): Promise<ProjectGithubConfig> {
  return ghFetch(`/projects/${projectId}/github/config`);
}

export interface LinkGithubPayload {
  repo_full_name: string;
  repo_id?: number;
  installation_id?: number;
  connection_id?: number;
  branch?: string;
  deploy_kind?: 'single' | 'compose';
  compose_file?: string | null;
  auto_deploy?: boolean;
  port?: number;
  cmd?: string;
  dockerfile?: string;
  memory_limit_mb?: number;
  cpu_limit?: number;
  node_id?: string;
  path?: string;
  commit_message?: string;
  compose_services?: string[];
}

export function linkProjectGithub(projectId: string, payload: LinkGithubPayload): Promise<ProjectGithubConfig> {
  return ghFetch(`/projects/${projectId}/github/config`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
}

export function patchProjectGithub(projectId: string, payload: { auto_deploy: boolean }): Promise<ProjectGithubConfig> {
  return ghFetch(`/projects/${projectId}/github/config`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
}

export function unlinkProjectGithub(projectId: string, removeFiles = true): Promise<void> {
  return ghFetch(`/projects/${projectId}/github/config?remove_files=${removeFiles}`, { method: 'DELETE' });
}

export function rotateGithubToken(projectId: string): Promise<{ message: string }> {
  return ghFetch(`/projects/${projectId}/github/rotate-token`, { method: 'POST' });
}

export function dispatchGithubDeploy(projectId: string, ref?: string): Promise<{ message: string }> {
  return ghFetch(`/projects/${projectId}/github/deploy`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ ref }),
  });
}

export function fetchGithubRuns(projectId: string): Promise<GitHubProjectRuns> {
  return ghFetch(`/projects/${projectId}/github/runs`);
}

export function fetchGithubBulkStatus(): Promise<{ projects: GitHubBulkRunStatus[] }> {
  return ghFetch('/github/status');
}

export interface GitHubInstallation {
  id: number;
  connection_id: number;
  account_login: string;
  account_type: string;
  account_avatar: string | null;
  repository_selection: string;
  status: string;
}

export interface GitHubConnectionSummary {
  id: number;
  mode: 'app' | 'pat';
  label: string | null;
  status: 'active' | 'pending' | 'degraded' | 'disconnected';
  status_message: string | null;
  installations: GitHubInstallation[];
}

export function listGithubConnections(): Promise<GitHubConnectionSummary[]> {
  return ghFetch('/github/connections');
}

export function startGithubManifest(name?: string, webhookUrl?: string): Promise<{ manifest: string }> {
  return ghFetch('/github/manifest', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      ...(name ? { name } : {}),
      ...(webhookUrl ? { webhook_url: webhookUrl } : {}),
    }),
  });
}

export function exchangeGithubManifest(code: string): Promise<{ app_slug: string; install_url: string }> {
  return ghFetch('/github/manifest/exchange', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ code }),
  });
}

export function listGithubInstallations(): Promise<GitHubInstallation[]> {
  return ghFetch('/github/installations');
}

export function connectGithubApp(
  appId: number,
  privateKeyPem: string,
  webhookSecret?: string,
): Promise<{ app_slug: string; install_url: string }> {
  return ghFetch('/github/app', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      app_id: appId,
      private_key_pem: privateKeyPem,
      ...(webhookSecret ? { webhook_secret: webhookSecret } : {}),
    }),
  });
}
