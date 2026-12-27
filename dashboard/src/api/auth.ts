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
