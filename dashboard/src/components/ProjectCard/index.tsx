import {
  ChevronRight,
  Clock,
  Copy,
  ExternalLink,
  FileKey2,
  FlaskConical,
  Info,
  Layers,
  Loader2,
  Moon,
  MoreHorizontal,
  Play,
  RefreshCw,
  RotateCcw,
  ScrollText,
  Settings,
  Square,
  Terminal,
  Trash2,
  Undo2,
  Users,
  WifiOff,
} from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import type { GitHubBulkRunStatus } from '../../api';
import {
  type Node as ApiNode,
  type DemoState,
  DeployType,
  deleteProject,
  getDemoState,
  NodeStatus,
  type Project,
  type ProjectStats,
  ProjectStatus,
  putDemoConfig,
  recreateProject,
  redeployProject,
  startProject,
  stopProject,
  timeAgo,
  undoImport,
} from '../../api';
import ConfirmModal from '../ConfirmModal';
import GitHubRepoBrowser from '../GitHubRepoBrowser';
import LogViewer from '../LogViewer';
import StatusBadge from '../StatusBadge';
import { useToast } from '../ToastContext';
import AppSettingsPopover from './AppSettingsPopover';
import ComposeModal from './ComposeModal';
import DeleteConfirmModal from './DeleteConfirmModal';
import DemoSessionsModal from './DemoSessionsModal';
import DemoSettingsPopover from './DemoSettingsPopover';
import DuplicateModal from './DuplicateModal';
import EnvModal from './EnvModal';
import ExportModal from './ExportModal';
import GitHubBadge from './GitHubBadge';
import GitHubRunsModal from './GitHubRunsModal';
import MigrateModal from './MigrateModal';
import ProjectDetailsModal from './ProjectDetailsModal';
import StatsGrid from './ProjectStats';
import RedeployModal from './RedeployModal';
import ServiceSelectModal from './ServiceSelectModal';
import ServicesModal from './ServicesModal';
import SettingsPopover from './SettingsPopover';
import SleepPopover from './SleepPopover';

interface ProjectCardProps {
  project: Project;
  stats: ProjectStats | null;
  nodes: ApiNode[];
  onRefresh: () => void;
  projectsDir: string;
  domain: string;
  dnsTarget: string;
  githubStatus?: GitHubBulkRunStatus;
}

function shortImage(image: string | null): string {
  if (!image) return '—';
  const hash = image.startsWith('sha256:') ? image.slice(7) : image;
  return hash.length > 12 ? hash.slice(0, 12) : hash;
}

