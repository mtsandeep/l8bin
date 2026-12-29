import {
  AlertTriangle,
  ArrowLeft,
  Check,
  CheckCircle,
  CheckSquare,
  ChevronRight,
  Edit2,
  Globe,
  HardDrive,
  Info,
  Layers,
  Loader2,
  Package,
  RefreshCw,
  Search,
  Server,
  Square,
  Trash2,
  Undo2,
  X,
  XCircle,
} from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import {
  DeployType,
  deleteImportHistoryEntry,
  fetchImportHistory,
  type ImportedGroup,
  type ImportGroupPayload,
  type ImportHistoryEntry,
  type ImportPreview,
  importContainers,
  previewImport,
  type ScanContainer,
  type ScanGroup,
  scanContainers,
  undoImport,
} from '../api';
import { useNodes } from '../hooks/useNodes';
import { useAuth } from './AuthContext';
import CompatFindings from './CompatFindings';
import ConfirmModal from './ConfirmModal';

type Step = 'scan' | 'select' | 'review' | 'result';

function recreateServicesOf(g: ScanGroup): { service: string; reasons: string[] }[] {
  return g.containers
    .filter((c) => (c.recreate_reasons?.length ?? 0) > 0)
    .map((c) => ({ service: c.service_name, reasons: c.recreate_reasons ?? [] }));
}

/** No container exposes a port → the backend imports the group as a background project. */
function isBackgroundGroup(g: ScanGroup): boolean {
  return g.containers.every((c) => c.ports.length === 0);
}

/** The import stores a reconstructed compose (docker run container, or a
 * compose group whose file is unreachable) — the converted-to-compose label
 * applies to every such group; file-backed compose groups keep their own
 * compose.yaml as-is (a plain LiteBin deploy, no import-specific caveats). */
function isReconstructedGroup(g: ScanGroup): boolean {
  return g.deploy_type === DeployType.Image || !g.compose_file_found;
}

/** Per-container docker run settings the reconstruction does not carry. */
function conversionNotesOf(g: ScanGroup): { service: string; notes: string[] }[] {
  return g.containers
    .filter((c) => (c.conversion_notes?.length ?? 0) > 0)
    .map((c) => ({ service: c.service_name, notes: c.conversion_notes ?? [] }));
}

const CONVERTED_EXPLAINER =
  'compose generated from the running containers — settings it does not carry fall back to LiteBin defaults on recreate';

/** Preview cache key per group. */
function previewKey(g: EditableGroup): string {
  return `${g.nodeId}:${g.originalGroup.group_key}`;
}

/** Repeated identical error texts (e.g. two groups failing on the same node)
 * collapse to one line with an occurrence count — unique keys, less noise. */
function errorLines(errors: string[]): [string, number][] {
  const counts = new Map<string, number>();
  for (const e of errors) counts.set(e, (counts.get(e) ?? 0) + 1);
  return [...counts.entries()];
}

interface EditableGroup {
  originalGroup: ScanGroup;
  nodeId: string;
  nodeName: string;
  projectId: string;
  projectIdError?: string;
  publicService: string;
  name: string;
  description: string;
  allowRawPorts: boolean;
  allowHostNetwork: boolean;
  autoStop: boolean;
  /** Services that need stop + recreate (consent required to import). */
  recreateServices: { service: string; reasons: string[] }[];
  recreateConsent: boolean;
  selected: boolean;
}

interface Props {
  onBack: () => void;
  onDone: () => void;
}

function StateChip({ state }: { state: string }) {
  const color =
    state === 'running'
      ? 'text-emerald-400 bg-emerald-400/10'
      : state === 'exited'
        ? 'text-slate-400 bg-slate-400/10'
        : 'text-amber-400 bg-amber-400/10';
  return <span className={`text-xs px-1.5 py-0.5 rounded font-mono ${color}`}>{state}</span>;
}

function NodeBadge({ name, isLocal }: { name: string; isLocal: boolean }) {
  return (
    <span
      className={`inline-flex items-center gap-1 text-xs px-2 py-0.5 rounded-full font-medium border ${
        isLocal
          ? 'bg-violet-500/10 border-violet-500/30 text-violet-300'
          : 'bg-blue-500/10 border-blue-500/30 text-blue-300'
      }`}
    >
      <Server size={9} />
      {isLocal ? 'local' : name}
    </span>
  );
}

