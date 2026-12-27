import { API_BASE } from './client';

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
