import { API_BASE, parseErrorMessage } from './client';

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
