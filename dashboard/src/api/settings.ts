import { API_BASE, parseErrorMessage } from './client';
import type { RoutingMode } from './types';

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