export default function ScanImportPage({ onBack, onDone }: Props) {
  const { user } = useAuth();
  const { nodes } = useNodes(user);
  const [searchParams] = useSearchParams();
  const filterNodeId = searchParams.get('node') || undefined;
  const filterNodeName = filterNodeId
    ? filterNodeId === 'local'
      ? 'local'
      : (nodes.find((n) => n.id === filterNodeId)?.name ?? filterNodeId)
    : undefined;
  const isSingleScan = !!filterNodeId;
  const [step, setStep] = useState<Step>('scan');
  const [scanning, setScanning] = useState(false);
  const [scanError, setScanError] = useState('');
  const [groups, setGroups] = useState<EditableGroup[]>([]);
  const [importing, setImporting] = useState(false);
  const [importResult, setImportResult] = useState<{ imported: ImportedGroup[]; errors: string[] } | null>(null);
  const [editingIdx, setEditingIdx] = useState<number | null>(null);
  const [editDraft, setEditDraft] = useState<Partial<EditableGroup>>({});
  const [acknowledged, setAcknowledged] = useState(false);
  const [undoOutcomes, setUndoOutcomes] = useState<Record<string, { renamed: number; warnings: string[] } | string>>(
    {},
  );
  const [history, setHistory] = useState<ImportHistoryEntry[]>([]);
  const [previews, setPreviews] = useState<Record<string, ImportPreview | 'loading' | string>>({});
  // Bumped on every rescan so a response from a previous scan can never
  // repopulate a cleared preview (stale-write guard).
  const previewGenRef = useRef(0);
  // Undo-in-progress ids — a Set so concurrent undos on different rows
  // don't clobber each other's spinner.
  const [historyBusy, setHistoryBusy] = useState<Set<string>>(new Set());
  const [historyError, setHistoryError] = useState('');
  // History entry pending deletion (project was deleted) — modal confirm.
  const [historyDelete, setHistoryDelete] = useState<string | null>(null);

  const loadHistory = useCallback(() => {
    fetchImportHistory()
      .then((h) => {
        setHistory(h);
        setHistoryError('');
      })
      .catch((e: unknown) => setHistoryError(e instanceof Error ? e.message : 'Failed to load history'));
  }, []);

  useEffect(() => {
    loadHistory();
  }, [loadHistory]);

  // Compatibility preview per group — what the first redeploy changes.
  const fetchPreview = useCallback((g: EditableGroup) => {
    const key = previewKey(g);
    const gen = previewGenRef.current;
    setPreviews((p) => ({ ...p, [key]: 'loading' }));
    previewImport({
      node_id: g.nodeId,
      project_id: g.projectId,
      deploy_type: g.originalGroup.deploy_type,
      compose_working_dir: g.originalGroup.compose_working_dir,
      compose_file_found: g.originalGroup.compose_file_found,
      containers: g.originalGroup.containers,
      public_service: isBackgroundGroup(g.originalGroup) ? null : g.publicService || null,
      allow_recreate: g.recreateConsent,
    })
      .then((preview) => setPreviews((p) => (previewGenRef.current === gen ? { ...p, [key]: preview } : p)))
      .catch((e: unknown) =>
        setPreviews((p) =>
          previewGenRef.current === gen ? { ...p, [key]: e instanceof Error ? e.message : 'Preview failed' } : p,
        ),
      );
  }, []);

  // Entering the review step previews every selected group once (idempotent —
  // existing entries stay until explicitly refreshed).
  useEffect(() => {
    if (step !== 'review') return;
    for (const g of groups.filter((x) => x.selected)) {
      if (previews[previewKey(g)] === undefined) fetchPreview(g);
    }
  }, [step, groups, previews, fetchPreview]);

  // ── Step 1: Scan ───────────────────────────────────────────────────────────
  const runScan = useCallback(async () => {
    setScanning(true);
    setScanError('');
    try {
      const result = await scanContainers(filterNodeId ?? undefined);

      // Build editable groups
      const built: EditableGroup[] = [];

      // Local groups
      for (const g of result.local) {
        const pub =
          g.containers.find((c) => c.suggested_public)?.service_name ??
          g.containers.find((c) => c.ports.length > 0)?.service_name ??
          '';
        built.push({
          originalGroup: g,
          nodeId: 'local',
          nodeName: 'local',
          projectId: g.suggested_project_id,
          publicService: pub,
          name: '',
          description: '',
          allowRawPorts: false,
          allowHostNetwork: false,
          autoStop: true,
          recreateServices: recreateServicesOf(g),
          recreateConsent: false,
          selected: g.containers.every((c) => (c.recreate_reasons?.length ?? 0) === 0),
        });
      }

      // Agent node groups
      for (const [nodeId, nodeGroups] of Object.entries(result.nodes)) {
        const node = nodes.find((n) => n.id === nodeId);
        const nodeName = node?.name ?? nodeId;
        for (const g of nodeGroups) {
          const pub =
            g.containers.find((c) => c.suggested_public)?.service_name ??
            g.containers.find((c) => c.ports.length > 0)?.service_name ??
            '';
          built.push({
            originalGroup: g,
            nodeId,
            nodeName,
            projectId: g.suggested_project_id,
            publicService: pub,
            name: '',
            description: '',
            allowRawPorts: false,
            allowHostNetwork: false,
            autoStop: true,
            recreateServices: recreateServicesOf(g),
            recreateConsent: false,
            selected: g.containers.every((c) => (c.recreate_reasons?.length ?? 0) === 0),
          });
        }
      }

      setGroups(built);
      // Compat findings are per-scan — stale previews must not survive a
      // rescan: bump the generation so in-flight responses are discarded.
      previewGenRef.current += 1;
      setPreviews({});
      setStep(built.length > 0 ? 'select' : 'scan');
      if (built.length === 0)
        setScanError('No foreign containers found — all containers appear to be managed by LiteBin already.');
    } catch (e: unknown) {
      setScanError(e instanceof Error ? e.message : 'Scan failed');
    } finally {
      setScanning(false);
    }
  }, [filterNodeId, nodes]);

  // ── Step 2: Selection ──────────────────────────────────────────────────────
  const groupSelectable = (g: EditableGroup) => g.recreateServices.length === 0 || g.recreateConsent;

  const toggleSelect = (idx: number) =>
    setGroups((gs) => gs.map((g, i) => (i === idx && groupSelectable(g) ? { ...g, selected: !g.selected } : g)));

  const toggleAll = () => {
    const importable = groups.filter(groupSelectable);
    const allSelected = importable.every((g) => g.selected);
    setGroups((gs) => gs.map((g) => ({ ...g, selected: groupSelectable(g) ? !allSelected : false })));
  };

  // Consent auto-selects the group; revoking it deselects (the group cannot
  // be imported without it).
  const setConsent = (idx: number, consent: boolean) => {
    setGroups((gs) => gs.map((g, i) => (i === idx ? { ...g, recreateConsent: consent, selected: consent } : g)));
  };

  const selectedCount = groups.filter((g) => g.selected).length;
  // Single-container groups are imported as reconstructed Compose projects.
  const convertsSingleToCompose = groups.some((g) => g.selected && g.originalGroup.deploy_type === DeployType.Image);
  // Selected groups whose marked services were consented to stop + recreate.
  const anyRecreate = groups.some((g) => g.selected && g.recreateServices.length > 0);

  // ── Step 3: Review / Edit ──────────────────────────────────────────────────
  const startEdit = (idx: number) => {
    setEditDraft({ ...groups[idx] });
    setEditingIdx(idx);
  };

  const saveEdit = () => {
    if (editingIdx === null) return;
    const pid = (editDraft.projectId ?? '').trim();
    const error = !pid
      ? 'Project ID required'
      : !/^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/.test(pid)
        ? 'Lowercase letters, digits, hyphens only'
        : undefined;
    setGroups((gs) =>
      gs.map((g, i) => (i === editingIdx ? { ...g, ...editDraft, projectId: pid, projectIdError: error } : g)),
    );
    if (!error) {
      setEditingIdx(null);
      if (editingIdx !== null) fetchPreview({ ...groups[editingIdx], ...editDraft, projectId: pid });
    }
  };

  // ── Step 4: Import ─────────────────────────────────────────────────────────
  const runImport = async () => {
    const selected = groups.filter((g) => g.selected);
    if (selected.some((g) => g.projectIdError)) return;
    setImporting(true);
    try {
      const payload: ImportGroupPayload[] = selected.map((g) => ({
        node_id: g.nodeId,
        project_id: g.projectId,
        group_key: g.originalGroup.group_key,
        public_service: isBackgroundGroup(g.originalGroup) ? null : g.publicService || null,
        setup_routing: !isBackgroundGroup(g.originalGroup),
        containers: g.originalGroup.containers,
        deploy_type: g.originalGroup.deploy_type,
        compose_working_dir: g.originalGroup.compose_working_dir,
        compose_file_found: g.originalGroup.compose_file_found,
        env_file_found: g.originalGroup.env_file_found,
        name: g.name || undefined,
        description: g.description || undefined,
        auto_stop: g.autoStop,
        allow_recreate: g.recreateConsent,
        capabilities: [...(g.allowRawPorts ? ['raw-ports'] : []), ...(g.allowHostNetwork ? ['host-network'] : [])],
      }));
      const result = await importContainers(payload);

      setImportResult(result);
      loadHistory(); // the new imports appear in the history immediately
      setStep('result');
    } catch (e: unknown) {
      setImportResult({ imported: [], errors: [e instanceof Error ? e.message : 'Import failed'] });
      setStep('result');
    } finally {
      setImporting(false);
    }
  };

  const undoOne = async (projectId: string) => {
    setUndoOutcomes((o) => ({ ...o, [projectId]: 'undoing' }));
    try {
      const summary = await undoImport(projectId);
      setUndoOutcomes((o) => ({ ...o, [projectId]: { renamed: summary.renamed.length, warnings: summary.warnings } }));
      loadHistory(); // the Previous imports list flips to "undone"
    } catch (e: unknown) {
      setUndoOutcomes((o) => ({ ...o, [projectId]: e instanceof Error ? e.message : 'Undo failed' }));
    }
  };

  const undoFromHistory = async (projectId: string) => {
    setHistoryError('');
    setHistoryBusy((s) => new Set(s).add(projectId));
    try {
      await undoImport(projectId);
    } catch (e: unknown) {
      setHistoryError(e instanceof Error ? e.message : 'Undo failed');
    } finally {
      setHistoryBusy((s) => {
        const next = new Set(s);
        next.delete(projectId);
        return next;
      });
      loadHistory(); // state flips to "undone" (or stays with the error shown)
    }
  };

  const deleteHistoryEntry = async (projectId: string) => {
    setHistoryError('');
    setHistoryBusy((s) => new Set(s).add(projectId));
    try {
      await deleteImportHistoryEntry(projectId);
    } catch (e: unknown) {
      setHistoryError(e instanceof Error ? e.message : 'Failed to remove history entry');
    } finally {
      setHistoryBusy((s) => {
        const next = new Set(s);
        next.delete(projectId);
        return next;
      });
      loadHistory();
    }
  };

  // ── Render ─────────────────────────────────────────────────────────────────
  return (
    <div className="flex-1 bg-slate-950 text-slate-200">
      {/* Header */}
      <header className="border-b border-slate-800/80 bg-slate-900/60 backdrop-blur-md sticky top-0 z-40">
        <div className="max-w-6xl mx-auto px-4 sm:px-6 py-3 flex items-center gap-3">
          <button
            type="button"
            onClick={onBack}
            className="p-1.5 rounded-md text-slate-400 hover:text-slate-200 hover:bg-slate-800 transition-colors cursor-pointer"
          >
            <ArrowLeft size={18} />
          </button>
          <div>
            <h1 className="text-sm font-semibold text-slate-100">Import Existing Projects</h1>
            <p className="text-xs text-slate-500">Detect & migrate Docker containers into LiteBin</p>
          </div>
          {/* Step indicator */}
          <div className="ml-auto flex items-center gap-1.5 text-xs">
            {(['scan', 'select', 'review', 'result'] as Step[]).map((s, i) => (
              <div key={s} className="flex items-center gap-1.5">
                <div
                  className={`w-5 h-5 rounded-full flex items-center justify-center text-xs font-medium ${
                    step === s
                      ? 'bg-violet-600 text-white'
                      : ['scan', 'select', 'review', 'result'].indexOf(step) > i
                        ? 'bg-slate-700 text-slate-400'
                        : 'bg-slate-800 text-slate-600'
                  }`}
                >
                  {i + 1}
                </div>
                {i < 3 && <ChevronRight size={10} className="text-slate-700" />}
              </div>
            ))}
          </div>
        </div>
      </header>

      <main className="max-w-6xl mx-auto px-4 sm:px-6 py-8">
        {/* ── STEP 1: Scan ── */}
        {step === 'scan' && (
          <div className="flex flex-col items-center text-center py-16 gap-6">
            <div className="w-16 h-16 rounded-2xl bg-violet-600/10 border border-violet-500/20 flex items-center justify-center">
              <Search size={28} className="text-violet-400" />
            </div>
            <div>
              <h2 className="text-lg font-semibold text-slate-100 mb-1">
                {isSingleScan ? `Scan ${filterNodeName}` : 'Scan All Nodes'}
              </h2>
              <p className="text-sm text-slate-400 max-w-md">
                {isSingleScan
                  ? `Inspect Docker containers on ${filterNodeName} and group them by compose project or standalone service.`
                  : 'Inspect Docker containers across all online nodes and group them by compose project or standalone service.'}
              </p>
            </div>
            {scanError && (
              <div className="flex items-start gap-2 text-sm text-amber-300 bg-amber-400/5 border border-amber-400/20 rounded-lg px-4 py-3 max-w-md text-left">
                <Info size={14} className="mt-0.5 shrink-0" />
                {scanError}
              </div>
            )}
            <button
              type="button"
              onClick={runScan}
              disabled={scanning}
              className="inline-flex items-center gap-2 px-6 py-2.5 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 cursor-pointer"
            >
              {scanning ? <Loader2 size={15} className="animate-spin" /> : <Search size={15} />}
              {scanning ? 'Scanning…' : isSingleScan ? `Scan ${filterNodeName}` : 'Scan All Nodes'}
            </button>
            {scanning && (
              <p className="text-xs text-slate-500 animate-pulse">
                {isSingleScan
                  ? `Inspecting containers on ${filterNodeName}…`
                  : 'Inspecting containers across all online nodes…'}
              </p>
            )}

            {(history.length > 0 || historyError) && (
              <div className="w-full max-w-2xl rounded-xl border border-slate-700/60 bg-slate-900/50 text-left">
                <div className="px-4 py-3 border-b border-slate-700/60">
                  <h3 className="text-xs font-semibold text-slate-200">Previous imports</h3>
                  <p className="text-xs text-slate-500 mt-0.5">
                    Adopted projects and their undo status — undo is available until the first redeploy
                  </p>
                </div>
                <div className="divide-y divide-slate-800/60">
                  {history.map((h) => {
                    const busy = historyBusy.has(h.project_id);
                    const state = !h.live
                      ? h.undone_at
                        ? {
                            label: `Undone ${new Date(h.undone_at * 1000).toLocaleString()}`,
                            cls: 'text-slate-500 bg-slate-500/10',
                          }
                        : { label: 'Project deleted', cls: 'text-slate-500 bg-slate-500/10' }
                      : h.undoable
                        ? { label: 'Undo available', cls: 'text-emerald-400 bg-emerald-400/10' }
                        : { label: 'Redeployed — undo unavailable', cls: 'text-slate-400 bg-slate-400/10' };
                    return (
                      <div key={`${h.project_id}-${h.imported_at}`} className="px-4 py-2.5 flex items-center gap-3">
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-2">
                            <span className="text-xs font-mono text-slate-200 truncate">{h.project_id}</span>
                            {h.name && <span className="text-xs text-slate-500 truncate">{h.name}</span>}
                          </div>
                          <div className="text-xs text-slate-500 mt-0.5">
                            {h.node_id === 'local' ? 'local' : h.node_id} · imported{' '}
                            {new Date(h.imported_at * 1000).toLocaleDateString()}
                          </div>
                        </div>
                        <span className={`text-xs px-2 py-0.5 rounded ${state.cls}`}>{state.label}</span>
                        {h.live && h.undoable && (
                          <button
                            type="button"
                            onClick={() => undoFromHistory(h.project_id)}
                            disabled={busy}
                            className="flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium border border-slate-600/60 text-slate-300 hover:border-amber-400/50 hover:text-amber-300 transition-colors disabled:opacity-50 cursor-pointer"
                          >
                            {busy ? <Loader2 size={11} className="animate-spin" /> : <Undo2 size={11} />}
                            {busy ? 'Undoing…' : 'Undo'}
                          </button>
                        )}
                        {!h.live && !h.undone_at && (
                          <button
                            type="button"
                            onClick={() => setHistoryDelete(h.project_id)}
                            disabled={busy}
                            title="Remove this entry from Previous imports"
                            className="p-1.5 rounded-md text-slate-500 hover:text-red-400 hover:bg-red-400/10 transition-colors disabled:opacity-50 cursor-pointer"
                          >
                            {busy ? <Loader2 size={11} className="animate-spin" /> : <Trash2 size={11} />}
                          </button>
                        )}
                      </div>
                    );
                  })}
                </div>
                {historyError && (
                  <div className="px-4 py-2 text-xs text-red-400 border-t border-slate-800/60">{historyError}</div>
                )}
              </div>
            )}
          </div>
        )}

        {/* ── STEP 2: Select ── */}
        {step === 'select' && (
          <>
            {scanning && (
              <div className="fixed inset-0 z-50 bg-slate-950/70 backdrop-blur-sm flex flex-col items-center justify-center gap-3">
                <Loader2 size={24} className="animate-spin text-violet-400" />
                <span className="text-sm text-slate-300">
                  {isSingleScan ? `Re-scanning ${filterNodeName}…` : 'Re-scanning all nodes…'}
                </span>
              </div>
            )}
            <div className="space-y-6">
              <div className="flex items-center justify-between">
                <div>
                  <h2 className="text-base font-semibold text-slate-100">
                    Found {groups.length} project{groups.length !== 1 ? 's' : ''}
                  </h2>
                  <p className="text-xs text-slate-500 mt-0.5">Select which projects to import into LiteBin</p>
                </div>
                <div className="flex items-center gap-2">
                  <button
                    type="button"
                    onClick={runScan}
                    disabled={scanning}
                    className="p-1.5 text-slate-500 hover:text-slate-300 hover:bg-slate-800 rounded-md transition-colors cursor-pointer disabled:opacity-40"
                    title="Re-scan"
                  >
                    <RefreshCw size={14} className={scanning ? 'animate-spin' : ''} />
                  </button>
                  <button
                    type="button"
                    onClick={toggleAll}
                    disabled={scanning}
                    className="inline-flex items-center gap-1.5 text-xs px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 transition-colors cursor-pointer disabled:opacity-40"
                  >
                    {groups.filter(groupSelectable).every((g) => g.selected) ? (
                      <CheckSquare size={13} className="text-violet-400" />
                    ) : (
                      <Square size={13} />
                    )}
                    {groups.filter(groupSelectable).every((g) => g.selected) ? 'Deselect all' : 'Select all'}
                  </button>
                </div>
              </div>

              <div className="space-y-3">
                {groups.map((g, idx) => (
                  <GroupCard
                    key={`${g.nodeId}-${g.originalGroup.group_key}`}
                    group={g}
                    onToggle={() => toggleSelect(idx)}
                    selectable={g.recreateServices.length === 0 || g.recreateConsent}
                    onConsent={
                      g.recreateServices.length > 0 ? (consent: boolean) => setConsent(idx, consent) : undefined
                    }
                  />
                ))}
              </div>

              <div className="flex items-center justify-end gap-3 pt-2">
                <span className="text-xs text-slate-500">{selectedCount} selected</span>
                <button
                  type="button"
                  onClick={() => setStep('review')}
                  disabled={selectedCount === 0 || scanning}
                  className="inline-flex items-center gap-1.5 px-5 py-2 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-40 cursor-pointer"
                >
                  Review & Import
                  <ChevronRight size={15} />
                </button>
              </div>
            </div>
          </>
        )}

        {/* ── STEP 3: Review / Edit ── */}
        {step === 'review' && (
          <div className="space-y-6">
            <div className="flex items-center justify-between">
              <div>
                <h2 className="text-base font-semibold text-slate-100">Review Import</h2>
                <p className="text-xs text-slate-500 mt-0.5">
                  Confirm project IDs and routing settings before importing
                </p>
              </div>
              <button
                type="button"
                onClick={() => setStep('select')}
                className="text-xs text-slate-400 hover:text-slate-200 cursor-pointer"
              >
                ← Back
              </button>
            </div>

            {/* What the import will do — surfaced before committing so the
                behavior changes are never a surprise. */}
            <details open className="rounded-xl border border-amber-500/25 bg-amber-500/5">
              <summary className="px-4 py-3 text-sm font-medium text-amber-300 cursor-pointer select-none flex items-center gap-1.5">
                <AlertTriangle size={14} /> What this import will do
              </summary>
              <div className="px-4 pb-4 grid gap-3 sm:grid-cols-2 text-xs leading-relaxed">
                <div>
                  <p className="text-slate-300 font-medium mb-1">Changes</p>
                  <ul className="space-y-1 text-slate-400">
                    <li>
                      • Containers are renamed in place (never stopped): the public service becomes{' '}
                      <code className="text-slate-300">litebin-{'{project}'}</code>, others{' '}
                      <code className="text-slate-300">
                        litebin-{'{project}'}.{'{service}'}
                      </code>
                      {anyRecreate && ' — except consented groups, whose marked services are stopped and recreated'}
                    </li>
                    <li>
                      • An extra Docker network <code className="text-slate-300">litebin-{'{project}'}</code> is
                      attached (existing networks stay)
                    </li>
                    <li>
                      • The project gets a{' '}
                      <code className="text-slate-300">
                        {'{project}'}.{'{domain}'}
                      </code>{' '}
                      URL with HTTPS and can sleep when idle (toggle per project)
                    </li>
                    <li>
                      • compose.yaml / .env are <span className="text-slate-300">copied</span> into LiteBin&apos;s
                      project directory — your original files stay untouched
                    </li>
                    {convertsSingleToCompose && (
                      <li>
                        • LiteBin currently imports containers as{' '}
                        <span className="text-slate-300">Compose projects only</span> — a{' '}
                        <code className="text-slate-300">docker run</code> container is converted into a proper{' '}
                        <code className="text-slate-300">compose.yaml</code> built from its existing flags (image,
                        command, entrypoint, env, ports, volumes, restart, host network, labels). Anything else it uses
                        (--privileged, --sysctls, --user, custom networks…) is not carried — those containers come back
                        with LiteBin&apos;s defaults on recreate, marked &quot;converted to compose&quot; and listed per
                        service below
                      </li>
                    )}
                  </ul>
                </div>
                <div>
                  <p className="text-slate-300 font-medium mb-1">Kept exactly</p>
                  <ul className="space-y-1 text-slate-400">
                    <li>• Image, env vars inside the containers, volumes &amp; bind paths, host port bindings</li>
                    <li>• Other networks and Compose labels</li>
                  </ul>
                  <p className="text-slate-300 font-medium mt-2 mb-1">Consequences</p>
                  <ul className="space-y-1 text-slate-400">
                    <li>
                      • The original <code className="text-slate-300">docker compose</code> project can no longer manage
                      these containers by name
                    </li>
                    <li>
                      • Compose-project env vars are <span className="text-slate-300">not extracted</span> — only a{' '}
                      <code className="text-slate-300">.env</code> next to the compose file carries over; single
                      containers get their env baked into the generated compose.yaml
                    </li>
                    <li>• Locally-built images import fine but can&apos;t be re-pulled on redeploy</li>
                  </ul>
                </div>
              </div>
            </details>

            <div className="space-y-3">
              {groups
                .filter((g) => g.selected)
                .map((g, _idx) => {
                  const realIdx = groups.indexOf(g);
                  const isEditing = editingIdx === realIdx;
                  return (
                    <div
                      key={`${g.nodeId}-${g.originalGroup.group_key}`}
                      className={`rounded-xl border p-4 space-y-3 transition-colors ${
                        g.projectIdError ? 'border-amber-500/40 bg-amber-500/5' : 'border-slate-700/60 bg-slate-900/50'
                      }`}
                    >
                      {isEditing ? (
                        <EditForm
                          draft={editDraft}
                          services={g.originalGroup.containers.map((c) => c.service_name)}
                          isBackground={isBackgroundGroup(g.originalGroup)}
                          onChange={(d) => setEditDraft((prev) => ({ ...prev, ...d }))}
                          onSave={saveEdit}
                          onCancel={() => setEditingIdx(null)}
                        />
                      ) : (
                        <>
                          <div className="flex items-start justify-between gap-3">
                            <div className="space-y-1">
                              <div className="flex items-center gap-2 flex-wrap">
                                <NodeBadge name={g.nodeName} isLocal={g.nodeId === 'local'} />
                                <TypeChip type={g.originalGroup.deploy_type} />
                              </div>
                              <div className="flex items-baseline gap-2">
                                <span className="text-sm font-mono font-semibold text-slate-100">{g.projectId}</span>
                                <span className="text-xs text-slate-500">← {g.originalGroup.group_key}</span>
                              </div>
                              {(g.name || g.description) && (
                                <p className="text-xs text-slate-400">
                                  {g.name && <span className="text-slate-300">{g.name}</span>}
                                  {g.name && g.description && <span className="text-slate-600 mx-1">·</span>}
                                  {g.description && <span className="text-slate-500">{g.description}</span>}
                                </p>
                              )}
                              <p className="text-xs text-slate-500">
                                {isBackgroundGroup(g.originalGroup) ? (
                                  <>No HTTP port — imported as a background project{' · '}</>
                                ) : (
                                  <>
                                    Public: <span className="text-slate-300">{g.publicService || '—'}</span>
                                    {' · '}
                                  </>
                                )}
                                {g.originalGroup.containers.length} service
                                {g.originalGroup.containers.length !== 1 ? 's' : ''}
                              </p>
                              {(g.allowRawPorts || g.allowHostNetwork || g.recreateServices.length > 0) && (
                                <div className="flex items-center gap-2 flex-wrap">
                                  {g.allowRawPorts && (
                                    <span className="text-xs px-1.5 py-0.5 rounded bg-sky-400/10 text-sky-300 border border-sky-400/20">
                                      raw ports
                                    </span>
                                  )}
                                  {g.allowHostNetwork && (
                                    <span className="text-xs px-1.5 py-0.5 rounded bg-sky-400/10 text-sky-300 border border-sky-400/20">
                                      host network
                                    </span>
                                  )}
                                  {g.recreateServices.length > 0 && (
                                    <span className="text-xs px-1.5 py-0.5 rounded bg-amber-400/10 text-amber-300 border border-amber-400/20">
                                      {g.recreateServices.length} service{g.recreateServices.length !== 1 ? 's' : ''}{' '}
                                      restart &amp; recreate (sanitized socket)
                                    </span>
                                  )}
                                </div>
                              )}
                              {isReconstructedGroup(g.originalGroup) && (
                                <div className="mt-2 rounded-lg border border-amber-500/25 bg-amber-500/5 p-2.5">
                                  <p className="text-xs font-medium text-amber-400 mb-1">Converted to compose</p>
                                  <p className="text-xs leading-relaxed text-amber-300/80 mb-1">
                                    The stored compose.yaml is generated from the running containers; settings it
                                    doesn&apos;t carry don&apos;t survive a recreate — LiteBin&apos;s defaults apply
                                    instead.
                                  </p>
                                  {conversionNotesOf(g.originalGroup).length > 0 && (
                                    <ul className="space-y-0.5">
                                      {conversionNotesOf(g.originalGroup).map(({ service, notes }) => (
                                        <li
                                          key={service}
                                          className="text-xs leading-relaxed pl-2 border-l border-amber-500/25 text-amber-300/90"
                                        >
                                          {service}: {notes.join(', ')}
                                        </li>
                                      ))}
                                    </ul>
                                  )}
                                </div>
                              )}
                            </div>
                            <button
                              type="button"
                              onClick={() => startEdit(realIdx)}
                              className="p-1.5 text-slate-500 hover:text-violet-400 hover:bg-violet-400/10 rounded-md transition-colors cursor-pointer"
                            >
                              <Edit2 size={13} />
                            </button>
                          </div>
                          {g.projectIdError && (
                            <div className="flex items-center gap-1.5 text-xs text-amber-400">
                              <AlertTriangle size={12} /> {g.projectIdError}
                            </div>
                          )}
                          <ContainerTable
                            containers={g.originalGroup.containers}
                            converted={isReconstructedGroup(g.originalGroup)}
                          />
                          {(() => {
                            const preview = previews[previewKey(g)];
                            if (preview === undefined) return null;
                            if (preview === 'loading') {
                              return (
                                <div className="flex items-center gap-1.5 text-xs text-slate-500 pt-1">
                                  <Loader2 size={11} className="animate-spin" /> Checking compatibility…
                                </div>
                              );
                            }
                            if (typeof preview === 'string') {
                              return (
                                <div className="flex items-center gap-2 text-xs text-amber-400 pt-1">
                                  <AlertTriangle size={11} /> {preview}
                                  <button
                                    type="button"
                                    onClick={() => fetchPreview(g)}
                                    className="underline hover:text-amber-300 cursor-pointer"
                                  >
                                    Retry
                                  </button>
                                </div>
                              );
                            }
                            return (
                              <details className="rounded-lg border border-sky-500/20 bg-sky-500/5">
                                <summary className="px-3 py-2 text-xs font-medium text-sky-300 cursor-pointer select-none">
                                  What changes on the first redeploy
                                  {preview.required_capabilities.length > 0 && (
                                    <span className="ml-1.5 text-amber-400 font-normal">
                                      (requires: {preview.required_capabilities.join(', ')})
                                    </span>
                                  )}
                                </summary>
                                <div className="px-3 pb-3">
                                  <CompatFindings findings={preview.findings} />
                                  {preview.warnings.length > 0 && (
                                    <p className="mt-2 text-xs text-amber-400">{preview.warnings.join('; ')}</p>
                                  )}
                                  {preview.resolved_compose && (
                                    <details className="mt-2">
                                      <summary className="text-xs text-slate-500 cursor-pointer select-none">
                                        Resolved compose.yaml (as stored)
                                      </summary>
                                      <pre className="mt-1 max-h-48 overflow-auto rounded bg-slate-950/60 p-2 text-xs leading-relaxed text-slate-400">
                                        {preview.resolved_compose}
                                      </pre>
                                    </details>
                                  )}
                                </div>
                              </details>
                            );
                          })()}
                        </>
                      )}
                    </div>
                  );
                })}
            </div>

            <div className="flex items-center gap-4 pt-2">
              <label className="flex-1 min-w-0 flex items-start gap-2 text-sm text-slate-300 cursor-pointer select-none">
                <input
                  type="checkbox"
                  checked={acknowledged}
                  onChange={(e) => setAcknowledged(e.target.checked)}
                  className="mt-0.5 accent-violet-500 cursor-pointer"
                />
                <span>
                  I understand the running containers will be renamed in place and managed by LiteBin from here on
                  <span className="block text-xs text-slate-500 mt-0.5">
                    An &quot;Undo import&quot; (rename back, drop the managed network and rows) stays available until
                    the first redeploy — from then on LiteBin policies (capabilities, networking, logging) apply;
                    adopted volumes keep their original names and data, and in groups marked &quot;converted to
                    compose&quot; the flagged settings are not in the stored compose — when those containers recreate,
                    LiteBin&apos;s defaults apply instead
                    {anyRecreate && ' — groups imported with restart & recreate have no undo; delete is the exit'}
                  </span>
                </span>
              </label>
              <div className="flex shrink-0 items-center gap-3 ml-auto">
                {groups.filter((g) => g.selected && g.projectIdError).length > 0 && (
                  <span className="text-xs text-amber-400 flex items-center gap-1">
                    <AlertTriangle size={12} /> Fix errors before importing
                  </span>
                )}
                <button
                  type="button"
                  onClick={runImport}
                  disabled={
                    !acknowledged || importing || groups.filter((g) => g.selected && g.projectIdError).length > 0
                  }
                  className="inline-flex items-center gap-2 px-6 py-2 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-40 cursor-pointer"
                >
                  {importing ? <Loader2 size={14} className="animate-spin" /> : <Check size={14} />}
                  {importing
                    ? 'Importing…'
                    : `Import ${groups.filter((g) => g.selected).length} project${groups.filter((g) => g.selected).length !== 1 ? 's' : ''}`}
                </button>
              </div>
            </div>
          </div>
        )}

        {/* ── STEP 4: Result ── */}
        {step === 'result' && importResult && (
          <div className="space-y-6">
            <div className="text-center py-4">
              {importResult.errors.length === 0 ? (
                <>
                  <CheckCircle size={40} className="text-emerald-400 mx-auto mb-3" />
                  <h2 className="text-lg font-semibold text-slate-100">Import Complete</h2>
                  <p className="text-sm text-slate-400 mt-1">
                    {importResult.imported.length} project{importResult.imported.length !== 1 ? 's' : ''} imported
                    successfully
                  </p>
                </>
              ) : (
                <>
                  <XCircle size={40} className="text-red-400 mx-auto mb-3" />
                  <h2 className="text-lg font-semibold text-slate-100">Import finished with errors</h2>
                  <p className="text-sm text-slate-400 mt-1">
                    {importResult.imported.length} succeeded, {importResult.errors.length} failed
                  </p>
                </>
              )}
            </div>

            {importResult.imported.map((imp) => (
              <div key={imp.project_id} className="rounded-xl border border-emerald-500/20 bg-emerald-500/5 p-4">
                <div className="flex items-center gap-2 mb-2">
                  <CheckCircle size={14} className="text-emerald-400" />
                  <span className="text-sm font-mono font-semibold text-slate-100">{imp.project_id}</span>
                  <span className="text-xs text-slate-500">on {imp.node_id}</span>
                </div>
                <p className="text-xs text-slate-400">
                  {imp.containers_imported.length} container{imp.containers_imported.length !== 1 ? 's' : ''} imported
                  {imp.recreated_services?.length > 0 && (
                    <span className="text-slate-500"> · {imp.recreated_services.join(', ')} recreated (sanitized)</span>
                  )}
                </p>
                {(() => {
                  const outcome = undoOutcomes[imp.project_id];
                  if (outcome === 'undoing') {
                    return (
                      <div className="mt-3 flex items-center gap-1.5 text-xs text-slate-400">
                        <Loader2 size={12} className="animate-spin" /> Undoing import…
                      </div>
                    );
                  }
                  if (outcome && typeof outcome !== 'string') {
                    return (
                      <div className="mt-3 rounded-lg border border-slate-600/40 bg-slate-900/60 p-2 text-xs text-slate-300">
                        Import undone — {outcome.renamed} container{outcome.renamed !== 1 ? 's' : ''} renamed back to
                        their original names
                        {outcome.warnings.length > 0 && (
                          <span className="block text-xs text-amber-400 mt-1">{outcome.warnings.join('; ')}</span>
                        )}
                      </div>
                    );
                  }
                  if (typeof outcome === 'string') {
                    return (
                      <div className="mt-3 flex items-center gap-3">
                        <span className="text-xs text-red-400">{outcome}</span>
                        <button
                          type="button"
                          onClick={() => undoOne(imp.project_id)}
                          className="text-xs text-slate-400 hover:text-slate-200 underline cursor-pointer"
                        >
                          Retry
                        </button>
                      </div>
                    );
                  }
                  if (imp.recreated_services?.length > 0) {
                    return (
                      <p className="mt-3 text-xs text-slate-500">
                        Imported with recreation — undo is unavailable for this project; delete is the exit.
                      </p>
                    );
                  }
                  return (
                    <div className="mt-3 flex items-center gap-3">
                      <button
                        type="button"
                        onClick={() => undoOne(imp.project_id)}
                        className="flex items-center gap-1.5 px-2.5 py-1 rounded-lg text-xs font-medium border border-slate-600/60 text-slate-300 hover:border-red-400/50 hover:text-red-300 transition-colors cursor-pointer"
                      >
                        <Undo2 size={12} /> Undo import
                      </button>
                      <span className="text-xs text-slate-500">
                        Renames containers back, removes the managed network and project rows
                      </span>
                    </div>
                  );
                })()}
                {imp.warnings.length > 0 && (
                  <div className="mt-2 space-y-1">
                    {imp.warnings.map((w) => (
                      <div key={w} className="flex items-start gap-1.5 text-xs text-amber-400">
                        <AlertTriangle size={11} className="mt-0.5 shrink-0" /> {w}
                      </div>
                    ))}
                  </div>
                )}
              </div>
            ))}

            {errorLines(importResult.errors).map(([err, count]) => (
              <div key={err} className="rounded-xl border border-red-500/20 bg-red-500/5 p-4">
                <div className="flex items-start gap-2 text-sm text-red-300">
                  <XCircle size={14} className="mt-0.5 shrink-0" /> {err}
                  {count > 1 && <span className="text-xs text-red-400/50 shrink-0">×{count}</span>}
                </div>
              </div>
            ))}

            <div className="flex justify-center pt-4">
              <button
                type="button"
                onClick={onDone}
                className="inline-flex items-center gap-2 px-6 py-2.5 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors cursor-pointer"
              >
                Go to Dashboard
              </button>
            </div>
          </div>
        )}
      </main>
      {historyDelete && (
        <ConfirmModal
          title="Remove history entry?"
          body={`Removes "${historyDelete}" from Previous imports. The project was already deleted — this only cleans the record.`}
          confirmLabel="Remove"
          danger
          onConfirm={() => {
            const id = historyDelete;
            setHistoryDelete(null);
            deleteHistoryEntry(id);
          }}
          onCancel={() => setHistoryDelete(null)}
        />
      )}
    </div>
  );
}

