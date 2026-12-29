import {
  ArrowRightLeft,
  Copy,
  ExternalLink,
  FileArchive,
  Loader2,
  Plus,
  Route,
  Settings,
  Trash2,
  X as XIcon,
} from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import {
  createProjectRoute,
  deleteProjectRoute,
  fetchGithubConnection,
  fetchProjectCapabilities,
  fetchProjectRoutes,
  getProjectGithubConfig,
  grantProjectCapabilities,
  type Project,
  type ProjectCapabilityStatus,
  type ProjectRoute,
  RouteType,
  revokeProjectCapability,
  type ServiceInfo,
  stripProjectHostPorts,
  updateProjectSettings,
} from '../../api';
import ConfirmModal from '../ConfirmModal';
import GithubMark from '../GithubMark';
import { useToast } from '../ToastContext';

interface SettingsPopoverProps {
  project: Project;
  domain: string;
  services: ServiceInfo[];
  dnsTarget: string;
  projectName: string;
  projectDescription: string;
  customDomainInput: string;
  settingsError: string | null;
  customDomainSaving: boolean;
  canMigrate: boolean;
  onOpenMigrate: () => void;
  onOpenDuplicate: () => void;
  onOpenExport: () => void;
  onProjectNameChange: (v: string) => void;
  onProjectDescriptionChange: (v: string) => void;
  onCustomDomainChange: (v: string) => void;
  onSettingsErrorChange: (v: string | null) => void;
  onCustomDomainSavingChange: (v: boolean) => void;
  onLinkGithub: () => void;
  onOpenGithubRuns: () => void;
  onRefresh: () => void;
  onClose: () => void;
  demoEnabled: boolean;
  onToggleDemo: (enabled: boolean) => void;
}

