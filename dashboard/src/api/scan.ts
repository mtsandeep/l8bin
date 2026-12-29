import { API_BASE, parseErrorMessage } from './client';
import type { CompatibilityFinding } from './compose';
import type { DeployType } from './types';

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
  /** Conditions that require stop + recreate (with consent) instead of live adoption. */
  recreate_reasons?: string[];
  /** docker run settings the reconstructed compose does not carry — they
   * recreate with LiteBin defaults (shown on the import review). Applies to
   * reconstructed groups only (docker run containers, or a compose group
   * whose file is unreachable). */
  conversion_notes?: string[];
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
  /** Consent to stop + recreate flagged services — the general gate for import changes that cannot be adopted in place (socket sanitization today; docker-run → Compose conversion and similar cases may take the same path). */
  allow_recreate?: boolean | null;
  /** Capability ids granted with the import ("raw-ports", "host-network"). */
  capabilities?: string[];
}

export interface ImportedGroup {
  project_id: string;
  node_id: string;
  containers_imported: string[];
  /** Services recreated (not adopted) — these groups are not undoable. */
  recreated_services: string[];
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

/** Remove one import-history entry — the server only allows entries whose
 * project was deleted (409 otherwise). */
export async function deleteImportHistoryEntry(projectId: string): Promise<void> {
  const res = await fetch(`${API_BASE}/scan/imports/${encodeURIComponent(projectId)}`, {
    method: 'DELETE',
    credentials: 'include',
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Failed to remove history entry'));
  }
}

export interface ImportPreviewPayload {
  node_id: string;
  project_id: string;
  deploy_type: DeployType;
  compose_working_dir: string | null;
  compose_file_found: boolean;
  containers: ScanContainer[];
  public_service: string | null;
  /** Consent to stop + recreate flagged services — preview resolves the compose the same consented import would store (runtime env baked in). */
  allow_recreate?: boolean | null;
}

export interface ImportPreview {
  resolved_compose: string;
  findings: CompatibilityFinding[];
  required_capabilities: string[];
  warnings: string[];
}

export async function previewImport(payload: ImportPreviewPayload): Promise<ImportPreview> {
  const res = await fetch(`${API_BASE}/scan/preview`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(parseErrorMessage(text, 'Preview failed'));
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
    // Batch pre-validation failures (duplicate/invalid ids, empty groups)
    // return 400 with an ImportResponse body instead of the usual
    // { error } shape — surface its errors, not the raw JSON.
    let batchErrors: string[] | null = null;
    try {
      const body = JSON.parse(text) as { errors?: string[] };
      if (Array.isArray(body.errors) && body.errors.length > 0) batchErrors = body.errors;
    } catch {
      // Not the batch shape — fall through to the standard { error } parsing.
    }
    if (batchErrors) throw new Error(batchErrors.join('; '));
    throw new Error(parseErrorMessage(text, 'Import failed'));
  }
  return res.json();
}