// ── Sub-components ─────────────────────────────────────────────────────────────

function TypeChip({ type }: { type: string }) {
  const isCompose = type === DeployType.Compose;
  return (
    <span
      className={`inline-flex items-center gap-1 text-xs px-1.5 py-0.5 rounded font-medium ${
        isCompose ? 'bg-blue-400/10 text-blue-300' : 'bg-slate-400/10 text-slate-400'
      }`}
    >
      {isCompose ? <Layers size={9} /> : <Package size={9} />}
      {isCompose ? 'compose' : 'image'}
    </span>
  );
}

function ContainerTable({ containers, converted = false }: { containers: ScanContainer[]; converted?: boolean }) {
  return (
    <div className="border-t border-slate-700/40 px-4 py-2">
      <div className="grid grid-cols-[minmax(100px,0.15fr)_minmax(140px,1fr)_minmax(60px,0.1fr)_minmax(100px,0.2fr)_minmax(60px,0.1fr)] gap-2 px-2 pb-1.5 text-xs text-slate-600 font-medium uppercase tracking-wider">
        <span>Service</span>
        <span>Image</span>
        <span>State</span>
        <span>Ports</span>
        <span>Volumes</span>
      </div>
      <div className="space-y-1">
        {containers.map((c) => (
          <div
            key={c.container_id}
            className="grid grid-cols-[minmax(100px,0.15fr)_minmax(140px,1fr)_minmax(60px,0.1fr)_minmax(100px,0.2fr)_minmax(60px,0.1fr)] items-center gap-2 px-2 py-1.5 rounded-lg text-xs hover:bg-slate-800/50"
          >
            <div className="flex items-center gap-1.5 min-w-0">
              {c.suggested_public && <Globe size={11} className="text-violet-400 shrink-0" />}
              <span className="font-medium text-slate-300 truncate">{c.service_name}</span>
              {(c.recreate_reasons?.length ?? 0) > 0 && (
                <span className="shrink-0" title={c.recreate_reasons?.join('; ')}>
                  <AlertTriangle size={11} className="text-amber-400" />
                </span>
              )}
            </div>
            <div className="min-w-0 flex items-center gap-1.5">
              <span className="font-mono text-slate-500 truncate" title={c.image}>
                {c.image}
              </span>
              {c.image_is_local && (
                <span className="shrink-0 text-xs px-1 py-0.5 rounded bg-amber-400/10 text-amber-400 border border-amber-400/20 flex items-center gap-0.5">
                  <AlertTriangle size={8} /> local
                </span>
              )}
              {converted && (c.conversion_notes?.length ?? 0) > 0 && (
                <span
                  className="shrink-0 text-xs px-1 py-0.5 rounded bg-amber-400/10 text-amber-400 border border-amber-400/20"
                  title={c.conversion_notes?.join(', ')}
                >
                  not carried
                </span>
              )}
            </div>
            <StateChip state={c.state} />
            <div className="flex items-center gap-1 flex-wrap">
              {c.ports.filter((p) => p.external).length > 0 ? (
                c.ports
                  .filter((p) => p.external)
                  .map((p) => (
                    <span key={`${p.external}-${p.internal}`} className="font-mono text-slate-400">
                      {p.external}:{p.internal}
                    </span>
                  ))
              ) : (
                <span className="text-slate-700">—</span>
              )}
            </div>
            <div className="flex items-center gap-1">
              {c.volumes.length > 0 ? (
                <span
                  className="flex items-center gap-1 text-slate-500"
                  title={c.volumes.map((v) => v.source).join(', ')}
                >
                  <HardDrive size={11} />
                  {c.volumes.length}
                </span>
              ) : (
                <span className="text-slate-700">—</span>
              )}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

function GroupCard({
  group,
  onToggle,
  selectable,
  onConsent,
}: {
  group: EditableGroup;
  onToggle?: () => void;
  selectable?: boolean;
  onConsent?: (consent: boolean) => void;
}) {
  const g = group.originalGroup;
  const [expanded, setExpanded] = useState(false);

  return (
    <div
      className={`rounded-xl border transition-all ${
        selectable ? 'cursor-pointer hover:border-violet-500/40' : ''
      } ${group.selected ? 'border-violet-500/40 bg-violet-500/5' : 'border-slate-700/50 bg-slate-900/40'}`}
    >
      {/* biome-ignore lint/a11y/noStaticElementInteractions: card header row, needs click-to-toggle */}
      <div
        className="flex items-center gap-3 px-4 py-3"
        role={selectable ? 'button' : undefined}
        tabIndex={selectable ? 0 : undefined}
        onClick={selectable ? onToggle : undefined}
        onKeyDown={
          selectable
            ? (e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault();
                  onToggle?.();
                }
              }
            : undefined
        }
      >
        {selectable ? (
          <div className="shrink-0">
            {group.selected ? (
              <CheckSquare size={16} className="text-violet-400" />
            ) : (
              <Square size={16} className="text-slate-600" />
            )}
          </div>
        ) : group.recreateServices.length > 0 ? (
          <div
            className="shrink-0 opacity-40 cursor-not-allowed"
            title="Confirm restart & recreate inside the card to enable this group"
          >
            <Square size={16} className="text-slate-600" />
          </div>
        ) : null}
        <div className="flex-1 min-w-0">
          <div className="flex items-center gap-2 flex-wrap">
            <span className="text-sm font-mono font-semibold text-slate-100 truncate">{g.group_key}</span>
            <NodeBadge name={group.nodeName} isLocal={group.nodeId === 'local'} />
            <TypeChip type={g.deploy_type} />
            {isBackgroundGroup(g) && (
              <span
                className="text-xs px-1.5 py-0.5 rounded bg-slate-400/10 text-slate-300 border border-slate-400/20"
                title="No HTTP port — imported as a background project"
              >
                background
              </span>
            )}
            {g.env_file_found && (
              <span className="text-xs px-1.5 py-0.5 rounded bg-sky-400/10 text-sky-400 border border-sky-400/20">
                .env
              </span>
            )}
            {isReconstructedGroup(g) && (
              <span
                className="text-xs px-1.5 py-0.5 rounded bg-amber-400/10 text-amber-400 border border-amber-400/20"
                title={
                  conversionNotesOf(g).length > 0
                    ? conversionNotesOf(g)
                        .map(({ service, notes }) => `${service}: ${notes.join(', ')}`)
                        .join('\n')
                    : CONVERTED_EXPLAINER
                }
              >
                converted to compose
              </span>
            )}
            {group.recreateServices.length > 0 && (
              <button
                type="button"
                onClick={(e) => {
                  e.stopPropagation();
                  setExpanded(!expanded);
                }}
                className="inline-flex items-center gap-1 text-xs px-1.5 py-0.5 rounded bg-amber-400/10 text-amber-300 border border-amber-400/20 hover:bg-amber-400/20 hover:border-amber-400/40 transition-colors cursor-pointer"
                title="Show what needs confirmation"
              >
                <AlertTriangle size={9} /> needs confirmation
              </button>
            )}
          </div>
        </div>
        <div className="flex items-center gap-3 shrink-0 text-xs text-slate-500">
          <span>
            {g.containers.length} service{g.containers.length !== 1 ? 's' : ''}
          </span>
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setExpanded(!expanded);
            }}
            className="p-1 rounded hover:bg-slate-800 transition-colors cursor-pointer"
          >
            <ChevronRight size={14} className={`transition-transform ${expanded ? 'rotate-90' : ''}`} />
          </button>
        </div>
      </div>

      {expanded && (
        <>
          {group.recreateServices.length > 0 && (
            <div className="px-4 pb-3 space-y-2">
              <div className="rounded-lg border border-amber-500/25 bg-amber-500/5 p-3 space-y-1.5">
                <p className="text-xs font-medium text-amber-300 flex items-center gap-1.5">
                  <AlertTriangle size={12} /> Requires restart &amp; recreate ({group.recreateServices.length})
                </p>
                {group.recreateServices.map((r) => (
                  <div key={r.service} className="flex items-start gap-2 text-xs">
                    <span className="font-mono text-slate-200 shrink-0">{r.service}</span>
                    <span className="text-slate-400">— {r.reasons.join('; ')}</span>
                  </div>
                ))}
                {g.deploy_type === DeployType.Image && (
                  <p className="text-xs text-slate-400 pt-0.5">
                    <span className="text-amber-300 font-medium">Imported as Compose:</span> LiteBin currently imports
                    containers as Compose projects only — a{' '}
                    <span className="font-mono text-slate-300">compose.yaml</span> is generated from this
                    container&apos;s existing flags (image, command, entrypoint, env, ports, volumes) and LiteBin
                    manages it as Compose from then on
                  </p>
                )}
                <p className="text-xs text-slate-500 pt-0.5">
                  You <span className="text-slate-400">cannot undo</span> the import of this project. The above listed
                  services restart during import.
                </p>
                {onConsent && !group.recreateConsent && (
                  <button
                    type="button"
                    onClick={(e) => {
                      e.stopPropagation();
                      onConsent(true);
                    }}
                    className="mt-1 px-3 py-1.5 rounded-lg text-xs font-medium bg-amber-500/15 border border-amber-500/40 text-amber-300 hover:bg-amber-500/25 transition-colors cursor-pointer"
                  >
                    Enable import
                  </button>
                )}
                {group.recreateConsent && (
                  <div className="flex items-center gap-2 text-xs">
                    <CheckCircle size={12} className="text-emerald-400" />
                    <span className="text-slate-400">Approved — this group is enabled and selected</span>
                    {onConsent && (
                      <button
                        type="button"
                        onClick={(e) => {
                          e.stopPropagation();
                          onConsent(false);
                        }}
                        className="text-slate-500 hover:text-slate-300 underline cursor-pointer"
                      >
                        revoke
                      </button>
                    )}
                  </div>
                )}
              </div>
            </div>
          )}

          {/* Containers — collapsed by default */}
          <ContainerTable containers={g.containers} converted={isReconstructedGroup(g)} />
        </>
      )}
    </div>
  );
}

function EditForm({
  draft,
  services,
  isBackground = false,
  onChange,
  onSave,
  onCancel,
}: {
  draft: Partial<EditableGroup>;
  services: string[];
  /** Background projects never sleep — the backend ignores auto_stop for them. */
  isBackground?: boolean;
  onChange: (d: Partial<EditableGroup>) => void;
  onSave: () => void;
  onCancel: () => void;
}) {
  return (
    <div className="space-y-3">
      <div>
        <label htmlFor="import-project-id" className="block text-xs font-medium text-slate-400 mb-1.5">
          Project ID
        </label>
        <input
          id="import-project-id"
          type="text"
          value={draft.projectId ?? ''}
          onChange={(e) =>
            onChange({
              projectId: e.target.value
                .toLowerCase()
                .replace(/[^a-z0-9-]/g, '')
                .slice(0, 63),
            })
          }
          className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
          placeholder="my-project"
        />
        <p className="text-xs text-slate-500 mt-1">Lowercase letters, digits, hyphens only</p>
      </div>
      <div>
        <label htmlFor="import-display-name" className="block text-xs font-medium text-slate-400 mb-1.5">
          Display Name <span className="text-slate-600 font-normal">(optional)</span>
        </label>
        <input
          id="import-display-name"
          type="text"
          value={draft.name ?? ''}
          onChange={(e) => onChange({ name: e.target.value })}
          className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
          placeholder="My App"
        />
      </div>
      <div>
        <label htmlFor="import-description" className="block text-xs font-medium text-slate-400 mb-1.5">
          Description <span className="text-slate-600 font-normal">(optional)</span>
        </label>
        <input
          id="import-description"
          type="text"
          value={draft.description ?? ''}
          onChange={(e) => onChange({ description: e.target.value })}
          className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
          placeholder="What this app does"
        />
      </div>
      <div>
        <label htmlFor="import-public-service" className="block text-xs font-medium text-slate-400 mb-1.5">
          Public service (for routing)
        </label>
        <select
          id="import-public-service"
          value={draft.publicService ?? ''}
          onChange={(e) => onChange({ publicService: e.target.value })}
          className="w-full bg-slate-900 border border-slate-700/50 rounded-md px-3 py-2 text-xs text-slate-200 focus:outline-none focus:border-violet-500"
        >
          {services.map((s) => (
            <option key={s} value={s}>
              {s}
            </option>
          ))}
        </select>
      </div>
      <div className="border-t border-slate-700/50 pt-3 space-y-3">
        <label className="flex items-center justify-between gap-2 cursor-pointer">
          <div>
            <span className="text-xs text-slate-300">Allow raw ports</span>
            <p className="text-xs text-slate-500 mt-0.5">Expose all compose ports directly on host (TCP/UDP)</p>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={draft.allowRawPorts ?? false}
            onClick={() => onChange({ allowRawPorts: !(draft.allowRawPorts ?? false) })}
            className={`relative inline-flex h-4 w-7 items-center rounded-full transition-colors cursor-pointer ${(draft.allowRawPorts ?? false) ? 'bg-violet-500' : 'bg-slate-600'}`}
          >
            <span
              className={`inline-block h-3 w-3 transform rounded-full bg-white transition-transform ${(draft.allowRawPorts ?? false) ? 'translate-x-3.5' : 'translate-x-0.5'}`}
            />
          </button>
        </label>
        <label className="flex items-center justify-between gap-2 cursor-pointer">
          <div>
            <span className="text-xs text-slate-300">Allow host networking</span>
            <p className="text-xs text-slate-500 mt-0.5">
              Run services with network_mode: host (bypasses the project bridge)
            </p>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={draft.allowHostNetwork ?? false}
            onClick={() => onChange({ allowHostNetwork: !(draft.allowHostNetwork ?? false) })}
            className={`relative inline-flex h-4 w-7 items-center rounded-full transition-colors cursor-pointer ${(draft.allowHostNetwork ?? false) ? 'bg-violet-500' : 'bg-slate-600'}`}
          >
            <span
              className={`inline-block h-3 w-3 transform rounded-full bg-white transition-transform ${(draft.allowHostNetwork ?? false) ? 'translate-x-3.5' : 'translate-x-0.5'}`}
            />
          </button>
        </label>
        {!isBackground && (
          <label className="flex items-center justify-between gap-2 cursor-pointer">
            <div>
              <span className="text-xs text-slate-300">Sleep when idle</span>
              <p className="text-xs text-slate-500 mt-0.5">
                Stop the project after 15 idle minutes and wake it on the next visit (turn off for always-on services)
              </p>
            </div>
            <button
              type="button"
              role="switch"
              aria-checked={draft.autoStop ?? true}
              onClick={() => onChange({ autoStop: !(draft.autoStop ?? true) })}
              className={`relative inline-flex h-4 w-7 items-center rounded-full transition-colors cursor-pointer ${(draft.autoStop ?? true) ? 'bg-violet-500' : 'bg-slate-600'}`}
            >
              <span
                className={`inline-block h-3 w-3 transform rounded-full bg-white transition-transform ${(draft.autoStop ?? true) ? 'translate-x-3.5' : 'translate-x-0.5'}`}
              />
            </button>
          </label>
        )}
      </div>
      <div className="flex gap-2 pt-1 justify-end">
        <button
          type="button"
          onClick={onSave}
          className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors cursor-pointer"
        >
          <Check size={12} /> Save
        </button>
        <button
          type="button"
          onClick={onCancel}
          className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs text-slate-400 hover:bg-slate-800 transition-colors cursor-pointer"
        >
          <X size={12} /> Cancel
        </button>
      </div>
    </div>
  );
}