export default function SettingsPopover({
  project,
  domain,
  services,
  dnsTarget,
  projectName,
  projectDescription,
  customDomainInput,
  settingsError,
  customDomainSaving,
  canMigrate,
  onOpenMigrate,
  onOpenDuplicate,
  onOpenExport,
  onProjectNameChange,
  onProjectDescriptionChange,
  onCustomDomainChange,
  onSettingsErrorChange,
  onCustomDomainSavingChange,
  onLinkGithub,
  onOpenGithubRuns,
  onRefresh,
  onClose,
  demoEnabled,
  onToggleDemo,
}: SettingsPopoverProps) {
  const [settingsTab, setSettingsTab] = useState<'general' | 'routes' | 'capabilities'>('general');

  // Routes state
  const [routes, setRoutes] = useState<ProjectRoute[]>([]);
  const [routesLoading, setRoutesLoading] = useState(false);
  const [newRouteType, setNewRouteType] = useState<RouteType>(RouteType.Path);
  const [newRoutePath, setNewRoutePath] = useState('');
  const [newRouteSubdomain, setNewRouteSubdomain] = useState('');
  const [newRouteUpstream, setNewRouteUpstream] = useState('');
  const [newRoutePriority, setNewRoutePriority] = useState(100);
  const [addingRoute, setAddingRoute] = useState(false);
  const [deletingRouteId, setDeletingRouteId] = useState<string | null>(null);

  // Capabilities state
  const [capabilities, setCapabilities] = useState<ProjectCapabilityStatus[]>([]);
  const [capabilitiesLoading, setCapabilitiesLoading] = useState(false);
  const [capabilityActionId, setCapabilityActionId] = useState<string | null>(null);
  // Confirm-dialog payload replacing the native confirm() calls: the action
  // runs only after the styled modal is confirmed.
  const [pendingConfirm, setPendingConfirm] = useState<{
    title: string;
    body: string;
    confirmLabel: string;
    danger?: boolean;
    action: () => Promise<void>;
  } | null>(null);
  const [capabilityCatalogOpen, setCapabilityCatalogOpen] = useState(false);
  const [capabilitySearch, setCapabilitySearch] = useState('');

  const navigate = useNavigate();
  const [githubRepo, setGithubRepo] = useState<string | null | undefined>(undefined);

  useEffect(() => {
    getProjectGithubConfig(project.id)
      .then((cfg) => setGithubRepo(cfg.repo_full_name))
      .catch(() => setGithubRepo(null));
  }, [project.id]);

  const handleLinkGithub = async () => {
    try {
      const conn = await fetchGithubConnection();
      if (conn.connected) {
        onLinkGithub();
      } else {
        onClose();
        navigate('/settings/github');
      }
    } catch {
      onClose();
      navigate('/settings/github');
    }
  };

  const ref = useRef<HTMLDivElement>(null);
  const { showToast } = useToast();

  useEffect(() => {
    const handler = (e: MouseEvent) => {
      if (!ref.current || ref.current.contains(e.target as Node)) return;
      // Clicks inside a tool modal (migrate/duplicate/export) must not close
      // the popover behind it — the user returns to it when the modal closes.
      if ((e.target as HTMLElement).closest?.('[data-l8b-modal]')) return;
      onClose();
    };
    document.addEventListener('mousedown', handler);
    return () => document.removeEventListener('mousedown', handler);
  });

  const loadRoutes = useCallback(async () => {
    setRoutesLoading(true);
    try {
      const r = await fetchProjectRoutes(project.id);
      r.sort((a, b) => a.priority - b.priority);
      setRoutes(r);
    } catch (e) {
      showToast(e instanceof Error ? e.message : 'Failed to load routes');
    } finally {
      setRoutesLoading(false);
    }
  }, [project.id, showToast]);

  const loadCapabilities = useCallback(async () => {
    setCapabilitiesLoading(true);
    try {
      const caps = await fetchProjectCapabilities(project.id);
      setCapabilities(caps);
    } catch (e) {
      showToast(e instanceof Error ? e.message : 'Failed to load capabilities');
    } finally {
      setCapabilitiesLoading(false);
    }
  }, [project.id, showToast]);

  const handleAddRoute = async () => {
    if (newRouteType === RouteType.Path && !newRoutePath.trim()) return;
    if (newRouteType === RouteType.Alias && !newRouteSubdomain.trim()) return;
    if (!newRouteUpstream.trim()) return;
    setAddingRoute(true);
    try {
      await createProjectRoute(project.id, {
        route_type: newRouteType,
        path: newRouteType === RouteType.Path ? newRoutePath : undefined,
        subdomain: newRouteType === RouteType.Alias ? newRouteSubdomain : undefined,
        upstream: newRouteUpstream,
        priority: newRoutePriority,
      });
      setNewRoutePath('');
      setNewRouteSubdomain('');
      setNewRouteUpstream('');
      setNewRoutePriority(100);
      await loadRoutes();
      onRefresh();
    } catch (e) {
      showToast(e instanceof Error ? e.message : 'Failed to create route');
    } finally {
      setAddingRoute(false);
    }
  };

  const handleDeleteRoute = async (routeId: string) => {
    setDeletingRouteId(routeId);
    try {
      await deleteProjectRoute(project.id, routeId);
      await loadRoutes();
      onRefresh();
    } catch (e) {
      showToast(e instanceof Error ? e.message : 'Failed to delete route');
    } finally {
      setDeletingRouteId(null);
    }
  };

  const handleGrantCapability = (cap: ProjectCapabilityStatus) => {
    setPendingConfirm({
      title: `Grant "${cap.label}"?`,
      body: cap.requires_recreate ? 'It applies after the next restart.' : '',
      confirmLabel: 'Grant',
      action: async () => {
        setCapabilityActionId(cap.id);
        try {
          const updated = await grantProjectCapabilities(project.id, [cap.id]);
          setCapabilities(updated);
          showToast(`Granted ${cap.label}`, 'success');
          onRefresh();
        } catch (e) {
          showToast(e instanceof Error ? e.message : 'Failed to grant capability');
        } finally {
          setCapabilityActionId(null);
        }
      },
    });
  };

  const handleRevokeCapability = (cap: ProjectCapabilityStatus) => {
    setPendingConfirm({
      title: `Revoke "${cap.label}"?`,
      body: `The capability is removed from this project immediately.`,
      confirmLabel: 'Revoke',
      danger: true,
      action: async () => {
        setCapabilityActionId(cap.id);
        try {
          const updated = await revokeProjectCapability(project.id, cap.id);
          setCapabilities(updated);
          showToast(`Revoked ${cap.label}`, 'success');
          onRefresh();
        } catch (e) {
          showToast(e instanceof Error ? e.message : 'Failed to revoke capability');
        } finally {
          setCapabilityActionId(null);
        }
      },
    });
  };

  const handleStripHostPorts = () => {
    setPendingConfirm({
      title: 'Remove all host port bindings?',
      body: 'Services stay reachable inside the project — nothing outside the stack connects to those ports anyway.',
      confirmLabel: 'Remove host ports',
      danger: true,
      action: async () => {
        setCapabilityActionId('raw-ports');
        try {
          const updated = await stripProjectHostPorts(project.id);
          setCapabilities(updated);
          showToast('Host port bindings removed', 'success');
          onRefresh();
        } catch (e) {
          showToast(e instanceof Error ? e.message : 'Failed to remove host ports');
        } finally {
          setCapabilityActionId(null);
        }
      },
    });
  };

  // Load routes when switching to routes tab
  useEffect(() => {
    if (settingsTab === 'routes' && !project.is_background) {
      loadRoutes();
    }
  }, [settingsTab, project.is_background, loadRoutes]);

  // Load capabilities when switching to capabilities tab
  useEffect(() => {
    if (settingsTab === 'capabilities') {
      loadCapabilities();
    }
  }, [settingsTab, loadCapabilities]);

  const [saving, setSaving] = useState(false);

  const handleSaveNameDesc = async () => {
    onSettingsErrorChange(null);
    setSaving(true);
    try {
      await updateProjectSettings(project.id, {
        name: projectName,
        description: projectDescription,
      });
      showToast('Settings saved', 'success');
      onClose();
    } catch (e) {
      onSettingsErrorChange(e instanceof Error ? e.message : 'Failed to save');
      showToast(e instanceof Error ? e.message : 'Failed to save');
    } finally {
      setSaving(false);
    }
  };

  // Lenient paste cleanup: extract the bare host (strips scheme, userinfo,
  // path, port, trailing dots). Backend re-validates strictly.
  const normalizeCustomDomain = (raw: string): string => {
    const host = raw
      .trim()
      .toLowerCase()
      .replace(/^[a-z][a-z0-9+.-]*:\/\//, '')
      .split('/')[0]
      .split('?')[0]
      .split('#')[0];
    const noUserinfo = host.split('@').pop() ?? '';
    return noUserinfo.split(':')[0].replace(/\.+$/, '');
  };

  const handleSetCustomDomain = async () => {
    const d = normalizeCustomDomain(customDomainInput);
    if (!d) return;
    onCustomDomainSavingChange(true);
    onSettingsErrorChange(null);
    try {
      await updateProjectSettings(project.id, { custom_domain: d });
      onCustomDomainChange(d);
      onRefresh();
    } catch (e) {
      onSettingsErrorChange(e instanceof Error ? e.message : 'Failed to set domain');
      showToast(e instanceof Error ? e.message : 'Failed to set domain');
    } finally {
      onCustomDomainSavingChange(false);
    }
  };

  const handleRemoveCustomDomain = async () => {
    onCustomDomainSavingChange(true);
    onSettingsErrorChange(null);
    try {
      await updateProjectSettings(project.id, { custom_domain: '' });
      onCustomDomainChange('');
      onRefresh();
    } catch (e) {
      onSettingsErrorChange(e instanceof Error ? e.message : 'Failed to remove domain');
      showToast(e instanceof Error ? e.message : 'Failed to remove domain');
    } finally {
      onCustomDomainSavingChange(false);
    }
  };

  return (
    <div ref={ref}>
      <button
        type="button"
        onClick={(e) => e.stopPropagation()}
        className={`flex items-center justify-center px-2.5 py-2 rounded-md border transition-colors cursor-pointer ${'bg-slate-900/80 border-violet-500/40 text-slate-300'}`}
        title="Project settings"
      >
        <Settings size={12} />
      </button>
      <div className="absolute left-0 right-0 top-full mt-1 z-20 bg-slate-800 border border-slate-700/70 rounded-md shadow-xl px-3 py-3">
        {settingsError && (
          <div className="text-xs text-red-400 bg-red-500/10 border border-red-500/20 rounded px-2 py-1.5 -mx-3 -mt-1 mb-3">
            {settingsError}
          </div>
        )}
        {/* Tabs */}
        <div className="flex border-b border-slate-700/50 -mx-3 -mt-1 mb-3">
          <button
            type="button"
            onClick={() => setSettingsTab('general')}
            className={`flex-1 px-3 py-2 text-[10px] font-medium transition-colors cursor-pointer ${
              settingsTab === 'general'
                ? 'text-violet-300 border-b-2 border-violet-500'
                : 'text-slate-400 hover:text-slate-200'
            }`}
          >
            General
          </button>
          {!project.is_background && (
            <button
              type="button"
              onClick={() => setSettingsTab('routes')}
              className={`flex-1 px-3 py-2 text-[10px] font-medium transition-colors cursor-pointer ${
                settingsTab === 'routes'
                  ? 'text-violet-300 border-b-2 border-violet-500'
                  : 'text-slate-400 hover:text-slate-200'
              }`}
            >
              Routes
            </button>
          )}
          <button
            type="button"
            onClick={() => setSettingsTab('capabilities')}
            className={`flex-1 px-3 py-2 text-[10px] font-medium transition-colors cursor-pointer ${
              settingsTab === 'capabilities'
                ? 'text-violet-300 border-b-2 border-violet-500'
                : 'text-slate-400 hover:text-slate-200'
            }`}
          >
            Capabilities
          </button>
        </div>

        {settingsTab === 'general' && (
          <div className="space-y-3">
            <div className="rounded bg-slate-900/50 px-2 py-2">
              <div className="text-xs text-slate-300">
                {project.is_background ? 'Background project' : 'Web app / HTTP API'}
              </div>
              <div className="text-[10px] text-slate-500 mt-0.5">
                {project.is_background
                  ? 'No managed URL. This project stays running.'
                  : `Managed URL: ${project.id}.${domain}`}
              </div>
            </div>
            <div>
              <span className="text-xs text-slate-400 block mb-1.5">Project name</span>
              <input
                type="text"
                value={projectName}
                onChange={(e) => onProjectNameChange(e.target.value)}
                placeholder={project.id}
                className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
              />
            </div>
            <div>
              <span className="text-xs text-slate-400 block mb-1.5">Description</span>
              <input
                type="text"
                value={projectDescription}
                onChange={(e) => onProjectDescriptionChange(e.target.value)}
                placeholder="What this app does"
                className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
              />
            </div>

            <button
              type="button"
              onClick={handleSaveNameDesc}
              disabled={saving}
              className="w-full py-1.5 rounded text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 disabled:opacity-50 disabled:cursor-not-allowed transition-colors cursor-pointer"
            >
              {saving ? 'Saving...' : 'Save'}
            </button>

            {/* Demo mode — separate from the name/description Save above: the
                toggle applies immediately on its own. */}
            {!project.is_background && (
              <label className="flex items-center justify-between gap-2 cursor-pointer rounded bg-slate-900/50 px-2 py-2 border-t border-slate-700/50">
                <span className="text-xs text-slate-300">
                  Demo mode
                  <span className="block text-[10px] text-slate-500">
                    {demoEnabled
                      ? 'On — visitors get a self-cleaning demo; configure via the Demo button on the card'
                      : 'Share this app as a public try-it link (applies immediately)'}
                  </span>
                </span>
                <button
                  type="button"
                  role="switch"
                  aria-checked={demoEnabled}
                  onClick={() => onToggleDemo(!demoEnabled)}
                  className={`relative inline-flex h-4 w-7 shrink-0 items-center rounded-full transition-colors cursor-pointer ${demoEnabled ? 'bg-violet-500' : 'bg-slate-600'}`}
                >
                  <span
                    className={`inline-block h-3 w-3 transform rounded-full bg-white transition-transform ${demoEnabled ? 'translate-x-3.5' : 'translate-x-0.5'}`}
                  />
                </button>
              </label>
            )}

            {/* Custom domain */}
            {!project.is_background && (
              <div className="border-t border-slate-700/50 pt-3 space-y-2">
                <div className="text-[11px] text-slate-500">
                  Subdomain:{' '}
                  <span className="text-slate-300 font-mono">
                    {project.id}.{domain}
                  </span>
                </div>
                <div className="flex items-center gap-1.5">
                  <input
                    type="text"
                    value={customDomainInput}
                    onChange={(e) => onCustomDomainChange(e.target.value)}
                    placeholder="app.example.com"
                    className="flex-1 bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 font-mono placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
                  />
                  {project.custom_domain && (
                    <button
                      type="button"
                      onClick={handleRemoveCustomDomain}
                      disabled={customDomainSaving}
                      className="p-1.5 text-slate-400 hover:text-red-400 transition-colors cursor-pointer disabled:opacity-50"
                      title="Remove custom domain"
                    >
                      <XIcon size={14} />
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={handleSetCustomDomain}
                    disabled={customDomainSaving || !normalizeCustomDomain(customDomainInput)}
                    className="px-2.5 py-1.5 rounded text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 cursor-pointer"
                  >
                    {customDomainSaving ? <Loader2 size={12} className="animate-spin" /> : 'Set'}
                  </button>
                </div>
                {project.custom_domain && (
                  <div className="flex items-center gap-1 text-[10px] text-slate-600">
                    <span className="text-slate-500">Active:</span>
                    <span className="text-slate-400 font-mono">{project.custom_domain}</span>
                  </div>
                )}
                <div className="text-[10px] text-slate-600 space-y-0.5">
                  {(() => {
                    const cd = normalizeCustomDomain(customDomainInput) || project.custom_domain;
                    if (!cd) return null;
                    const target = `${project.id}.${domain}`;
                    // Both hosts of the www↔bare pair need records; the note marks
                    // the non-canonical one (it redirects to what you entered).
                    const bare = cd.startsWith('www.') && cd.slice(4).includes('.') ? cd.slice(4) : cd;
                    const www = `www.${bare}`;
                    const isApex = bare.split('.').length <= 2;
                    const mono = (s: string) => <span className="text-slate-400 font-mono">{s}</span>;
                    const redirected = cd === bare ? www : bare;
                    const note = (host: string) =>
                      host === redirected ? (
                        <span className="text-slate-500"> ({redirected === www ? 'www' : 'non-www'} redirect)</span>
                      ) : null;
                    return (
                      <>
                        <div>
                          {isApex ? (
                            <>
                              A record {mono(bare)} → {mono(dnsTarget || '{server IP}')}
                            </>
                          ) : (
                            <>
                              CNAME {mono(bare)} → {mono(target)}
                            </>
                          )}
                          {note(bare)}
                        </div>
                        <div>
                          CNAME {mono(www)} → {mono(target)}
                          {note(www)}
                        </div>
                      </>
                    );
                  })()}
                </div>
              </div>
            )}

            <div className="border-t border-slate-700/50 pt-3 space-y-2">
              <div className="text-xs text-slate-400">GitHub repo</div>
              {githubRepo === undefined ? (
                <div className="text-[11px] text-slate-500">Checking…</div>
              ) : githubRepo ? (
                <div className="flex items-center justify-between gap-2">
                  <span className="text-[11px] text-slate-300 font-mono truncate">{githubRepo}</span>
                  <button
                    type="button"
                    onClick={onOpenGithubRuns}
                    className="text-[11px] text-violet-400 hover:text-violet-300 transition-colors cursor-pointer shrink-0"
                  >
                    Runs
                  </button>
                </div>
              ) : (
                <button
                  type="button"
                  onClick={handleLinkGithub}
                  className="w-full py-1.5 rounded text-xs font-medium bg-slate-700 border border-slate-600 text-slate-200 hover:bg-slate-600 transition-colors cursor-pointer flex items-center justify-center gap-1.5"
                >
                  <GithubMark size={12} />
                  Link a repo
                </button>
              )}
            </div>

            {/* Tools */}
            <div className="border-t border-slate-700/50 pt-3 space-y-1.5">
              <div className="text-xs text-slate-400">Tools</div>
              <div className="grid grid-cols-3 gap-1.5">
                <button
                  type="button"
                  onClick={onOpenDuplicate}
                  title="Copy this project to a new id (staging copy)"
                  className="flex flex-col items-center gap-1 py-2 rounded text-[10px] font-medium bg-slate-800/60 border border-slate-700/50 text-slate-300 hover:border-sky-500/40 hover:text-sky-300 transition-colors cursor-pointer"
                >
                  <Copy size={13} />
                  Duplicate
                </button>
                <button
                  type="button"
                  onClick={onOpenExport}
                  title="Downloadable / scp-able full backup bundle"
                  className="flex flex-col items-center gap-1 py-2 rounded text-[10px] font-medium bg-slate-800/60 border border-slate-700/50 text-slate-300 hover:border-teal-500/40 hover:text-teal-300 transition-colors cursor-pointer"
                >
                  <FileArchive size={13} />
                  Export
                </button>
                <button
                  type="button"
                  onClick={onOpenMigrate}
                  disabled={!canMigrate}
                  title={canMigrate ? 'Move this project to another node' : 'No other online nodes'}
                  className="flex flex-col items-center gap-1 py-2 rounded text-[10px] font-medium bg-slate-800/60 border border-slate-700/50 text-slate-300 hover:border-violet-500/40 hover:text-violet-300 transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-not-allowed"
                >
                  <ArrowRightLeft size={13} />
                  Migrate
                </button>
              </div>
            </div>
          </div>
        )}

        {settingsTab === 'routes' && !project.is_background && (
          <div className="space-y-3">
            {routesLoading ? (
              <div className="flex items-center justify-center py-4">
                <Loader2 size={16} className="animate-spin text-slate-500" />
              </div>
            ) : routes.length === 0 ? (
              <div className="text-center py-1">
                <Route size={20} className="mx-auto text-slate-600 mb-2" />
                <p className="text-xs text-slate-500">No custom routes configured</p>
              </div>
            ) : (
              <div className="space-y-1.5">
                {routes.map((route) => (
                  <div key={route.id} className="bg-slate-900/50 rounded px-2 py-1.5">
                    <div className="flex items-center gap-2">
                      <span
                        className={`text-[9px] px-1.5 py-0.5 rounded font-medium shrink-0 ${
                          route.route_type === RouteType.Path
                            ? 'bg-sky-500/15 text-sky-400'
                            : 'bg-violet-500/15 text-violet-400'
                        }`}
                      >
                        {route.route_type === RouteType.Path ? 'PATH' : 'ALIAS'}
                      </span>
                      {route.route_type === RouteType.Path ? (
                        <>
                          <span className="text-xs text-slate-300 font-mono truncate min-w-0">{route.path}</span>
                          <span
                            className="text-[10px] text-slate-500 font-mono truncate min-w-0"
                            title={route.upstream}
                          >
                            {route.upstream}
                          </span>
                        </>
                      ) : (
                        <>
                          <span className="text-xs text-slate-300 font-mono truncate min-w-0">{route.subdomain}</span>
                          <span className="text-[10px] text-slate-600">→</span>
                          <span
                            className="text-[10px] text-slate-500 font-mono truncate min-w-0"
                            title={route.upstream}
                          >
                            {route.upstream}
                          </span>
                        </>
                      )}
                      <button
                        type="button"
                        onClick={() => handleDeleteRoute(route.id)}
                        disabled={deletingRouteId === route.id}
                        className="p-1 text-slate-500 hover:text-red-400 transition-colors cursor-pointer disabled:opacity-50 shrink-0 ml-auto"
                      >
                        {deletingRouteId === route.id ? (
                          <Loader2 size={11} className="animate-spin" />
                        ) : (
                          <Trash2 size={11} />
                        )}
                      </button>
                    </div>
                    {route.route_type === RouteType.Alias && route.subdomain && (
                      <div className="flex items-center gap-2 text-[10px] text-slate-500 mt-1">
                        <span className="text-[10px] px-1.5 py-0.5 rounded font-medium bg-amber-500/15 text-amber-400">
                          P{route.priority}
                        </span>
                        <a
                          href={`https://${route.subdomain}.${domain}`}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="flex items-center gap-1 font-mono hover:text-sky-400 transition-colors"
                        >
                          {route.subdomain}.{domain}
                          <ExternalLink size={10} />
                        </a>
                      </div>
                    )}
                  </div>
                ))}
              </div>
            )}

            {/* Add route form */}
            <div className="border-t border-slate-700/50 pt-3 space-y-2">
              <div className="text-[11px] text-slate-500">Add route</div>
              {/* Type toggle */}
              <div className="flex gap-1">
                <button
                  type="button"
                  onClick={() => setNewRouteType(RouteType.Path)}
                  className={`flex-1 py-1.5 rounded text-[10px] font-medium transition-colors cursor-pointer ${
                    newRouteType === RouteType.Path
                      ? 'bg-sky-500/20 text-sky-400'
                      : 'bg-slate-900/50 text-slate-500 hover:text-slate-300'
                  }`}
                >
                  Path
                </button>
                <button
                  type="button"
                  onClick={() => setNewRouteType(RouteType.Alias)}
                  className={`flex-1 py-1.5 rounded text-[10px] font-medium transition-colors cursor-pointer ${
                    newRouteType === RouteType.Alias
                      ? 'bg-violet-500/20 text-violet-400'
                      : 'bg-slate-900/50 text-slate-500 hover:text-slate-300'
                  }`}
                >
                  Alias
                </button>
              </div>
              {newRouteType === RouteType.Path ? (
                <input
                  type="text"
                  value={newRoutePath}
                  onChange={(e) => setNewRoutePath(e.target.value)}
                  placeholder="/api/*"
                  className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 font-mono placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
                />
              ) : (
                <div>
                  <input
                    type="text"
                    value={newRouteSubdomain}
                    onChange={(e) => setNewRouteSubdomain(e.target.value)}
                    placeholder="api"
                    className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 font-mono placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
                  />
                  {newRouteSubdomain && (
                    <div className="text-[10px] text-slate-600 mt-1 font-mono">
                      {newRouteSubdomain}.{project.id}.{domain} &middot; {newRouteSubdomain}.{domain}
                    </div>
                  )}
                </div>
              )}
              <input
                type="text"
                value={newRouteUpstream}
                onChange={(e) => setNewRouteUpstream(e.target.value)}
                placeholder="litebin-myapp-api:3001"
                className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 font-mono placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
              />
              {services.length > 0 && (
                <div className="flex flex-col items-end gap-1">
                  {services
                    .map((s) => ({
                      s,
                      ports: s.ports && s.ports.length > 0 ? s.ports : s.port != null ? [s.port] : [],
                    }))
                    .filter(({ ports }) => ports.length > 0)
                    .map(({ s, ports }) => (
                      <div key={s.service_name} className="flex items-center gap-1">
                        <span className="text-[9px] text-slate-600 font-mono">{s.service_name}</span>
                        {ports.map((p) => (
                          <button
                            key={p}
                            type="button"
                            onClick={() => setNewRouteUpstream(`litebin-${project.id}.${s.service_name}:${p}`)}
                            className="px-1.5 py-0.5 rounded text-[9px] bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors cursor-pointer"
                            title={`${s.service_name}:${p}`}
                          >
                            {p}
                          </button>
                        ))}
                      </div>
                    ))}
                </div>
              )}
              <div className="flex items-center gap-2">
                <span className="text-[10px] text-slate-500 shrink-0">Priority</span>
                <input
                  type="number"
                  value={newRoutePriority}
                  onChange={(e) => setNewRoutePriority(Number(e.target.value))}
                  className="w-16 bg-slate-700 border border-slate-600 rounded px-2 py-1 text-xs text-slate-200 text-right focus:outline-none focus:border-violet-500"
                />
                <button
                  type="button"
                  onClick={handleAddRoute}
                  disabled={
                    addingRoute ||
                    !newRouteUpstream.trim() ||
                    (newRouteType === RouteType.Path && !newRoutePath.trim()) ||
                    (newRouteType === RouteType.Alias && !newRouteSubdomain.trim())
                  }
                  className="ml-auto inline-flex items-center gap-1 px-2.5 py-1.5 rounded text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 cursor-pointer"
                >
                  {addingRoute ? (
                    <Loader2 size={11} className="animate-spin" />
                  ) : (
                    <>
                      <Plus size={11} /> Add
                    </>
                  )}
                </button>
              </div>
            </div>
          </div>
        )}

        {settingsTab === 'capabilities' && (
          <div className="space-y-3">
            {capabilitiesLoading ? (
              <div className="flex items-center justify-center py-4">
                <Loader2 size={16} className="animate-spin text-slate-500" />
              </div>
            ) : (
              (() => {
                const requested = capabilities.filter((c) => c.requested_reason);
                const grantedExtra = capabilities.filter((c) => c.granted && !c.requested_reason);
                const catalog = capabilities.filter((c) => !c.requested_reason && !c.granted);
                const q = capabilitySearch.trim().toLowerCase();
                const catalogFiltered = q
                  ? catalog.filter(
                      (c) =>
                        c.label.toLowerCase().includes(q) ||
                        c.id.toLowerCase().includes(q) ||
                        c.description.toLowerCase().includes(q),
                    )
                  : catalog;

                // Staged projects say "grant, then start"; running ones "applies after restart".
                const notStarted = project.status === 'unconfigured' || project.status === 'pending';

                const renderCap = (cap: ProjectCapabilityStatus, opts?: { showReason?: boolean }) => (
                  <div key={cap.id} className="bg-slate-900/50 rounded px-2.5 py-2 space-y-1.5">
                    <div className="flex items-start justify-between gap-2">
                      <div className="flex items-center gap-1.5 flex-wrap">
                        <span className="text-xs text-slate-200 font-medium">{cap.label}</span>
                        {cap.granted ? (
                          <span className="text-[9px] px-1.5 py-0.5 rounded font-medium bg-emerald-500/15 text-emerald-400">
                            Granted
                          </span>
                        ) : cap.requested_reason ? (
                          <span className="text-[9px] px-1.5 py-0.5 rounded font-medium bg-amber-500/15 text-amber-400">
                            Needed
                          </span>
                        ) : null}
                      </div>
                      {cap.granted ? (
                        <button
                          type="button"
                          onClick={() => handleRevokeCapability(cap)}
                          disabled={capabilityActionId === cap.id}
                          className="shrink-0 px-2 py-1 rounded text-[10px] font-medium bg-slate-700 text-slate-300 hover:bg-red-500/20 hover:text-red-300 transition-colors disabled:opacity-50 cursor-pointer"
                        >
                          {capabilityActionId === cap.id ? <Loader2 size={11} className="animate-spin" /> : 'Revoke'}
                        </button>
                      ) : (
                        <button
                          type="button"
                          onClick={() => handleGrantCapability(cap)}
                          disabled={capabilityActionId === cap.id}
                          className="shrink-0 px-2 py-1 rounded text-[10px] font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 cursor-pointer"
                        >
                          {capabilityActionId === cap.id ? <Loader2 size={11} className="animate-spin" /> : 'Grant'}
                        </button>
                      )}
                    </div>
                    <details className="w-full">
                      <summary className="text-[10px] text-slate-500 cursor-pointer select-none hover:text-slate-400">
                        Details
                      </summary>
                      <p className="text-[11px] text-slate-400 mt-1">
                        <span className="text-slate-500">What it does:</span> {cap.description}
                      </p>
                      {opts?.showReason && cap.requested_reason && (
                        <p className="text-[10px] text-amber-300/80 mt-1">
                          <span className="text-slate-500">Why it's needed:</span> {cap.requested_reason}
                        </p>
                      )}
                      {cap.risk && (
                        <p className="text-[10px] text-amber-400/80 mt-1">
                          <span className="text-slate-500">Risk:</span> {cap.risk}
                        </p>
                      )}
                      {cap.requires_recreate && (
                        <p className="text-[10px] text-slate-500 mt-1">
                          {notStarted && !cap.granted
                            ? 'Grant, then start the project'
                            : 'Applies after the next restart'}
                        </p>
                      )}
                    </details>
                    {cap.id === 'raw-ports' && cap.requested_reason && (
                      <button
                        type="button"
                        onClick={handleStripHostPorts}
                        disabled={capabilityActionId === 'raw-ports'}
                        className="w-full px-2 py-1 rounded text-[10px] font-medium bg-slate-700/70 text-amber-200 hover:bg-slate-700 transition-colors disabled:opacity-50 cursor-pointer"
                      >
                        {capabilityActionId === 'raw-ports' ? (
                          <Loader2 size={11} className="animate-spin" />
                        ) : (
                          'Remove host ports instead'
                        )}
                      </button>
                    )}
                  </div>
                );

                return (
                  <div className="space-y-3">
                    <div className="space-y-2">
                      <p className="text-[10px] font-medium text-slate-500 uppercase tracking-wide">
                        Needed by your compose
                      </p>
                      {requested.length === 0 ? (
                        <p className="text-[11px] text-slate-500 px-0.5">
                          Nothing needed — this project runs with the default settings.
                        </p>
                      ) : (
                        requested.map((cap) => renderCap(cap, { showReason: true }))
                      )}
                    </div>

                    {grantedExtra.length > 0 && (
                      <div className="space-y-2">
                        <p className="text-[10px] font-medium text-slate-500 uppercase tracking-wide">
                          Granted (not needed right now)
                        </p>
                        {grantedExtra.map((cap) => renderCap(cap))}
                      </div>
                    )}

                    {catalog.length > 0 && (
                      <details
                        open={capabilityCatalogOpen}
                        onToggle={(e) => setCapabilityCatalogOpen((e.target as HTMLDetailsElement).open)}
                        className="rounded border border-slate-700/50 bg-slate-900/30"
                      >
                        <summary className="px-2.5 py-2 text-[11px] text-slate-400 cursor-pointer select-none">
                          Browse other capabilities
                          <span className="ml-1 opacity-60">({catalog.length})</span>
                        </summary>
                        <div className="px-2.5 pb-2.5 space-y-2 border-t border-slate-700/40 pt-2">
                          <input
                            type="search"
                            value={capabilitySearch}
                            onChange={(e) => setCapabilitySearch(e.target.value)}
                            placeholder="Search capabilities…"
                            className="w-full px-2 py-1.5 rounded bg-slate-900/60 border border-slate-700/50 text-[11px] text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50"
                          />
                          {catalogFiltered.length === 0 ? (
                            <p className="text-[11px] text-slate-500">No matches</p>
                          ) : (
                            catalogFiltered.map((cap) => renderCap(cap))
                          )}
                        </div>
                      </details>
                    )}
                  </div>
                );
              })()
            )}
          </div>
        )}
        {pendingConfirm && (
          <ConfirmModal
            title={pendingConfirm.title}
            body={pendingConfirm.body}
            confirmLabel={pendingConfirm.confirmLabel}
            danger={pendingConfirm.danger}
            busy={capabilityActionId !== null}
            onConfirm={() => {
              const action = pendingConfirm.action;
              setPendingConfirm(null);
              action();
            }}
            onCancel={() => setPendingConfirm(null)}
          />
        )}
      </div>
    </div>
  );
}
