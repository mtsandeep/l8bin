import {
  ChevronDown,
  ChevronUp,
  Container,
  HardDrive,
  KeyRound,
  LogOut,
  MemoryStick,
  Plus,
  RefreshCw,
  Search,
  Server,
  Settings,
  User,
  X,
} from 'lucide-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useLocation, useNavigate } from 'react-router-dom';
import { formatBytes, NodeStatus, type Project, ProjectStatus } from '../api';
import { useGithubStatus } from '../hooks/useGithubStatus';
import { useHomeData } from '../hooks/useHomeData';
import { useNodes } from '../hooks/useNodes';
import { useSettings } from '../hooks/useSettings';
import { useAuth } from './AuthContext';
import ChangePasswordModal from './ChangePasswordModal';
import DeployForm from './DeployForm';
import ProjectCard from './ProjectCard';

export default function HomePage() {
  const { user, logout } = useAuth();
  const navigate = useNavigate();
  const location = useLocation();
  const refreshKey = (location.state as { refresh?: number } | null)?.refresh;

  const { projects, stats, systemStats, loading, loadProjectsAndStats } = useHomeData(user, refreshKey);
  const { domain, projectsDir, dnsTarget } = useSettings(user);
  const { nodes } = useNodes(user);
  const githubStatus = useGithubStatus();

  const [statusFilter, setStatusFilter] = useState<ProjectStatus | 'offline' | 'demo' | null>(null);
  const [nodeFilter, setNodeFilter] = useState<string>('all');
  const [search, setSearch] = useState('');
  const [stackExpanded, setStackExpanded] = useState(false);
  const [showDeploy, setShowDeploy] = useState(false);

  const [showChangePassword, setShowChangePassword] = useState(false);
  const [showUserMenu, setShowUserMenu] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const refreshTimerRef = useRef<number | null>(null);
  const userMenuRefMobile = useRef<HTMLDivElement>(null);
  const userMenuRefDesktop = useRef<HTMLDivElement>(null);

  useEffect(() => {
    return () => {
      if (refreshTimerRef.current !== null) {
        window.clearTimeout(refreshTimerRef.current);
      }
    };
  }, []);

  const handleRefresh = async () => {
    if (refreshing) return;
    setRefreshing(true);
    const startedAt = Date.now();
    try {
      await loadProjectsAndStats();
    } finally {
      // Tailwind's `animate-spin` is 1s per rotation; keep spinning at least 1 full turn.
      const remaining = 1000 - (Date.now() - startedAt);
      if (remaining > 0) {
        refreshTimerRef.current = window.setTimeout(() => {
          refreshTimerRef.current = null;
          setRefreshing(false);
        }, remaining);
      } else {
        setRefreshing(false);
      }
    }
  };

  // Close user menu on outside click
  useEffect(() => {
    const handler = (e: MouseEvent) => {
      const mobileEl = userMenuRefMobile.current;
      const desktopEl = userMenuRefDesktop.current;
      const target = e.target as unknown as globalThis.Node;
      if (mobileEl?.contains(target)) return;
      if (desktopEl?.contains(target)) return;
      setShowUserMenu(false);
    };
    document.addEventListener('mousedown', handler);
    return () => document.removeEventListener('mousedown', handler);
  }, []);

  const running = projects.filter((p) => p.status === ProjectStatus.Running).length;
  const stopped = projects.filter((p) => p.status === ProjectStatus.Stopped).length;
  const stopping = projects.filter((p) => p.status === ProjectStatus.Stopping).length;

  // "offline" is a node-level state, not a project status: a project counts as
  // offline when it sits on a remote node that is currently not online.
  const nodeById = useMemo(() => new Map(nodes.map((n) => [n.id, n])), [nodes]);
  const isOffline = (p: Project) => {
    const nid = p.node_id;
    if (!nid || nid === 'local') return false;
    const node = nodeById.get(nid);
    return !!node && node.status !== NodeStatus.Online;
  };
  const offline = projects.filter(isOffline).length;
  const demos = projects.filter((p) => p.demo_mode).length;

  const sortedProjects = [...projects].sort((a, b) => a.id.localeCompare(b.id));
  const query = search.trim().toLowerCase();
  const matchesSearch = (p: Project) =>
    p.id.toLowerCase().includes(query) || (p.name ?? '').toLowerCase().includes(query);
  const matchesNode = (p: Project) => nodeFilter === 'all' || (p.node_id ?? 'local') === nodeFilter;
  const filteredProjects = (
    statusFilter
      ? statusFilter === 'offline'
        ? sortedProjects.filter(isOffline)
        : statusFilter === 'demo'
          ? sortedProjects.filter((p) => p.demo_mode)
          : sortedProjects.filter((p) => p.status === statusFilter)
      : sortedProjects
  )
    .filter(matchesNode)
    .filter(matchesSearch);

  return (
    <div className="flex-1 bg-slate-950 text-slate-200">
      {/* Header */}
      <header className="border-b border-slate-800/80 bg-slate-900/50 backdrop-blur-md sticky top-0 z-40">
        <div className="max-w-6xl mx-auto px-4 sm:px-6 py-3 sm:py-4 flex flex-col gap-2 sm:flex-row sm:items-center">
          {/* Mobile: logo left, user right. Desktop: logo left. */}
          <div className="flex items-center justify-between sm:justify-start sm:gap-3">
            <div className="flex items-center gap-3">
              <img src="/logo.svg" alt="" className="h-8 w-auto" style={{ height: 32 }} />
              <div>
                <h1 className="text-base font-semibold text-slate-100 leading-none">LiteBin</h1>
                <p className="text-[11px] text-slate-500 mt-0.5">Container Dashboard</p>
              </div>
            </div>
            {/* User dropdown — mobile only here */}
            <div className="relative sm:hidden" ref={userMenuRefMobile}>
              <button
                type="button"
                onClick={() => setShowUserMenu(!showUserMenu)}
                className="flex items-center gap-2 px-3 py-1.5 rounded-lg bg-slate-800/50 border border-slate-700/50 hover:border-slate-600/50 transition-colors cursor-pointer"
              >
                <User size={14} className="text-slate-400" />
                <span className="text-xs text-slate-300">{user?.username}</span>
                {user?.is_admin && (
                  <span className="text-[10px] px-1.5 py-0.5 rounded bg-violet-500/20 text-violet-400">admin</span>
                )}
                <ChevronDown size={12} className="text-slate-500" />
              </button>
              {showUserMenu && (
                <div className="absolute right-0 mt-1 w-44 bg-slate-800 border border-slate-700/50 rounded-lg shadow-xl py-1 z-50">
                  <button
                    type="button"
                    onClick={() => {
                      setShowUserMenu(false);
                      setShowChangePassword(true);
                    }}
                    className="w-full flex items-center gap-2 px-3 py-2 text-xs text-slate-300 hover:bg-slate-700/50 transition-colors cursor-pointer"
                  >
                    <KeyRound size={14} className="text-slate-400" />
                    Change Password
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      setShowUserMenu(false);
                      logout();
                    }}
                    className="w-full flex items-center gap-2 px-3 py-2 text-xs text-rose-400 hover:bg-rose-500/10 transition-colors cursor-pointer"
                  >
                    <LogOut size={14} />
                    Logout
                  </button>
                </div>
              )}
            </div>
          </div>

          {/* Desktop: profile + action buttons pushed to right */}
          <div className="flex items-center justify-end gap-3 sm:ml-auto">
            {/* User dropdown — desktop only */}
            <div className="relative hidden sm:block" ref={userMenuRefDesktop}>
              <button
                type="button"
                onClick={() => setShowUserMenu(!showUserMenu)}
                className="flex items-center gap-2 px-3 py-1.5 rounded-lg bg-slate-800/50 border border-slate-700/50 hover:border-slate-600/50 transition-colors cursor-pointer"
              >
                <User size={14} className="text-slate-400" />
                <span className="text-xs text-slate-300">{user?.username}</span>
                {user?.is_admin && (
                  <span className="text-[10px] px-1.5 py-0.5 rounded bg-violet-500/20 text-violet-400">admin</span>
                )}
                <ChevronDown size={12} className="text-slate-500" />
              </button>
              {showUserMenu && (
                <div className="absolute right-0 mt-1 w-44 bg-slate-800 border border-slate-700/50 rounded-lg shadow-xl py-1 z-50">
                  <button
                    type="button"
                    onClick={() => {
                      setShowUserMenu(false);
                      setShowChangePassword(true);
                    }}
                    className="w-full flex items-center gap-2 px-3 py-2 text-xs text-slate-300 hover:bg-slate-700/50 transition-colors cursor-pointer"
                  >
                    <KeyRound size={14} className="text-slate-400" />
                    Change Password
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      setShowUserMenu(false);
                      logout();
                    }}
                    className="w-full flex items-center gap-2 px-3 py-2 text-xs text-rose-400 hover:bg-rose-500/10 transition-colors cursor-pointer"
                  >
                    <LogOut size={14} />
                    Logout
                  </button>
                </div>
              )}
            </div>
            <button
              type="button"
              onClick={() => navigate('/manage/nodes')}
              className="p-2 rounded-lg text-slate-400 hover:text-slate-200 hover:bg-slate-800 transition-colors"
              title="Agents"
            >
              <Server size={16} />
            </button>
            {user?.is_admin && (
              <button
                type="button"
                onClick={() => navigate('/settings/general')}
                className="p-2 rounded-lg text-slate-400 hover:text-violet-400 hover:bg-violet-500/10 transition-colors"
                title="Global Settings"
              >
                <Settings size={16} />
              </button>
            )}
            <button
              type="button"
              onClick={() => setShowDeploy(true)}
              className="inline-flex items-center gap-1.5 px-3.5 py-2 rounded-lg text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors cursor-pointer"
            >
              <Plus size={14} />
              Deploy
            </button>
          </div>
        </div>
      </header>

      {/* Stack services RAM / disk bar */}
      {systemStats.length > 0 &&
        (() => {
          const totalRam = systemStats.reduce((sum, s) => sum + s.memory_usage, 0);
          const totalDisk = systemStats.reduce((sum, s) => sum + s.disk_usage, 0);
          return (
            <div className="border-b border-slate-800/60 bg-slate-900/30">
              {/* Desktop: single row */}
              <div className="hidden md:flex max-w-6xl mx-auto px-6 py-2 items-center gap-5 text-[11px]">
                <div className="flex items-center gap-1.5">
                  <span className="text-slate-400 font-medium">total</span>
                  <MemoryStick size={11} className="text-slate-500" />
                  <span className="text-slate-200 font-medium">{formatBytes(totalRam)}</span>
                  <HardDrive size={11} className="text-slate-500" />
                  <span className="text-slate-400">{formatBytes(totalDisk)}</span>
                </div>
                <span className="text-slate-700">|</span>
                {systemStats.map((s) => (
                  <div key={s.name} className="flex items-center gap-1.5">
                    <span className="text-slate-500">{s.name}</span>
                    <MemoryStick size={11} className="text-slate-600" />
                    <span className="text-slate-300">{formatBytes(s.memory_usage)}</span>
                    <HardDrive size={11} className="text-slate-600" />
                    <span className="text-slate-500">{formatBytes(s.disk_usage)}</span>
                  </div>
                ))}
              </div>
              {/* Mobile: total row + expandable services */}
              <div className="md:hidden px-4 py-2 text-[11px]">
                <div className="flex items-center justify-between">
                  <div className="flex items-center gap-1.5">
                    <span className="text-slate-400 font-medium">total</span>
                    <MemoryStick size={11} className="text-slate-500" />
                    <span className="text-slate-200 font-medium">{formatBytes(totalRam)}</span>
                    <HardDrive size={11} className="text-slate-500" />
                    <span className="text-slate-400">{formatBytes(totalDisk)}</span>
                  </div>
                  <button
                    type="button"
                    onClick={() => setStackExpanded(!stackExpanded)}
                    className="p-1 text-slate-500 hover:text-slate-300 transition-colors cursor-pointer"
                  >
                    {stackExpanded ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
                  </button>
                </div>
                {stackExpanded && (
                  <div className="flex flex-col gap-1.5 mt-1.5 pt-1.5 border-t border-slate-800/60">
                    {systemStats.map((s) => (
                      <div key={s.name} className="flex items-center gap-1.5">
                        <span className="text-slate-500">{s.name}</span>
                        <MemoryStick size={11} className="text-slate-600" />
                        <span className="text-slate-300">{formatBytes(s.memory_usage)}</span>
                        <HardDrive size={11} className="text-slate-600" />
                        <span className="text-slate-500">{formatBytes(s.disk_usage)}</span>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </div>
          );
        })()}

      <main className="max-w-6xl mx-auto px-6 py-6">
        {/* Stats bar */}
        <div className="flex items-center gap-4 mb-6 flex-wrap">
          <div className="flex items-center gap-4 text-xs text-slate-500">
            <span>
              <span className="text-slate-300 font-medium">{projects.length}</span> total
            </span>
            <button
              type="button"
              onClick={() => setStatusFilter(statusFilter === ProjectStatus.Running ? null : ProjectStatus.Running)}
              className={`hover:underline cursor-pointer ${statusFilter === ProjectStatus.Running ? 'underline' : ''}`}
            >
              <span className="text-emerald-400 font-medium">{running}</span> running
            </button>
            <button
              type="button"
              onClick={() => setStatusFilter(statusFilter === ProjectStatus.Stopped ? null : ProjectStatus.Stopped)}
              className={`hover:underline cursor-pointer ${statusFilter === ProjectStatus.Stopped ? 'underline' : ''}`}
            >
              <span className="text-slate-400 font-medium">{stopped}</span> stopped
            </button>
            {stopping > 0 && (
              <button
                type="button"
                onClick={() => setStatusFilter(statusFilter === ProjectStatus.Stopping ? null : ProjectStatus.Stopping)}
                className={`hover:underline cursor-pointer ${statusFilter === ProjectStatus.Stopping ? 'underline' : ''}`}
              >
                <span className="text-orange-400 font-medium">{stopping}</span> stopping
              </button>
            )}
            {demos > 0 && (
              <button
                type="button"
                onClick={() => setStatusFilter(statusFilter === 'demo' ? null : 'demo')}
                className={`hover:underline cursor-pointer ${statusFilter === 'demo' ? 'underline' : ''}`}
              >
                <span className="text-violet-400 font-medium">{demos}</span> demos
              </button>
            )}
            {offline > 0 && (
              <button
                type="button"
                onClick={() => setStatusFilter(statusFilter === 'offline' ? null : 'offline')}
                className={`hover:underline cursor-pointer ${statusFilter === 'offline' ? 'underline' : ''}`}
              >
                <span className="text-amber-400 font-medium">{offline}</span> offline
              </button>
            )}
          </div>
          {statusFilter && (
            <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded-md text-xs font-medium bg-violet-500/15 text-violet-300 border border-violet-500/25">
              {statusFilter}
              <button
                type="button"
                onClick={() => setStatusFilter(null)}
                className="hover:text-violet-100 cursor-pointer"
              >
                <X size={12} />
              </button>
            </span>
          )}
          <div className="ml-auto flex items-center gap-2">
            {nodes.length > 1 && (
              <div className="relative">
                <Server
                  size={13}
                  className="absolute left-2.5 top-1/2 -translate-y-1/2 text-slate-500 pointer-events-none"
                />
                <select
                  value={nodeFilter}
                  onChange={(e) => setNodeFilter(e.target.value)}
                  aria-label="Filter by node"
                  className="appearance-none bg-slate-800/50 border border-slate-700/50 rounded-lg pl-7 pr-6 py-1.5 text-xs text-slate-200 focus:outline-none focus:border-violet-500/50 transition-colors cursor-pointer"
                >
                  <option value="all">All nodes</option>
                  {nodes.map((n) => (
                    <option key={n.id} value={n.id}>
                      {n.name}
                    </option>
                  ))}
                </select>
                <ChevronDown
                  size={12}
                  className="absolute right-2 top-1/2 -translate-y-1/2 text-slate-500 pointer-events-none"
                />
              </div>
            )}
            <div className="relative">
              <Search
                size={13}
                className="absolute left-2.5 top-1/2 -translate-y-1/2 text-slate-500 pointer-events-none"
              />
              <input
                type="text"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Escape') setSearch('');
                }}
                placeholder="Search projects"
                className="w-36 sm:w-44 bg-slate-800/50 border border-slate-700/50 rounded-lg pl-7 pr-7 py-1.5 text-xs text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 transition-colors"
              />
              {search && (
                <button
                  type="button"
                  onClick={() => setSearch('')}
                  className="absolute right-2 top-1/2 -translate-y-1/2 text-slate-500 hover:text-slate-300 cursor-pointer"
                  title="Clear"
                >
                  <X size={12} />
                </button>
              )}
            </div>
            <button
              type="button"
              onClick={() => void handleRefresh()}
              disabled={refreshing}
              className="p-1.5 rounded-md text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors disabled:opacity-60 cursor-pointer"
              title="Refresh"
            >
              <RefreshCw size={14} className={refreshing ? 'animate-spin' : ''} />
            </button>
          </div>
        </div>

        {/* Project grid */}
        {loading ? (
          <div className="flex items-center justify-center py-20">
            <div className="w-6 h-6 border-2 border-slate-700 border-t-violet-500 rounded-full animate-spin" />
          </div>
        ) : filteredProjects.length === 0 ? (
          <div className="text-center py-20">
            <div className="w-12 h-12 rounded-xl bg-slate-800/50 border border-slate-700/50 flex items-center justify-center mx-auto mb-4">
              <Container size={20} className="text-slate-600" />
            </div>
            <p className="text-sm text-slate-500 mb-4">
              {query
                ? `No projects match "${search.trim()}"`
                : statusFilter
                  ? `No ${statusFilter} projects`
                  : nodeFilter !== 'all'
                    ? `No projects on ${nodeById.get(nodeFilter)?.name ?? nodeFilter}`
                    : 'No projects yet'}
            </p>
            {!statusFilter && !query && nodeFilter === 'all' && (
              <div className="flex flex-col sm:flex-row items-center gap-3 justify-center">
                <button
                  type="button"
                  onClick={() => setShowDeploy(true)}
                  className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors cursor-pointer"
                >
                  <Plus size={14} />
                  Deploy your first app
                </button>
                <button
                  type="button"
                  onClick={() => navigate('/manage/import')}
                  className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg text-xs font-medium bg-slate-800 text-slate-300 hover:bg-slate-700 border border-slate-700/60 transition-colors cursor-pointer"
                >
                  <Search size={14} />
                  Scan &amp; import existing
                </button>
              </div>
            )}
          </div>
        ) : (
          <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 gap-4">
            {filteredProjects.map((project) => (
              <ProjectCard
                key={project.id}
                project={project}
                stats={stats.find((s) => s.project_id === project.id) ?? null}
                nodes={nodes}
                onRefresh={loadProjectsAndStats}
                projectsDir={projectsDir}
                domain={domain}
                dnsTarget={dnsTarget}
                githubStatus={githubStatus[project.id]}
              />
            ))}
          </div>
        )}
      </main>

      {/* Deploy modal */}
      {showDeploy && (
        <DeployForm onDeploy={loadProjectsAndStats} onClose={() => setShowDeploy(false)} domain={domain} />
      )}

      {/* Change Password modal */}
      {showChangePassword && <ChangePasswordModal onClose={() => setShowChangePassword(false)} />}
    </div>
  );
}
