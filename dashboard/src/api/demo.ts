import { API_BASE, parseErrorMessage } from './client';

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
