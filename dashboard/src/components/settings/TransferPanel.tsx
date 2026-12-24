import {
  AlertTriangle,
  ArrowRight,
  CheckSquare,
  Copy,
  Download,
  FileArchive,
  FolderOpen,
  ListChecks,
  Loader2,
  RefreshCw,
  RotateCcw,
  Square,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import { useCallback, useEffect, useState } from 'react';
import {
  deleteExport,
  deleteImportArchive,
  downloadExport,
  type ExportJobInfo,
  type ExportSummary,
  exportProject,
  fetchProjects,
  getExportJob,
  type ImportArchiveSummary,
  importBundle,
  listExports,
  listImportArchives,
  type Project,
  ProjectStatus,
  restoreExistingProject,
  uploadImportArchive,
} from '../../api';
import { useNodes } from '../../hooks/useNodes';
import { useSettings } from '../../hooks/useSettings';
import { useAuth } from '../AuthContext';
import { MODAL_NARROW, MODAL_OVERLAY } from '../modalStyles';
import OperationProgressModal from '../ProjectCard/OperationProgressModal';
import { useToast } from '../ToastContext';
import SettingsCard from './SettingsCard';

const ID_PATTERN = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/;

const projectNodeId = (nodeId: string | null) => (nodeId && nodeId !== 'local' ? nodeId : 'local');

function formatSize(bytes: number): string {
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
  if (bytes >= 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

/** Poll one export job to a terminal state (bounded). */
async function waitForJob(jobId: string, onTick?: (job: ExportJobInfo) => void): Promise<ExportJobInfo> {
  for (let i = 0; i < 600; i++) {
    const job = await getExportJob(jobId);
    onTick?.(job);
    if (job.status !== 'running') return job;
    await new Promise((r) => setTimeout(r, 1000));
  }
  return { ...({} as ExportJobInfo), status: 'failed', error: 'timed out waiting' } as ExportJobInfo;
}

export default function TransferPanel() {
  // Export
  const [projects, setProjects] = useState<Project[]>([]);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [showPicker, setShowPicker] = useState(false);
  const [includeEnv, setIncludeEnv] = useState(true);
  const [includeVolumes, setIncludeVolumes] = useState(true);
  const [includeImages, setIncludeImages] = useState(true);
  const [exportingNow, setExportingNow] = useState<string | null>(null);
  const [exportLog, setExportLog] = useState<{ id: string; state: 'running' | 'done' | 'failed'; note?: string }[]>([]);
  const [exports, setExports] = useState<ExportSummary[]>([]);
  const [exportsFolder, setExportsFolder] = useState<string | null>(null);
  const [exportsLoading, setExportsLoading] = useState(false);

  // Import
  type ImportMode = 'new' | 'replace';
  const [importMode, setImportMode] = useState<ImportMode>('new');
  const [archives, setArchives] = useState<ImportArchiveSummary[]>([]);
  const [importsFolder, setImportsFolder] = useState<string | null>(null);
  const [archivesLoading, setArchivesLoading] = useState(false);
  const [uploading, setUploading] = useState(false);
  const [selected, setSelected] = useState<ImportArchiveSummary | null>(null);
  const [newId, setNewId] = useState('');
  const [targetId, setTargetId] = useState('local');
  const [restoreNodeId, setRestoreNodeId] = useState('local');
  const [replaceTarget, setReplaceTarget] = useState('');
  const [importFiles, setImportFiles] = useState(true);
  const [importImages, setImportImages] = useState(true);
  const [importConfig, setImportConfig] = useState(true);
  const [importEnv, setImportEnv] = useState(true);
  const [importVolumes, setImportVolumes] = useState(true);
  const [startAfter, setStartAfter] = useState(true);
  const [deleteAfter, setDeleteAfter] = useState(false);
  const [importing, setImporting] = useState(false);
  const [confirmRestore, setConfirmRestore] = useState(false);
  const [targetAutoPicked, setTargetAutoPicked] = useState(false);
  const [targetTouched, setTargetTouched] = useState(false);
  const [outcome, setOutcome] = useState<{ id: string; warnings: string[]; mode: ImportMode } | null>(null);

  const { user } = useAuth();
  const { domain } = useSettings(user);
  const { nodes } = useNodes(user);
  const { showToast } = useToast();

  const refreshExports = useCallback(() => {
    setExportsLoading(true);
    listExports()
      .then((r) => {
        setExports(r.exports);
        setExportsFolder(r.folder_path);
      })
      .catch(() => {})
      .finally(() => setExportsLoading(false));
  }, []);

  const refreshArchives = useCallback(() => {
    setArchivesLoading(true);
    listImportArchives()
      .then((r) => {
        setArchives(r.archives);
        setImportsFolder(r.folder_path);
      })
      .catch(() => {})
      .finally(() => setArchivesLoading(false));
  }, []);

  useEffect(() => {
    fetchProjects()
      .then(setProjects)
      .catch(() => {});
    refreshExports();
    refreshArchives();
  }, [refreshExports, refreshArchives]);

  const toggle = (id: string) => {
    setChecked((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const exportable = (p: Project) =>
    !['deploying', 'migrating', 'exporting', 'stopping', 'importing'].includes(p.status);

  const handleExportSelected = async () => {
    const queue = projects.filter((p) => checked.has(p.id) && exportable(p));
    if (queue.length === 0) return;
    setExportLog(queue.map((p) => ({ id: p.id, state: 'running' as const })));
    let failures = 0;
    for (const p of queue) {
      setExportingNow(p.id);
      try {
        const started = await exportProject(p.id, {
          include_env: includeEnv,
          include_volumes: includeVolumes,
          include_images: includeImages,
        });
        const job = await waitForJob(started.job_id);
        setExportLog((prev) =>
          prev.map((l) =>
            l.id === p.id
              ? job.status === 'completed'
                ? { ...l, state: 'done', note: job.artifact ?? undefined }
                : { ...l, state: 'failed', note: job.error ?? 'failed' }
              : l,
          ),
        );
        if (job.status !== 'completed') failures += 1;
      } catch (e) {
        failures += 1;
        setExportLog((prev) =>
          prev.map((l) =>
            l.id === p.id ? { ...l, state: 'failed', note: e instanceof Error ? e.message : 'failed' } : l,
          ),
        );
      }
    }
    setExportingNow(null);
    refreshExports();
    showToast(
      failures === 0 ? `Exported ${queue.length} project(s)` : `${failures}/${queue.length} export(s) failed`,
      failures === 0 ? 'success' : undefined,
    );
  };

  const handleUpload = async (file: File) => {
    setUploading(true);
    try {
      const resp = await uploadImportArchive(file);
      showToast(`Uploaded ${resp.file}`, 'success');
      refreshArchives();
    } catch (e) {
      showToast(e instanceof Error ? e.message : 'Upload failed');
    } finally {
      setUploading(false);
    }
  };

  const handleImport = async (allowMismatch = false) => {
    if (!selected) return;
    setImporting(true);
    try {
      if (importMode === 'replace') {
        if (!replaceTarget) return;
        const resp = await restoreExistingProject(replaceTarget, {
          file: selected.file,
          include_files: importFiles,
          include_env: importFiles && importEnv,
          include_volumes: importVolumes,
          include_images: importImages,
          include_config: importConfig,
          start_after: startAfter,
          delete_after_restore: deleteAfter,
          allow_project_mismatch: allowMismatch,
        });
        setOutcome({ id: resp.project_id, warnings: resp.warnings, mode: 'replace' });
      } else {
        const resp = await importBundle({
          file: selected.file,
          new_id: newId.trim() || undefined,
          target_node_id: targetId,
          include_env: importEnv,
          include_volumes: importVolumes,
          start_after_import: startAfter,
          delete_after_import: deleteAfter,
        });
        setOutcome({ id: resp.project_id, warnings: resp.warnings, mode: 'new' });
      }
      refreshArchives();
    } catch (e) {
      showToast(e instanceof Error ? e.message : importMode === 'replace' ? 'Restore failed' : 'Import failed');
    } finally {
      setImporting(false);
    }
  };

  const onlineNodes = nodes.filter((n) => n.status === 'online');
  const idValid = !newId || (ID_PATTERN.test(newId) && newId.length <= 63);
  const nodeName = (nodeId: string | null) => (nodeId ? nodes.find((n) => n.id === nodeId)?.name || nodeId : 'local');
  const bundleArch = selected?.architecture ?? null;
  const restoreNodeArch = nodes.find((n) => n.id === restoreNodeId)?.architecture ?? null;
  const restoreArchMismatch = Boolean(bundleArch && restoreNodeArch && bundleArch !== restoreNodeArch);
  const restorableProjects = projects
    .filter(
      (p) =>
        projectNodeId(p.node_id) === restoreNodeId &&
        !['pending', 'deploying', 'importing', 'stopping', 'starting', 'migrating', 'exporting'].includes(p.status),
    )
    .sort((a, b) => a.id.localeCompare(b.id));
  const restoreHasComponent = importFiles || importVolumes || importImages || importConfig;
  const restoreDisabled = importing || !replaceTarget || !restoreHasComponent || restoreArchMismatch;
  const bundleProjectId = selected?.project_id ?? null;
  const projectMismatch =
    importMode === 'replace' && Boolean(replaceTarget) && Boolean(bundleProjectId) && bundleProjectId !== replaceTarget;
  const restoreSelection = [
    {
      label: 'Configuration',
      detail: 'settings, services, routes, and compose metadata',
      checked: importConfig,
    },
    { label: 'Project files', detail: 'project directory', checked: importFiles },
    { label: 'Images', detail: 'uploaded images', checked: importImages },
    { label: 'Volumes', detail: 'Docker named volume contents', checked: importVolumes },
    { label: '.env', detail: 'environment files', checked: importFiles && importEnv },
  ].sort((a, b) => Number(b.checked) - Number(a.checked));

  useEffect(() => {
    if (importMode !== 'replace' || !selected?.project_id) return;
    const match = projects.find(
      (p) =>
        p.id === selected.project_id &&
        projectNodeId(p.node_id) === restoreNodeId &&
        !['pending', 'deploying', 'importing', 'stopping', 'starting', 'migrating', 'exporting'].includes(p.status),
    );
    if (match && !replaceTarget && !targetTouched) {
      setReplaceTarget(match.id);
      setTargetAutoPicked(true);
    }
  }, [importMode, selected, projects, replaceTarget, targetTouched, restoreNodeId]);

  const requestRestore = () => {
    setConfirmRestore(true);
  };

  return (
    <div className="space-y-6">
      <SettingsCard
        icon={FileArchive}
        title="Export projects"
        description="Full project bundles. Each project stops briefly for a consistent snapshot."
      >
        <div className="space-y-3">
          <div className="flex items-center justify-between gap-2">
            <label className="flex items-center gap-2 cursor-pointer text-xs text-slate-400">
              <input
                type="checkbox"
                checked={includeVolumes}
                onChange={(e) => setIncludeVolumes(e.target.checked)}
                className="accent-violet-500"
              />
              volume data
            </label>
            <label className="flex items-center gap-2 cursor-pointer text-xs text-slate-400">
              <input
                type="checkbox"
                checked={includeImages}
                onChange={(e) => setIncludeImages(e.target.checked)}
                className="accent-violet-500"
              />
              images
            </label>
            <label className="flex items-center gap-2 cursor-pointer text-xs text-slate-400">
              <input
                type="checkbox"
                checked={includeEnv}
                onChange={(e) => setIncludeEnv(e.target.checked)}
                className="accent-violet-500"
              />
              .env secrets
            </label>
            <button
              type="button"
              onClick={handleExportSelected}
              disabled={exportingNow !== null || checked.size === 0}
              className="ml-auto inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 cursor-pointer"
            >
              {exportingNow ? <Loader2 size={12} className="animate-spin" /> : <FileArchive size={12} />}
              {exportingNow ? `Exporting ${exportingNow}…` : 'Export selected'}
            </button>
          </div>

          {includeEnv && (
            <p className="text-[11px] text-amber-300/90">
              The bundle will contain your environment secrets — store and share it carefully.
            </p>
          )}

          <div className="flex items-center justify-between gap-2 rounded-md border border-slate-700/40 px-3 py-2">
            <p className="text-xs text-slate-400 truncate">
              {checked.size === 0 ? (
                'No projects selected'
              ) : checked.size === 1 ? (
                <>
                  <span className="font-mono text-slate-200">{[...checked][0]}</span> selected
                </>
              ) : (
                `${checked.size} projects selected`
              )}
            </p>
            <button
              type="button"
              onClick={() => setShowPicker(true)}
              disabled={exportingNow !== null}
              className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded text-[11px] font-medium text-violet-300 hover:text-violet-200 hover:bg-violet-500/10 transition-colors cursor-pointer disabled:opacity-50 shrink-0"
            >
              <ListChecks size={12} />
              Pick projects
            </button>
          </div>

          {exportLog.length > 0 && (
            <div className="rounded-md bg-slate-800/40 border border-slate-700/40 px-3 py-2 space-y-1">
              {exportLog.map((l) => (
                <p
                  key={l.id}
                  className={`text-[11px] flex items-center gap-1.5 ${
                    l.state === 'done' ? 'text-emerald-400' : l.state === 'failed' ? 'text-red-400' : 'text-slate-400'
                  }`}
                >
                  {l.state === 'running' && <Loader2 size={10} className="animate-spin" />}
                  <span className="font-mono">{l.id}</span>
                  {l.note && <span className="text-slate-500 truncate">{l.note}</span>}
                </p>
              ))}
            </div>
          )}

          <div>
            <div className="flex items-center justify-between mb-1.5">
              <div className="flex items-center gap-1.5 text-xs text-slate-400">
                <FolderOpen size={12} className="text-slate-500" />
                exports folder{' '}
                <span className="text-slate-600 font-mono text-[10px]">{exportsFolder ?? '~/litebin/exports/'}</span>
              </div>
              <button
                type="button"
                onClick={refreshExports}
                className="p-1 rounded text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors cursor-pointer"
              >
                {exportsLoading ? <Loader2 size={12} className="animate-spin" /> : <RefreshCw size={12} />}
              </button>
            </div>
            <div className="rounded-md border border-slate-700/40 divide-y divide-slate-800">
              {exports.map((exp) => (
                <div key={exp.file} className="flex items-center justify-between gap-2 px-3 py-2">
                  <div className="min-w-0">
                    <p className="text-[11px] text-slate-300 font-mono truncate">
                      {exp.file}
                      {exp.kind === 'dir' && (
                        <span className="ml-1.5 px-1 py-0.5 rounded bg-slate-800 text-[9px] text-slate-400 align-middle">
                          dir
                        </span>
                      )}
                    </p>
                    <p className="text-[10px] text-slate-500">
                      {formatSize(exp.size_bytes)} · {new Date(exp.created_at * 1000).toLocaleString()}
                    </p>
                  </div>
                  <div className="flex items-center gap-1 shrink-0">
                    <button
                      type="button"
                      onClick={async () => {
                        const path = exportsFolder ? `${exportsFolder}/${exp.file}` : `exports/${exp.file}`;
                        try {
                          await navigator.clipboard.writeText(path);
                          showToast(`Copied ${path}`, 'success');
                        } catch {
                          showToast(path);
                        }
                      }}
                      className="p-1.5 rounded text-slate-500 hover:text-violet-400 hover:bg-slate-800 transition-colors cursor-pointer"
                      title="Copy server path"
                    >
                      <Copy size={12} />
                    </button>
                    {exp.kind !== 'dir' && (
                      <button
                        type="button"
                        onClick={() => downloadExport(exp.file).catch((e) => showToast(String(e)))}
                        className="p-1.5 rounded text-slate-500 hover:text-teal-400 hover:bg-slate-800 transition-colors cursor-pointer"
                        title="Download"
                      >
                        <Download size={12} />
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={async () => {
                        try {
                          await deleteExport(exp.file);
                          setExports((prev) => prev.filter((x) => x.file !== exp.file));
                        } catch (e) {
                          showToast(e instanceof Error ? e.message : 'Delete failed');
                        }
                      }}
                      className="p-1.5 rounded text-slate-500 hover:text-red-400 hover:bg-slate-800 transition-colors cursor-pointer"
                      title="Delete"
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                </div>
              ))}
              {exports.length === 0 && <p className="text-xs text-slate-600 px-3 py-4 text-center">No exports yet</p>}
            </div>
          </div>
        </div>
      </SettingsCard>

      {outcome && (
        <OperationProgressModal
          title={outcome.mode === 'replace' ? `Restoring ${outcome.id}` : `Importing ${outcome.id}`}
          doneTitle={outcome.mode === 'replace' ? `Restored ${outcome.id}` : `Imported ${outcome.id}`}
          completeMarker={outcome.mode === 'replace' ? 'restore complete' : 'import complete'}
          progressVerb={outcome.mode === 'replace' ? 'Restoring' : 'Setting up'}
          projectId={outcome.id}
          domain={domain}
          successStatuses={
            startAfter
              ? [ProjectStatus.Running, ProjectStatus.Degraded, ProjectStatus.Unconfigured]
              : [ProjectStatus.Stopped, ProjectStatus.Unconfigured]
          }
          warnings={outcome.warnings}
          onClose={(done) => {
            if (!done) {
              showToast(
                outcome.mode === 'replace'
                  ? 'Restore continues in the background — watch its card on the home page'
                  : 'Import continues in the background — watch its card on the home page',
                'info',
              );
            }
            setOutcome(null);
          }}
        />
      )}

      <SettingsCard
        icon={ArrowRight}
        title="Import from bundle"
        description="Create a new project, or restore selected data into an existing project on its current node."
      >
        <div className="space-y-3">
          <div className="flex items-center gap-2">
            <label className="inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap px-3 py-1.5 rounded-md text-xs font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 border border-slate-700/60 transition-colors cursor-pointer">
              {uploading ? <Loader2 size={12} className="animate-spin" /> : <Upload size={12} />}
              Upload bundle
              <input
                type="file"
                accept=".tar.gz,.tgz,.tar,.l8b.tar.gz"
                className="hidden"
                disabled={uploading}
                onChange={(e) => {
                  const f = e.target.files?.[0];
                  if (f) handleUpload(f);
                  e.target.value = '';
                }}
              />
            </label>
            <span className="text-[10px] text-slate-600">
              up to 4 GB per upload · exported bundles can be placed directly in{' '}
              <span className="font-mono">{importsFolder ?? '~/litebin/imports/'}</span>
            </span>
            <button
              type="button"
              onClick={refreshArchives}
              className="ml-auto shrink-0 p-1 rounded text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors cursor-pointer"
            >
              {archivesLoading ? <Loader2 size={12} className="animate-spin" /> : <RefreshCw size={12} />}
            </button>
          </div>

          <div className="rounded-md border border-slate-700/40 divide-y divide-slate-800 max-h-48 overflow-y-auto">
            {archives.map((a) => (
              <button
                key={a.file}
                type="button"
                onClick={() => {
                  setSelected(a);
                  setRestoreNodeId('local');
                  setReplaceTarget('');
                  setTargetAutoPicked(false);
                  setTargetTouched(false);
                  setConfirmRestore(false);
                }}
                className={`w-full flex items-center justify-between gap-2 px-3 py-2 text-left transition-colors cursor-pointer ${
                  selected?.file === a.file ? 'bg-violet-500/10' : 'hover:bg-slate-800/50'
                }`}
              >
                <div className="min-w-0">
                  <p className="text-[11px] font-mono text-slate-200 truncate">{a.file}</p>
                  <p className="text-[10px] text-slate-500">
                    {formatSize(a.size_bytes)} · {new Date(a.created_at * 1000).toLocaleString()}
                  </p>
                </div>
                <div className="flex items-center gap-1 shrink-0">
                  {selected?.file === a.file && <span className="text-[10px] text-violet-300">selected</span>}
                  <button
                    type="button"
                    onClick={async (e) => {
                      e.stopPropagation();
                      try {
                        await deleteImportArchive(a.file);
                        setArchives((prev) => prev.filter((x) => x.file !== a.file));
                        if (selected?.file === a.file) {
                          setSelected(null);
                          setTargetTouched(false);
                        }
                      } catch (err) {
                        showToast(err instanceof Error ? err.message : 'Delete failed');
                      }
                    }}
                    className="p-1.5 rounded text-slate-500 hover:text-red-400 hover:bg-slate-800 transition-colors cursor-pointer"
                    title="Delete bundle"
                  >
                    <Trash2 size={12} />
                  </button>
                </div>
              </button>
            ))}
            {archives.length === 0 && (
              <p className="text-xs text-slate-600 px-3 py-4 text-center">No bundles in the imports folder</p>
            )}
          </div>

          {selected && (
            <div
              className={`rounded-md border p-3 space-y-3 ${
                importMode === 'replace' ? 'border-amber-500/20 bg-slate-800/30' : 'border-slate-700/40 bg-slate-800/30'
              }`}
            >
              <div className="flex rounded-md border border-slate-700/50 bg-slate-800/40 p-0.5">
                <button
                  type="button"
                  onClick={() => {
                    setImportMode('new');
                    setTargetAutoPicked(false);
                    setTargetTouched(false);
                    setConfirmRestore(false);
                  }}
                  disabled={importing}
                  className={`flex-1 px-3 py-1.5 rounded text-xs font-medium transition-colors cursor-pointer disabled:opacity-50 ${
                    importMode === 'new' ? 'bg-violet-600 text-white' : 'text-slate-400 hover:text-slate-200'
                  }`}
                >
                  Import as new project
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setImportMode('replace');
                    setTargetAutoPicked(false);
                    setTargetTouched(false);
                    setConfirmRestore(false);
                  }}
                  disabled={importing}
                  className={`flex-1 px-3 py-1.5 rounded text-xs font-medium transition-colors cursor-pointer disabled:opacity-50 ${
                    importMode === 'replace' ? 'bg-amber-600 text-white' : 'text-slate-400 hover:text-slate-200'
                  }`}
                >
                  Restore into existing project
                </button>
              </div>
              <p className="text-[11px] text-slate-500">
                {importMode === 'new'
                  ? 'Creates a new project from the bundle with a fresh or suffixed project ID.'
                  : 'Restores the checked data into the target project on its current node. Only its project ID is kept.'}
              </p>
              {importMode === 'replace' ? (
                <div className="space-y-3">
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                    <div>
                      <div className="flex items-center justify-between mb-1">
                        <label htmlFor="transfer-replace-target" className="text-[11px] text-slate-400">
                          target project
                        </label>
                        {bundleProjectId && (
                          <span
                            className={`text-[10px] ${projectMismatch ? 'text-amber-300' : 'text-slate-500'}`}
                            title="project id in the bundle"
                          >
                            bundle: <span className="font-mono">{bundleProjectId}</span>
                          </span>
                        )}
                      </div>
                      <select
                        id="transfer-replace-target"
                        value={replaceTarget}
                        onChange={(e) => {
                          setReplaceTarget(e.target.value);
                          setTargetAutoPicked(false);
                          setTargetTouched(true);
                          setConfirmRestore(false);
                        }}
                        disabled={importing || restoreArchMismatch}
                        className="w-full px-2.5 py-1.5 rounded text-xs bg-slate-800/60 border border-slate-700/60 text-slate-200 focus:outline-none focus:border-amber-500/50 cursor-pointer disabled:opacity-50"
                      >
                        <option value="">Select a project…</option>
                        {restorableProjects.map((p) => (
                          <option key={p.id} value={p.id}>
                            {p.id}
                            {p.id === bundleProjectId ? ' (bundle project)' : ''}
                            {p.name ? ` — ${p.name}` : ''} ({p.status})
                          </option>
                        ))}
                      </select>
                    </div>
                    <div>
                      <label htmlFor="transfer-restore-node" className="block text-[11px] text-slate-400 mb-1">
                        target node
                      </label>
                      <select
                        id="transfer-restore-node"
                        value={restoreNodeId}
                        onChange={(e) => {
                          setRestoreNodeId(e.target.value);
                          setReplaceTarget('');
                          setTargetAutoPicked(false);
                          setTargetTouched(false);
                          setConfirmRestore(false);
                        }}
                        disabled={importing}
                        className="w-full px-2.5 py-1.5 rounded text-xs bg-slate-800/60 border border-slate-700/60 text-slate-200 focus:outline-none focus:border-amber-500/50 cursor-pointer disabled:opacity-50"
                      >
                        {onlineNodes.map((n) => {
                          const incompatible = Boolean(bundleArch && n.architecture && bundleArch !== n.architecture);
                          return (
                            <option key={n.id} value={n.id} disabled={incompatible}>
                              {n.name || n.id}
                              {n.id === 'local' ? ' (this server)' : ''}
                              {incompatible ? ` — ${n.architecture} (bundle is ${bundleArch})` : ''}
                            </option>
                          );
                        })}
                      </select>
                    </div>
                  </div>
                  {restoreArchMismatch && (
                    <p className="text-[11px] text-red-300">
                      This bundle was exported from a <span className="font-mono">{bundleArch}</span> node;{' '}
                      {nodeName(restoreNodeId)} is <span className="font-mono">{restoreNodeArch}</span>. Choose a{' '}
                      <span className="font-mono">{bundleArch}</span> node to restore.
                    </p>
                  )}
                  {replaceTarget && targetAutoPicked && replaceTarget === bundleProjectId && (
                    <p className="text-[10px] mt-1 text-emerald-300">auto-picked from bundle</p>
                  )}
                  {replaceTarget && projectMismatch && !targetAutoPicked && (
                    <p className="text-[10px] mt-1 text-amber-300">different bundle — confirmation required</p>
                  )}
                  {!bundleProjectId && <p className="text-[10px] text-slate-500 mt-1">bundle project id unavailable</p>}
                  {restorableProjects.length === 0 && (
                    <p className="text-[11px] text-amber-300 mt-1">
                      No projects on {nodeName(restoreNodeId)} are available to restore.
                    </p>
                  )}
                  <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={importConfig}
                        onChange={(e) => setImportConfig(e.target.checked)}
                        className="accent-amber-500"
                      />
                      configuration
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={importFiles}
                        onChange={(e) => setImportFiles(e.target.checked)}
                        className="accent-amber-500"
                      />
                      project files
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={importImages}
                        onChange={(e) => setImportImages(e.target.checked)}
                        className="accent-amber-500"
                      />
                      images
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={importVolumes}
                        onChange={(e) => setImportVolumes(e.target.checked)}
                        className="accent-amber-500"
                      />
                      volumes
                    </label>
                    <label
                      className={`flex items-center gap-1.5 text-xs ${
                        importFiles ? 'cursor-pointer text-slate-400' : 'cursor-not-allowed text-slate-600'
                      }`}
                    >
                      <input
                        type="checkbox"
                        checked={importFiles && importEnv}
                        disabled={!importFiles}
                        onChange={(e) => setImportEnv(e.target.checked)}
                        className="accent-amber-500"
                      />
                      .env
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={startAfter}
                        onChange={(e) => setStartAfter(e.target.checked)}
                        className="accent-amber-500"
                      />
                      start
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={deleteAfter}
                        onChange={(e) => setDeleteAfter(e.target.checked)}
                        className="accent-amber-500"
                      />
                      delete file after
                    </label>
                    <button
                      type="button"
                      onClick={requestRestore}
                      disabled={restoreDisabled}
                      className="ml-auto inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium bg-amber-600 text-white hover:bg-amber-500 transition-colors disabled:opacity-50 cursor-pointer"
                    >
                      {importing ? <Loader2 size={12} className="animate-spin" /> : <RotateCcw size={12} />}
                      {importing ? 'Restoring…' : 'Restore data'}
                    </button>
                  </div>
                </div>
              ) : (
                <div className="space-y-3">
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                    <div>
                      <label htmlFor="transfer-new-id" className="block text-[11px] text-slate-400 mb-1">
                        project id
                      </label>
                      <input
                        id="transfer-new-id"
                        type="text"
                        value={newId}
                        onChange={(e) => setNewId(e.target.value.toLowerCase())}
                        placeholder="leave empty to keep original"
                        className={`w-full px-2.5 py-1.5 rounded text-xs font-mono bg-slate-800/60 border ${
                          !idValid ? 'border-red-500/50 text-red-300' : 'border-slate-700/60 text-slate-200'
                        } focus:outline-none focus:border-violet-500/50`}
                      />
                    </div>
                    <div>
                      <label htmlFor="transfer-target-node" className="block text-[11px] text-slate-400 mb-1">
                        target node
                      </label>
                      <select
                        id="transfer-target-node"
                        value={targetId}
                        onChange={(e) => setTargetId(e.target.value)}
                        className="w-full px-2.5 py-1.5 rounded text-xs bg-slate-800/60 border border-slate-700/60 text-slate-200 focus:outline-none focus:border-violet-500/50 cursor-pointer"
                      >
                        {onlineNodes.map((n) => (
                          <option key={n.id} value={n.id}>
                            {n.name || n.id}
                            {n.id === 'local' ? ' (this server)' : ''}
                          </option>
                        ))}
                      </select>
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={importVolumes}
                        onChange={(e) => setImportVolumes(e.target.checked)}
                        className="accent-violet-500"
                      />
                      volumes
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={importEnv}
                        onChange={(e) => setImportEnv(e.target.checked)}
                        className="accent-violet-500"
                      />
                      .env
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={startAfter}
                        onChange={(e) => setStartAfter(e.target.checked)}
                        className="accent-violet-500"
                      />
                      start
                    </label>
                    <label className="flex items-center gap-1.5 cursor-pointer text-xs text-slate-400">
                      <input
                        type="checkbox"
                        checked={deleteAfter}
                        onChange={(e) => setDeleteAfter(e.target.checked)}
                        className="accent-violet-500"
                      />
                      delete file after
                    </label>
                    <button
                      type="button"
                      onClick={() => void handleImport(false)}
                      disabled={importing || !idValid}
                      className="ml-auto inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 cursor-pointer"
                    >
                      {importing ? <Loader2 size={12} className="animate-spin" /> : <ArrowRight size={12} />}
                      {importing ? 'Importing…' : 'Import'}
                    </button>
                  </div>
                </div>
              )}
            </div>
          )}
        </div>
      </SettingsCard>

      {confirmRestore && selected && (
        <div data-l8b-modal className={MODAL_OVERLAY}>
          <div className={`${MODAL_NARROW} bg-slate-900 border border-amber-500/30 rounded-lg p-5 shadow-xl`}>
            <div className="flex items-center justify-between mb-3">
              <div className="flex items-center gap-2">
                <AlertTriangle size={14} className="text-amber-400" />
                <h3 className="text-sm font-semibold text-slate-100">Confirm restore</h3>
              </div>
              <button
                type="button"
                onClick={() => setConfirmRestore(false)}
                className="p-1 rounded text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors cursor-pointer"
              >
                <X size={14} />
              </button>
            </div>
            <p className="text-xs text-slate-400 mb-3">
              bundle <span className="font-mono text-slate-200">{selected.project_id}</span> → target{' '}
              <span className="font-mono text-slate-200">{replaceTarget}</span>
            </p>
            {projectMismatch && (
              <p className="text-[11px] text-amber-200 bg-amber-500/10 border border-amber-500/25 rounded-md px-3 py-2 mb-3">
                This bundle was exported from project{' '}
                <span className="font-mono text-amber-100">{selected.project_id}</span>, which is different from{' '}
                <span className="font-mono text-amber-100">{replaceTarget}</span>. The checked data and configuration
                will be restored from this bundle into <span className="font-mono text-amber-100">{replaceTarget}</span>
                .
              </p>
            )}
            <div className="mb-4 space-y-2">
              <div className="flex items-center justify-between gap-3">
                <span className="text-[11px] text-slate-500">Target project ID</span>
                <span className="text-[11px] font-mono text-slate-200">{replaceTarget}</span>
              </div>
              <div>
                <p className="text-[10px] uppercase tracking-wider text-slate-500 mb-1.5">Restore selection</p>
                <ul className="space-y-1 text-[11px]">
                  {restoreSelection.map((item) => (
                    <li key={item.label} className="flex items-start gap-1.5">
                      {item.checked ? (
                        <CheckSquare size={11} className="text-emerald-400 shrink-0 mt-0.5" />
                      ) : (
                        <X size={11} className="text-rose-400/70 shrink-0 mt-0.5" />
                      )}
                      <span className={item.checked ? 'text-slate-300' : 'text-slate-500'}>
                        {item.label}{' '}
                        <span className={item.checked ? 'text-slate-500' : 'text-slate-600'}>— {item.detail}</span>
                      </span>
                    </li>
                  ))}
                </ul>
              </div>
            </div>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setConfirmRestore(false)}
                className="px-3 py-1.5 rounded-md text-xs font-medium text-slate-300 hover:bg-slate-800 transition-colors cursor-pointer"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={() => {
                  setConfirmRestore(false);
                  void handleImport(projectMismatch);
                }}
                className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium bg-amber-600 text-white hover:bg-amber-500 transition-colors cursor-pointer"
              >
                <RotateCcw size={12} />
                Restore
              </button>
            </div>
          </div>
        </div>
      )}

      {showPicker && (
        <div data-l8b-modal className={MODAL_OVERLAY}>
          <div className={`${MODAL_NARROW} bg-slate-900 border border-slate-700/50 rounded-lg p-5 shadow-xl`}>
            <div className="flex items-center justify-between mb-4">
              <div className="flex items-center gap-2">
                <ListChecks size={14} className="text-violet-400" />
                <h3 className="text-sm font-semibold text-slate-100">Pick projects to export</h3>
              </div>
              <button
                type="button"
                onClick={() => setShowPicker(false)}
                className="p-1 rounded text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors cursor-pointer"
              >
                <X size={14} />
              </button>
            </div>

            <div className="max-h-72 overflow-y-auto rounded-md border border-slate-700/40 divide-y divide-slate-800 mb-4">
              {projects.map((p) => (
                <button
                  key={p.id}
                  type="button"
                  disabled={!exportable(p)}
                  onClick={() => toggle(p.id)}
                  className={`w-full flex items-center gap-2.5 px-3 py-2 text-left transition-colors ${
                    exportable(p) ? 'hover:bg-slate-800/50 cursor-pointer' : 'opacity-40 cursor-not-allowed'
                  }`}
                >
                  {checked.has(p.id) ? (
                    <CheckSquare size={13} className="text-violet-400 shrink-0" />
                  ) : (
                    <Square size={13} className="text-slate-600 shrink-0" />
                  )}
                  <span className="text-xs text-slate-200 font-mono">{p.id}</span>
                  <span className="text-[11px] text-slate-500 truncate">{p.name ?? ''}</span>
                  <span className="ml-auto text-[10px] text-slate-600 shrink-0">{p.status}</span>
                </button>
              ))}
              {projects.length === 0 && <p className="text-xs text-slate-600 px-3 py-4 text-center">No projects</p>}
            </div>

            <button
              type="button"
              onClick={() => setShowPicker(false)}
              className="w-full py-2 rounded-md text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors cursor-pointer"
            >
              Done{checked.size > 0 ? ` (${checked.size})` : ''}
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