export default function ProjectCard({
  project,
  stats,
  nodes,
  onRefresh,
  projectsDir,
  domain,
  dnsTarget,
  githubStatus,
}: ProjectCardProps) {
  const [loading, setLoading] = useState<string | null>(null);
  const [showDeleteConfirm, setShowDeleteConfirm] = useState(false);
  const [showMigrate, setShowMigrate] = useState(false);
  const [showDuplicate, setShowDuplicate] = useState(false);
  const [showExport, setShowExport] = useState(false);
  const [showLogs, setShowLogs] = useState(false);
  const [showEnv, setShowEnv] = useState(false);
  const [showCompose, setShowCompose] = useState(false);
  const [showGithubRuns, setShowGithubRuns] = useState(false);
  const [showGithubLink, setShowGithubLink] = useState(false);
  const [showActions, setShowActions] = useState(false);
  const [envCopied, setEnvCopied] = useState(false);
  const actionsRef = useRef<HTMLDivElement>(null);
  const { showToast } = useToast();

  // Which popover is open: null | 'sleep' | 'app' | 'settings'
  const [openPopover, setOpenPopover] = useState<string | null>(null);

  // Sleep badge display values — updated by SleepPopover onChange
  const [autoStop, setAutoStop] = useState(project.auto_stop_enabled);
  const [timeoutMins, setTimeoutMins] = useState(project.auto_stop_timeout_mins);
  const [autoStart, setAutoStart] = useState(project.auto_start_enabled);

  // Settings state for gear popover
  const [projectName, setProjectName] = useState(project.name ?? '');
  const [projectDescription, setProjectDescription] = useState(project.description ?? '');
  const [customDomainInput, setCustomDomainInput] = useState(project.custom_domain ?? '');
  const [customDomainSaving, setCustomDomainSaving] = useState(false);
  const [settingsError, setSettingsError] = useState<string | null>(null);

  // Demo mode state — drives the chip row + Demo popover while enabled
  const [demoState, setDemoState] = useState<DemoState | null>(null);
  const [showDemoSessions, setShowDemoSessions] = useState(false);
  const demoEnabled = !project.is_background && (demoState?.enabled ?? project.demo_mode);
  const refreshDemo = useCallback(() => {
    if (project.is_background) return;
    getDemoState(project.id)
      .then(setDemoState)
      .catch(() => setDemoState({ enabled: false }));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [project.id, project.is_background]);
  useEffect(() => {
    if (!project.is_background && project.demo_mode) {
      refreshDemo();
    } else {
      setDemoState(null);
    }
  }, [project.is_background, project.demo_mode, refreshDemo]);

  // Redeploy modal from actions dropdown (single-service only, uses project values)
  const [showRedeployModal, setShowRedeployModal] = useState(false);

  // Details modal for offline-node projects (read-only DB view)
  const [showDetailsModal, setShowDetailsModal] = useState(false);

  // Service select modal for multi-service recreate/redeploy
  const [showServiceSelectModal, setShowServiceSelectModal] = useState(false);
  const [serviceSelectAction, setServiceSelectAction] = useState<'recreate' | 'redeploy'>('recreate');
  const isMultiService = (project.service_count ?? 0) > 1;

  // Services popover (data comes from stats)
  const [showServicesPopover, setShowServicesPopover] = useState(false);
  const [showServicesModal, setShowServicesModal] = useState(false);
  const services = stats?.services ?? [];
  const ephemeralGb = services.reduce((acc, s) => acc + (s.ephemeral_gb ?? 0), 0);
  // Absolute bind mounts — transfers never carry them (docker.sock excluded).
  const absoluteBinds = services.reduce(
    (acc, s) =>
      acc +
      (s.volumes?.filter((v) => v.volume_name?.startsWith('/') && !v.volume_name.endsWith('docker.sock')).length ?? 0),
    0,
  );
  const primaryService = project.public_stats ?? services[0] ?? null;
  const servicesRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!showServicesPopover) return;
    const handler = (e: MouseEvent) => {
      if (servicesRef.current && !servicesRef.current.contains(e.target as Node)) {
        setShowServicesPopover(false);
      }
    };
    document.addEventListener('mousedown', handler);
    return () => document.removeEventListener('mousedown', handler);
  }, [showServicesPopover]);

  // Keep badge + settings state in sync when project prop changes
  useEffect(() => {
    setAutoStop(project.auto_stop_enabled);
    setTimeoutMins(project.auto_stop_timeout_mins);
    setAutoStart(project.auto_start_enabled);
    setProjectName(project.name ?? '');
    setProjectDescription(project.description ?? '');
    setCustomDomainInput(project.custom_domain ?? '');
  }, [
    project.auto_stop_enabled,
    project.auto_stop_timeout_mins,
    project.auto_start_enabled,
    project.name,
    project.description,
    project.custom_domain,
  ]);

  // Close actions dropdown on outside click
  useEffect(() => {
    if (!showActions) return;
    const handler = (e: MouseEvent) => {
      if (actionsRef.current && !actionsRef.current.contains(e.target as unknown as globalThis.Node)) {
        setShowActions(false);
      }
    };
    document.addEventListener('mousedown', handler);
    return () => document.removeEventListener('mousedown', handler);
  }, [showActions]);

  const handleAction = async (
    action: 'stop' | 'start' | 'delete' | 'redeploy' | 'recreate',
    fn: () => Promise<string[] | undefined>,
  ) => {
    setLoading(action);
    try {
      const warnings = await fn();
      onRefresh();
      if (warnings?.length) {
        for (const w of warnings) showToast(w, 'warning');
      }
    } catch (e) {
      console.error(e);
      showToast(e instanceof Error ? e.message : `${action} failed`);
    } finally {
      setLoading(null);
      setShowDeleteConfirm(false);
    }
  };

  // Undo a container import: rename back, drop managed network + rows. Only
  // offered while the adopted containers are still the live ones (pre-redeploy).
  const [showUndoConfirm, setShowUndoConfirm] = useState(false);
  const handleUndoImport = () => setShowUndoConfirm(true);

  const handleActionsRedeploy = (forcePull: boolean) => {
    setShowRedeployModal(false);
    // Compose projects use recreate (reads stored compose.yaml) instead of single-service deploy
    if (project.deploy_type === DeployType.Compose) {
      handleAction('redeploy', () => recreateProject(project.id, undefined, forcePull));
      return;
    }
    handleAction('redeploy', () =>
      redeployProject(
        project.id,
        primaryService?.image ?? '',
        project.is_background ? undefined : (primaryService?.port ?? 3000),
        project.is_background,
        primaryService?.cmd,
        primaryService?.memory_limit_mb,
        primaryService?.cpu_limit,
        forcePull,
      ),
    );
  };

  const effectiveStatus = stats?.status || project.status;
  const isRunning = effectiveStatus === ProjectStatus.Running;
  const isStopped = effectiveStatus === ProjectStatus.Stopped;
  const isStaged = effectiveStatus === ProjectStatus.Unconfigured && project.is_staged;
  const isStopping = effectiveStatus === ProjectStatus.Stopping;
  const isDegraded = effectiveStatus === ProjectStatus.Degraded;
  const isError = effectiveStatus === ProjectStatus.Error;
  // A remote project whose node is currently offline is frozen: no live data is
  // accurate and no agent actions work. Only delete (and a read-only DB view) apply.
  const node =
    project.node_id && project.node_id !== 'local' ? (nodes.find((n) => n.id === project.node_id) ?? null) : null;
  const nodeOffline = node !== null && node.status !== NodeStatus.Online;
  const setupStatus =
    project.status === ProjectStatus.Pending || project.status === ProjectStatus.Unconfigured
      ? project.status === ProjectStatus.Unconfigured && !project.is_staged
        ? ProjectStatus.Pending
        : project.status
      : project.status === ProjectStatus.Stopped && !primaryService?.image
        ? ProjectStatus.Pending
        : null;
  const isAwaitingSetup = setupStatus !== null;
  return (
    <div className="relative bg-slate-800/50 border border-slate-700/50 rounded-lg p-4 hover:border-slate-600/50 transition-colors">
      {/* Header */}
      <div className="mb-4">
        <div className="min-w-0">
          <div className="relative flex items-center gap-2 mb-1">
            <div className="flex items-center gap-1.5 min-w-0">
              <h3 className="text-sm font-semibold text-slate-100 truncate" title={project.description || undefined}>
                {project.name || project.id}
              </h3>
              <StatusBadge status={stats?.status || project.status} />
              {project.imported && (
                <span
                  className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-sky-500/15 border border-sky-500/40 text-[10px] text-sky-300 whitespace-nowrap"
                  title={
                    project.undoable
                      ? 'Imported from existing Docker containers — undo available'
                      : 'Imported from existing Docker containers'
                  }
                >
                  imported
                </span>
              )}
              {project.port_mismatch && (
                <span
                  className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-amber-500/15 border border-amber-500/40 text-[10px] text-amber-300 whitespace-nowrap"
                  title={`Requests fail: routing sends traffic to port ${project.port_mismatch.routed_port}, but the container declares ${project.port_mismatch.container_ports.join(', ')}. Fix the app port in settings and redeploy.`}
                >
                  port mismatch
                </span>
              )}
              {(services.length > 1 || project.deploy_type === DeployType.Compose) && (
                <button
                  type="button"
                  className={`inline-flex items-center gap-1 px-2 py-0.5 rounded cursor-pointer border transition-colors ${
                    showServicesPopover
                      ? 'bg-violet-500/30 border-violet-400/50'
                      : 'bg-violet-500/15 border-violet-500/40 hover:bg-violet-500/25'
                  }`}
                  onClick={(e) => {
                    e.stopPropagation();
                    setShowServicesPopover(!showServicesPopover);
                    setOpenPopover(null);
                  }}
                  title="Services"
                >
                  <Layers size={11} className="text-violet-300" />
                  <span className="text-violet-200 text-[10px] font-medium">{services.length}</span>
                </button>
              )}
            </div>
            <div className="flex items-center gap-3 ml-auto flex-shrink-0">
              {githubStatus && <GitHubBadge status={githubStatus} onClick={() => setShowGithubRuns(true)} />}
              {!project.is_background && (
                <a
                  href={`https://${project.custom_domain || `${project.id}.${domain}`}`}
                  target="_blank"
                  rel="noopener noreferrer"
                  className="text-slate-400 hover:text-sky-400 transition-colors"
                  title="Open app"
                >
                  <ExternalLink size={14} />
                </a>
              )}
            </div>
            {/* Services popover — below the title row */}
            {showServicesPopover && (
              <div
                ref={servicesRef}
                className="absolute left-0 right-0 top-full mt-1 z-20 bg-slate-800 border border-slate-700/70 rounded-md shadow-xl px-1 py-1"
              >
                {services.length === 0 ? (
                  <div className="px-3 py-2 text-xs text-slate-500">No services</div>
                ) : (
                  <>
                    {services.map((svc) => (
                      <div key={svc.service_name} className="flex items-center justify-between gap-2 px-3 py-1.5">
                        <div className="flex items-center gap-1.5 min-w-0">
                          <span
                            className={`w-1.5 h-1.5 rounded-full shrink-0 ${
                              svc.status === ProjectStatus.Completed
                                ? 'bg-sky-400'
                                : svc.status === ProjectStatus.Running
                                  ? 'bg-emerald-400'
                                  : 'bg-slate-600'
                            }`}
                          />
                          <span className="text-xs font-medium text-slate-300 truncate">{svc.service_name}</span>
                          {svc.is_public && (
                            <span className="text-[10px] px-1 py-0.5 rounded bg-sky-500/20 text-sky-400">public</span>
                          )}
                        </div>
                        <div className="flex items-center gap-2 shrink-0">
                          <span
                            className={`text-[10px] ${
                              svc.status === ProjectStatus.Completed
                                ? 'text-sky-400'
                                : svc.status === ProjectStatus.Running
                                  ? 'text-emerald-400'
                                  : 'text-slate-500'
                            }`}
                          >
                            {svc.status}
                          </span>
                          {svc.cpu_percent !== undefined && (
                            <span className="text-[10px] text-slate-500 font-mono">{svc.cpu_percent.toFixed(1)}%</span>
                          )}
                        </div>
                      </div>
                    ))}
                    <button
                      type="button"
                      onClick={(e) => {
                        e.stopPropagation();
                        setShowServicesPopover(false);
                        setShowServicesModal(true);
                      }}
                      className="w-full flex items-center justify-center gap-1.5 px-3 py-2 mt-0.5 text-[10px] font-medium text-violet-300 hover:bg-violet-500/10 rounded transition-colors cursor-pointer"
                    >
                      <Layers size={10} />
                      Explore services
                      <ChevronRight size={10} />
                    </button>
                  </>
                )}
              </div>
            )}
          </div>
          <p className="text-xs text-slate-500 truncate font-mono" title={primaryService?.image ?? ''}>
            {isMultiService
              ? `${shortImage(primaryService?.image ?? null)} +${services.length - 1}`
              : shortImage(primaryService?.image ?? null)}
            {isMultiService
              ? services.filter((s) => s.mapped_port && s.mapped_port > 0).length > 0
                ? ` | ports: ${services
                    .filter((s) => s.mapped_port && s.mapped_port > 0)
                    .map((s) => s.mapped_port)
                    .join(', ')}`
                : ''
              : primaryService?.mapped_port
                ? ` | port: ${primaryService.mapped_port}`
                : ''}
          </p>
          <div className="flex items-center gap-1.5 mt-1.5 text-[10px]">
            {demoEnabled ? (
              <>
                <span className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-full bg-violet-600/20 text-violet-300">
                  <FlaskConical size={10} />
                  Demo · {demoState?.config?.mode === 'session' ? 'Session' : 'Shared'}
                </span>
                <button
                  type="button"
                  onClick={(e) => {
                    e.stopPropagation();
                    setShowDemoSessions((v) => !v);
                  }}
                  title="Demo instances — edit/shared state and live sessions"
                  className="inline-flex items-center gap-0.5 px-1 py-0.5 rounded-full bg-slate-700/60 text-slate-400 hover:text-slate-200 cursor-pointer"
                >
                  <Users size={9} />
                </button>
                {demoState?.config?.mode === 'session' && (
                  <span className="text-slate-400">
                    {demoState.active_sessions ?? 0}/{demoState.config?.max_instances ?? 5} live
                  </span>
                )}
                {demoState?.config?.mode === 'shared' && demoState.config?.reset_interval_minutes && (
                  <span className="text-slate-400">
                    resets every {Math.round(demoState.config.reset_interval_minutes / 60)}h
                  </span>
                )}
              </>
            ) : (
              <>
                <span className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-full bg-slate-700/60 text-slate-400">
                  {project.is_background ? 'Background project' : 'Web app / HTTP API'}
                </span>
                {project.is_background ? (
                  <span className="text-slate-500">No managed URL</span>
                ) : (
                  <>
                    <span
                      className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded-full ${
                        autoStop ? 'bg-slate-700/60' : 'bg-slate-800/40'
                      }`}
                    >
                      <span className={`w-1.5 h-1.5 rounded-full ${autoStop ? 'bg-emerald-400' : 'bg-slate-600'}`} />
                      <span className="text-slate-400">Auto-stop{autoStop && ` · ${timeoutMins}m`}</span>
                    </span>
                    <span
                      className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded-full ${
                        autoStart ? 'bg-slate-700/60' : 'bg-slate-800/40'
                      }`}
                    >
                      <span className={`w-1.5 h-1.5 rounded-full ${autoStart ? 'bg-emerald-400' : 'bg-slate-600'}`} />
                      <span className="text-slate-400">Auto-start</span>
                    </span>
                  </>
                )}
              </>
            )}
          </div>
          {demoEnabled && showDemoSessions && (
            <DemoSessionsModal
              projectId={project.id}
              onChanged={refreshDemo}
              onClose={() => setShowDemoSessions(false)}
            />
          )}
        </div>
      </div>

      <StatsGrid stats={stats} isRunning={isRunning} setupStatus={setupStatus} />

      {/* Node */}
      <div className="mb-4 px-3 py-2 bg-slate-900/50 rounded-md flex items-center gap-2 min-w-0">
        <span className="text-[10px] uppercase tracking-wider text-slate-500 shrink-0">Node</span>
        {(() => {
          const targetId = project.node_id || 'local';
          const node = nodes.find((n) => n.id === targetId);
          if (!node) {
            return <span className="text-xs font-mono text-slate-400 truncate">{targetId}</span>;
          }
          return (
            <span className="text-xs font-mono text-slate-400 truncate" title={node.id}>
              {node.name}
            </span>
          );
        })()}
      </div>

      {/* Sleep + App + Services + Settings popovers */}
      <div className="relative mb-4">
        <div className="flex gap-2">
          {/* Sleep button — replaced by Demo while demo mode is on */}
          <div className="flex-1">
            {demoEnabled ? (
              openPopover === 'demo' ? (
                <DemoSettingsPopover
                  projectId={project.id}
                  domain={domain}
                  state={demoState ?? { enabled: true }}
                  onDemoChanged={refreshDemo}
                  onClose={() => setOpenPopover(null)}
                />
              ) : (
                <button
                  type="button"
                  onClick={() => setOpenPopover('demo')}
                  className="w-full flex items-center justify-between px-3 py-2 rounded-md border transition-colors cursor-pointer bg-slate-900/50 border-violet-500/40 text-violet-300 hover:bg-slate-900/80"
                >
                  <div className="flex items-center gap-1.5">
                    <FlaskConical size={12} />
                    <span className="text-[10px] uppercase tracking-wider">Demo</span>
                  </div>
                  <ChevronRight size={12} className="text-slate-500" />
                </button>
              )
            ) : openPopover === 'sleep' ? (
              <SleepPopover
                project={project}
                onChange={(as, tm, astart) => {
                  setAutoStop(as);
                  setTimeoutMins(tm);
                  setAutoStart(astart);
                }}
                onClose={() => setOpenPopover(null)}
              />
            ) : (
              <button
                type="button"
                onClick={() => setOpenPopover('sleep')}
                className="w-full flex items-center justify-between px-3 py-2 rounded-md border transition-colors cursor-pointer bg-slate-900/50 border-slate-700/50 text-slate-400 hover:bg-slate-900/80"
              >
                <div className="flex items-center gap-1.5">
                  <Moon size={12} />
                  <span className="text-[10px] uppercase tracking-wider">Sleep</span>
                </div>
                <ChevronRight size={12} className="text-slate-500" />
              </button>
            )}
          </div>

          {/* App Settings button */}
          <div className="flex-1">
            {openPopover === 'app' ? (
              <AppSettingsPopover
                project={project}
                service={primaryService}
                isStopping={isStopping}
                onRefresh={onRefresh}
                onClose={() => setOpenPopover(null)}
                onViewServices={() => setShowServicesModal(true)}
                onViewCompose={() => {
                  setOpenPopover(null);
                  setShowCompose(true);
                }}
              />
            ) : (
              <button
                type="button"
                onClick={() => setOpenPopover('app')}
                className="w-full flex items-center justify-between px-3 py-2 rounded-md border transition-colors cursor-pointer bg-slate-900/50 border-slate-700/50 text-slate-400 hover:bg-slate-900/80"
              >
                <div className="flex items-center gap-1.5">
                  <Terminal size={12} />
                  <span className="text-[10px] uppercase tracking-wider">App</span>
                </div>
                <ChevronRight size={12} className="text-slate-500" />
              </button>
            )}
          </div>

          {/* Settings gear button */}
          <div className="flex-none">
            {openPopover === 'settings' ? (
              <SettingsPopover
                project={project}
                domain={domain}
                services={services}
                dnsTarget={dnsTarget}
                projectName={projectName}
                projectDescription={projectDescription}
                customDomainInput={customDomainInput}
                settingsError={settingsError}
                customDomainSaving={customDomainSaving}
                canMigrate={
                  nodes.filter((n) => n.id !== (project.node_id || 'local') && n.status === 'online').length > 0
                }
                onOpenMigrate={() => setShowMigrate(true)}
                onOpenDuplicate={() => setShowDuplicate(true)}
                onOpenExport={() => setShowExport(true)}
                onProjectNameChange={setProjectName}
                onProjectDescriptionChange={setProjectDescription}
                onCustomDomainChange={setCustomDomainInput}
                onSettingsErrorChange={setSettingsError}
                onCustomDomainSavingChange={setCustomDomainSaving}
                onLinkGithub={() => {
                  setOpenPopover(null);
                  setShowGithubLink(true);
                }}
                onOpenGithubRuns={() => {
                  setOpenPopover(null);
                  setShowGithubRuns(true);
                }}
                onRefresh={onRefresh}
                demoEnabled={demoEnabled}
                onToggleDemo={(enabled) => {
                  putDemoConfig(project.id, { enabled, mode: 'shared' })
                    .then(() => {
                      showToast(
                        enabled
                          ? 'Demo mode enabled — defaults to Shared; open Demo on the card to configure'
                          : 'Demo mode disabled',
                        'success',
                      );
                      refreshDemo();
                    })
                    .catch((e) => showToast(e instanceof Error ? e.message : 'Failed to toggle demo mode'));
                }}
                onClose={() => {
                  setOpenPopover(null);
                  setProjectName(project.name ?? '');
                  setProjectDescription(project.description ?? '');
                  setCustomDomainInput(project.custom_domain ?? '');
                  setSettingsError(null);
                  setCustomDomainSaving(false);
                }}
              />
            ) : (
              <button
                type="button"
                onClick={() => setOpenPopover('settings')}
                className={`flex items-center justify-center px-2.5 py-2 rounded-md border transition-colors cursor-pointer ${
                  project.custom_domain || project.name
                    ? 'bg-slate-900/50 border-violet-500/20 text-violet-400 hover:bg-slate-900/80'
                    : 'bg-slate-900/50 border-slate-700/50 text-slate-400 hover:bg-slate-900/80'
                }`}
                title="Project settings"
              >
                <Settings size={12} />
              </button>
            )}
          </div>
        </div>
      </div>

      {/* Footer */}
      <div className="flex items-center justify-between">
        {project.is_background ? (
          // No routed traffic — a clock would never update.
          <span />
        ) : (
          <div className="flex items-center gap-1 text-[11px] text-slate-500">
            <Clock size={11} />
            <span>{timeAgo(project.last_active_at)}</span>
          </div>
        )}

        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => setShowLogs(true)}
            className="inline-flex items-center gap-1 p-1.5 rounded-md text-slate-500 hover:text-violet-400 hover:bg-violet-500/10 transition-colors cursor-pointer"
            title="Logs"
          >
            <ScrollText size={13} />
          </button>
          <div ref={actionsRef} className="relative">
            <button
              type="button"
              onClick={() => setShowActions(!showActions)}
              disabled={loading !== null || isStopping}
              className="inline-flex items-center gap-1 p-1.5 rounded-md text-slate-500 hover:text-slate-200 hover:bg-slate-800 transition-colors disabled:opacity-50 cursor-pointer"
              title="Actions"
            >
              {loading === 'redeploy' || loading === 'recreate' ? (
                <Loader2 size={13} className="animate-spin" />
              ) : (
                <MoreHorizontal size={13} />
              )}
            </button>
            {showActions && (
              <div className="absolute right-0 bottom-full mb-1 w-60 bg-slate-800 border border-slate-700/60 rounded-lg shadow-xl py-1 z-50">
                {(!isAwaitingSetup || isStaged) && (
                  <>
                    {!isAwaitingSetup && (
                      <button
                        type="button"
                        onClick={() => {
                          setShowActions(false);
                          if (isMultiService) {
                            setServiceSelectAction('redeploy');
                            setShowServiceSelectModal(true);
                          } else {
                            setShowRedeployModal(true);
                          }
                        }}
                        className="w-full flex items-center gap-2 px-3 py-2 text-xs text-slate-300 hover:bg-slate-700/50 transition-colors cursor-pointer"
                      >
                        <RotateCcw size={13} className="text-sky-400" />
                        <div className="text-left">
                          <div>Redeploy</div>
                          <div className="text-[10px] text-slate-500">Fetch new image &amp; restart</div>
                        </div>
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={() => {
                        setShowActions(false);
                        setShowEnv(true);
                      }}
                      className="w-full flex items-center gap-2 px-3 py-2 text-xs text-slate-300 hover:bg-slate-700/50 transition-colors cursor-pointer"
                    >
                      <FileKey2 size={13} className="text-amber-400" />
                      <div className="text-left">
                        <div>Environment</div>
                        <div className="text-[10px] text-slate-500">Runtime variables (write-only values)</div>
                      </div>
                    </button>
                    {!isAwaitingSetup && (
                      <button
                        type="button"
                        onClick={() => {
                          setShowActions(false);
                          if (isMultiService) {
                            setServiceSelectAction('recreate');
                            setShowServiceSelectModal(true);
                          } else {
                            handleAction('recreate', () =>
                              recreateProject(project.id).then((warnings) => {
                                onRefresh();
                                return warnings;
                              }),
                            );
                          }
                        }}
                        className="w-full flex items-center gap-2 px-3 py-2 text-xs text-slate-300 hover:bg-slate-700/50 transition-colors cursor-pointer"
                      >
                        <RefreshCw size={13} className="text-emerald-400" />
                        <div className="text-left">
                          <div>Restart</div>
                          <div className="text-[10px] text-slate-500">Reboot &amp; apply env changes</div>
                        </div>
                      </button>
                    )}
                    <div className="mx-2 my-1 border-t border-slate-700/50" />
                  </>
                )}
                <div className="px-3 py-2">
                  <div className="flex items-center justify-between mb-1.5">
                    <span className="text-[10px] text-slate-500">Env file on node:</span>
                    <button
                      type="button"
                      onClick={() => {
                        navigator.clipboard.writeText(`${projectsDir}/${project.id}/.env`);
                        setEnvCopied(true);
                        setTimeout(() => setEnvCopied(false), 1500);
                      }}
                      className="rounded text-slate-500 hover:text-slate-300 transition-colors flex cursor-pointer"
                    >
                      {envCopied ? (
                        <span className="text-[10px] text-emerald-400">Copied</span>
                      ) : (
                        <span className="p-0.5">
                          <Copy size={11} />
                        </span>
                      )}
                    </button>
                  </div>
                  <div className="bg-slate-900 rounded px-2 py-1.5 overflow-x-auto">
                    <input
                      readOnly
                      value={`${projectsDir}/${project.id}/.env`}
                      className="bg-transparent text-[11px] text-slate-300 font-mono w-full min-w-0 outline-none cursor-text"
                      onClick={(e) => (e.target as HTMLInputElement).select()}
                    />
                  </div>
                  {project.node_id &&
                    project.node_id !== 'local' &&
                    (() => {
                      const node = nodes.find((n) => n.id === project.node_id);
                      return node ? (
                        <div className="text-[10px] text-slate-600 mt-1.5 font-mono truncate">SSH → {node.host}</div>
                      ) : null;
                    })()}
                </div>
              </div>
            )}
          </div>
          {(isStopped || isStaged || isError) && (
            <button
              type="button"
              onClick={() => handleAction('start', () => startProject(project.id))}
              disabled={loading !== null}
              className="inline-flex items-center gap-1 px-2.5 py-1.5 rounded-md text-xs font-medium bg-emerald-500/10 text-emerald-400 hover:bg-emerald-500/20 transition-colors disabled:opacity-50 cursor-pointer"
              title="Start"
            >
              {loading === 'start' ? <Loader2 size={12} className="animate-spin" /> : <Play size={12} />}
              Start
            </button>
          )}
          {(isRunning || isDegraded) && loading !== 'stop' && (
            <button
              type="button"
              onClick={() => handleAction('stop', () => stopProject(project.id))}
              disabled={loading !== null}
              className="inline-flex items-center gap-1 px-2.5 py-1.5 rounded-md text-xs font-medium bg-amber-500/10 text-amber-400 hover:bg-amber-500/20 transition-colors disabled:opacity-50 cursor-pointer"
              title={isDegraded ? 'Stop remaining services' : 'Stop'}
            >
              <Square size={12} />
              Stop
            </button>
          )}
          {(isStopping || loading === 'stop') && (
            <span className="inline-flex items-center gap-1 px-2.5 py-1.5 rounded-md text-xs font-medium bg-orange-500/10 text-orange-400">
              <Loader2 size={12} className="animate-spin" />
              Stopping
            </span>
          )}

          {project.undoable && (
            <button
              type="button"
              onClick={handleUndoImport}
              disabled={loading !== null}
              className="inline-flex items-center gap-1 p-1.5 rounded-md text-slate-500 hover:text-amber-400 hover:bg-amber-500/10 transition-colors disabled:opacity-50 cursor-pointer"
              title="Undo import — rename containers back and remove the LiteBin project"
            >
              <Undo2 size={13} />
            </button>
          )}
          <button
            type="button"
            onClick={() => setShowDeleteConfirm(true)}
            disabled={loading !== null}
            className="inline-flex items-center gap-1 p-1.5 rounded-md text-slate-500 hover:text-red-400 hover:bg-red-500/10 transition-colors disabled:opacity-50 cursor-pointer"
            title="Delete"
          >
            <Trash2 size={13} />
          </button>
        </div>
      </div>
      {/* Node-offline overlay — freezes the card; only Details + Delete are reachable */}
      {nodeOffline && (
        <div className="absolute inset-0 z-30 flex flex-col items-center justify-center text-center px-5 bg-slate-900/80 backdrop-blur-sm rounded-lg">
          <div className="absolute top-3 left-4 right-4 flex items-center min-w-0">
            <span className="text-sm font-semibold text-slate-200 truncate" title={project.name || project.id}>
              {project.name || project.id}
            </span>
          </div>
          <WifiOff size={20} className="text-amber-400 mb-2" />
          <p className="text-sm font-semibold text-slate-100">Node offline</p>
          <p className="text-[11px] text-slate-400 mt-1 max-w-xs">
            This project&rsquo;s node is unreachable. Live data may be stale and no actions are available.
          </p>
          <div className="flex items-center gap-2 mt-4">
            <button
              type="button"
              onClick={() => setShowDetailsModal(true)}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium bg-slate-700 text-slate-200 hover:bg-slate-600 transition-colors cursor-pointer"
            >
              <Info size={12} />
              Details
            </button>
            <button
              type="button"
              onClick={() => setShowDeleteConfirm(true)}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium bg-red-600 text-white hover:bg-red-500 transition-colors cursor-pointer"
            >
              <Trash2 size={12} />
              Delete
            </button>
          </div>
        </div>
      )}

      {showEnv && (
        <EnvModal
          projectId={project.id}
          status={project.status}
          onRefresh={onRefresh}
          onClose={() => setShowEnv(false)}
        />
      )}

      {showGithubLink && (
        <GitHubRepoBrowser
          domain={domain}
          fixedProjectId={project.id}
          onClose={() => setShowGithubLink(false)}
          onLinked={onRefresh}
        />
      )}

      {showGithubRuns && (
        <GitHubRunsModal projectId={project.id} onRefresh={onRefresh} onClose={() => setShowGithubRuns(false)} />
      )}

      {showLogs && (
        <LogViewer
          projectId={project.id}
          services={services}
          status={effectiveStatus}
          onClose={() => setShowLogs(false)}
        />
      )}

      {/* Delete confirmation modal */}
      {showDeleteConfirm && (
        <DeleteConfirmModal
          project={project}
          nodeOffline={nodeOffline}
          isDeleting={loading === 'delete'}
          onConfirm={(volumes) =>
            handleAction('delete', () => deleteProject(project.id, volumes)).then(() => setShowDeleteConfirm(false))
          }
          onCancel={() => setShowDeleteConfirm(false)}
        />
      )}

      {/* Undo-import confirm */}
      {showUndoConfirm && (
        <ConfirmModal
          title={`Undo the import of "${project.name || project.id}"?`}
          body={`Containers are renamed back to their original names (they keep running), the managed network and the LiteBin project rows are removed. Changes made in LiteBin after the import are discarded.`}
          confirmLabel="Undo import"
          busy={loading === 'delete'}
          onConfirm={() => {
            setShowUndoConfirm(false);
            handleAction('delete', async () => {
              const summary = await undoImport(project.id);
              if (summary.warnings.length > 0) return summary.warnings;
              return undefined;
            });
          }}
          onCancel={() => setShowUndoConfirm(false)}
        />
      )}

      {/* Migration modal */}
      {showMigrate && (
        <MigrateModal
          projectId={project.id}
          projectName={project.name || project.id}
          currentNodeId={project.node_id || 'local'}
          nodes={nodes}
          sizeHint={primaryService?.disk_gb ? `${primaryService.disk_gb.toFixed(2)} GB on disk` : ''}
          serviceCount={services.length || 1}
          volumeCount={services.reduce((acc, s) => acc + (s.volumes?.length ?? 0), 0)}
          ephemeralGb={ephemeralGb}
          allowRawPorts={project.allow_raw_ports}
          absoluteBinds={absoluteBinds}
          domain={domain}
          onClose={() => setShowMigrate(false)}
          onStarted={() => onRefresh()}
          onSucceeded={() => setOpenPopover(null)}
        />
      )}

      {/* Duplication modal */}
      {showDuplicate && (
        <DuplicateModal
          projectId={project.id}
          projectName={project.name || project.id}
          currentNodeId={project.node_id || 'local'}
          nodes={nodes}
          sizeHint={primaryService?.disk_gb ? `${primaryService.disk_gb.toFixed(2)} GB on disk` : ''}
          serviceCount={services.length || 1}
          volumeCount={services.reduce((acc, s) => acc + (s.volumes?.length ?? 0), 0)}
          ephemeralGb={ephemeralGb}
          hasUploadedImage={primaryService?.image?.startsWith('sha256:') ?? false}
          allowRawPorts={project.allow_raw_ports}
          absoluteBinds={absoluteBinds}
          domain={domain}
          onClose={() => setShowDuplicate(false)}
          onStarted={() => onRefresh()}
          onSucceeded={() => setOpenPopover(null)}
        />
      )}

      {/* Export bundle modal */}
      {showExport && (
        <ExportModal
          projectId={project.id}
          projectName={project.name || project.id}
          volumeCount={services.reduce((acc, s) => acc + (s.volumes?.length ?? 0), 0)}
          ephemeralGb={ephemeralGb}
          onClose={() => setShowExport(false)}
          onSucceeded={() => setOpenPopover(null)}
        />
      )}

      {/* Read-only details modal (used when the node is offline) */}
      {showDetailsModal && (
        <ProjectDetailsModal project={project} nodes={nodes} onClose={() => setShowDetailsModal(false)} />
      )}

      {/* Read-only compose file (master copy, redacted) */}
      {showCompose && (
        <ComposeModal
          projectId={project.id}
          projectName={project.name || project.id}
          onClose={() => setShowCompose(false)}
        />
      )}

      {/* Redeploy modal from actions dropdown (uses project values) */}
      {showRedeployModal && (
        <RedeployModal
          project={project}
          appImage={primaryService?.image ?? ''}
          appPort={primaryService?.port ?? 3000}
          isStopping={isStopping}
          onRedeploy={handleActionsRedeploy}
          onCancel={() => setShowRedeployModal(false)}
        />
      )}

      {/* Service select modal for multi-service recreate/redeploy */}
      {showServiceSelectModal && (
        <ServiceSelectModal
          projectName={project.name || project.id}
          services={services}
          title={serviceSelectAction === 'redeploy' ? 'Redeploy services' : 'Restart services'}
          confirmLabel={serviceSelectAction === 'redeploy' ? 'Redeploy' : 'Restart'}
          showPullOption={serviceSelectAction === 'redeploy'}
          onConfirm={(selectedServices, pullImages) => {
            setShowServiceSelectModal(false);
            handleAction(serviceSelectAction === 'redeploy' ? 'redeploy' : 'recreate', () =>
              recreateProject(
                project.id,
                selectedServices,
                serviceSelectAction === 'redeploy' ? pullImages : undefined,
              ).then((warnings) => {
                onRefresh();
                return warnings;
              }),
            );
          }}
          onCancel={() => setShowServiceSelectModal(false)}
        />
      )}

      {showServicesModal && (
        <ServicesModal
          project={project}
          services={services}
          onClose={() => setShowServicesModal(false)}
          onRefresh={onRefresh}
        />
      )}
    </div>
  );
}
