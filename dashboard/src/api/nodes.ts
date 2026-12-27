import { API_BASE, fetchWithTimeout } from './client';
import type { NodeStatus } from './types';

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
