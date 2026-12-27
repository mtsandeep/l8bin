import { API_BASE } from './client';
import type { RouteType } from './types';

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
