import { ChevronLeft, ChevronRight, Loader2, Lock, Search, X } from 'lucide-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { type GitHubConnectionSummary, type GitHubRepo, listGithubConnections, listGithubRepos } from '../api';
import GitHubDeployForm from './GitHubDeployForm';
import GithubMark from './GithubMark';
import { MODAL_NARROW, MODAL_OVERLAY_TOP } from './modalStyles';

const PAGE_SIZE = 10;
/** Search scans at most 10 server pages (100 repos each, so 1,000 repos) to bound API use. */
const SEARCH_MAX_PAGES = 10;

interface Props {
  domain: string;
  /** Link mode: bind the picked repo to this existing project. */
  fixedProjectId?: string;
  onClose: () => void;
  onLinked?: () => void;
}

function timeAgoStr(iso: string | null): string {
  if (!iso) return '';
  const secs = Math.floor((Date.now() - new Date(iso).getTime()) / 1000);
  if (secs < 3600) return `${Math.max(1, Math.floor(secs / 60))}m ago`;
  if (secs < 86400) return `${Math.floor(secs / 3600)}h ago`;
  if (secs < 86400 * 30) return `${Math.floor(secs / 86400)}d ago`;
  return new Date(iso).toLocaleDateString();
}

export default function GitHubRepoBrowser({ domain, fixedProjectId, onClose, onLinked }: Props) {
  const [repos, setRepos] = useState<GitHubRepo[]>([]);
  const [page, setPage] = useState(1);
  const [viewPage, setViewPage] = useState(1);
  const [hasMore, setHasMore] = useState(true);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState<GitHubRepo | null>(null);
  type Pick = { installationId?: number; connectionId?: number };
  const [connections, setConnections] = useState<GitHubConnectionSummary[] | null | undefined>(undefined);
  const [pick, setPick] = useState<Pick>({});
  const listRef = useRef<HTMLDivElement>(null);
  const navigate = useNavigate();

  const entries: Array<Pick & { key: string; label: string }> = [];
  for (const conn of connections ?? []) {
    if (conn.mode === 'app') {
      for (const inst of conn.installations) {
        entries.push({ installationId: inst.id, key: `i-${inst.id}`, label: inst.account_login });
      }
    } else {
      entries.push({ connectionId: conn.id, key: `c-${conn.id}`, label: `${conn.label ?? 'token'} (token)` });
    }
  }

  const reloadConnections = () => {
    setConnections(undefined);
    listGithubConnections()
      .then(setConnections)
      .catch(() => setConnections(null));
  };

  useEffect(reloadConnections, []);

  const load = async (targetPage: number, replace: boolean): Promise<number | null> => {
    setLoading(true);
    setError(null);
    try {
      const res = await listGithubRepos(targetPage, pick.installationId, pick.connectionId);
      setRepos((prev) => (replace ? res.repos : [...prev, ...res.repos]));
      setHasMore(res.repos.length === 100);
      setPage(targetPage);
      if (replace) setViewPage(1);
      return res.repos.length;
    } catch (e) {
      setError((e as Error).message);
      if (replace) setRepos([]);
      return null;
    } finally {
      setLoading(false);
    }
  };

  // biome-ignore lint/correctness/useExhaustiveDependencies: reload on mode/account change
  useEffect(() => {
    if (connections === undefined) return;
    if (!pick.installationId && !pick.connectionId) {
      if (entries.length > 0) {
        const first = entries[0];
        setPick({ installationId: first.installationId, connectionId: first.connectionId });
      }
      return;
    }
    load(1, true);
  }, [connections, pick]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return repos;
    return repos.filter(
      (r) => r.full_name.toLowerCase().includes(q) || (r.description ?? '').toLowerCase().includes(q),
    );
  }, [repos, query]);

  const pageCount = Math.max(1, Math.ceil(filtered.length / PAGE_SIZE));
  const current = Math.min(viewPage, pageCount);
  const visible = filtered.slice((current - 1) * PAGE_SIZE, current * PAGE_SIZE);
  const canGoNext = current < pageCount || hasMore;
  const searching = query.trim().length > 0;
  const searchScanning = searching && hasMore && page < SEARCH_MAX_PAGES;

  // While searching, pull the remaining pages so matches aren't limited to what's loaded.
  // biome-ignore lint/correctness/useExhaustiveDependencies: page/hasMore/loading drive the next fetch
  useEffect(() => {
    if (!searchScanning || loading || error) return;
    const id = setTimeout(() => void load(page + 1, false), 250);
    return () => clearTimeout(id);
  }, [searchScanning, loading, error, page]);

  const showPage = (next: number) => {
    setViewPage(next);
    listRef.current?.scrollTo({ top: 0 });
  };

  const goNext = async () => {
    if (loading) return;
    if (current < pageCount) {
      showPage(current + 1);
      return;
    }
    if (!hasMore) return;
    const added = await load(page + 1, false);
    if (added) showPage(current + 1);
  };

  if (selected) {
    return (
      <GitHubDeployForm
        repo={selected}
        domain={domain}
        installationId={pick.installationId}
        connectionId={pick.connectionId}
        fixedProjectId={fixedProjectId}
        onBack={() => setSelected(null)}
        onClose={onClose}
        onLinked={() => {
          onLinked?.();
          onClose();
        }}
      />
    );
  }

  return (
    <div className={MODAL_OVERLAY_TOP}>
      <div
        className={`${MODAL_NARROW} bg-slate-800 border border-slate-700/50 rounded-lg shadow-2xl h-[calc(100vh-3rem)] max-h-[44rem] flex flex-col`}
      >
        <div className="flex items-center justify-between px-5 py-4 border-b border-slate-700/50 shrink-0">
          <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
            <GithubMark size={14} />
            Deploy from GitHub
          </h2>
          <button
            type="button"
            onClick={onClose}
            className="p-1 rounded-md text-slate-400 hover:text-slate-200 hover:bg-slate-700/50 transition-colors cursor-pointer"
          >
            <X size={16} />
          </button>
        </div>

        {connections === undefined && (
          <div className="px-5 py-10 flex justify-center">
            <Loader2 size={16} className="animate-spin text-slate-500" />
          </div>
        )}

        {connections !== undefined && entries.length === 0 && (
          <div className="px-5 py-10 text-center space-y-3">
            <GithubMark size={20} className="mx-auto text-slate-500" />
            <div>
              <p className="text-xs font-medium text-slate-300">
                {connections === null ? "Couldn't load GitHub connections" : 'No GitHub account connected'}
              </p>
              <p className="text-xs text-slate-500 mt-1">
                {connections === null
                  ? 'Check that the server can reach GitHub, then retry.'
                  : 'Connect GitHub in Settings to deploy from your repositories.'}
              </p>
            </div>
            {connections === null ? (
              <button
                type="button"
                onClick={reloadConnections}
                className="px-4 py-2 rounded-md bg-violet-600 hover:bg-violet-500 text-xs font-medium text-white transition-colors cursor-pointer"
              >
                Retry
              </button>
            ) : (
              <button
                type="button"
                onClick={() => {
                  onClose();
                  navigate('/settings/github');
                }}
                className="px-4 py-2 rounded-md bg-violet-600 hover:bg-violet-500 text-xs font-medium text-white transition-colors cursor-pointer"
              >
                Open GitHub settings
              </button>
            )}
          </div>
        )}

        {connections !== undefined && entries.length > 0 && (
          <>
            <div className="px-5 py-3 border-b border-slate-700/50 shrink-0">
              <div className="relative">
                <Search size={13} className="absolute left-3 top-1/2 -translate-y-1/2 text-slate-500" />
                <input
                  type="text"
                  value={query}
                  onChange={(e) => {
                    setQuery(e.target.value);
                    setViewPage(1);
                  }}
                  placeholder="Search repositories…"
                  className="w-full pl-8 pr-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
                />
              </div>
            </div>

            {entries.length > 1 && (
              <div className="px-5 py-2 border-b border-slate-700/50 shrink-0 flex items-center gap-2">
                <span className="text-xs text-slate-500 uppercase">Account</span>
                <select
                  value={
                    pick.installationId ? `i-${pick.installationId}` : pick.connectionId ? `c-${pick.connectionId}` : ''
                  }
                  onChange={(e) => {
                    const v = e.target.value;
                    if (v.startsWith('i-')) setPick({ installationId: Number(v.slice(2)) });
                    else if (v.startsWith('c-')) setPick({ connectionId: Number(v.slice(2)) });
                  }}
                  className="flex-1 px-2 py-1 bg-slate-900/50 border border-slate-700/50 rounded text-xs text-slate-200 focus:outline-none focus:border-violet-500/50 cursor-pointer"
                >
                  {entries.map((e) => (
                    <option key={e.key} value={e.key}>
                      {e.label}
                    </option>
                  ))}
                </select>
              </div>
            )}

            <div ref={listRef} className="overflow-y-auto flex-1">
              {error && (
                <div className="px-5 py-8 text-center">
                  <p className="text-xs text-red-400">{error}</p>
                  <button
                    type="button"
                    onClick={() => load(1, true)}
                    className="mt-3 text-xs text-violet-400 hover:text-violet-300 cursor-pointer"
                  >
                    Retry
                  </button>
                </div>
              )}

              {!error && loading && repos.length === 0 && (
                <div className="px-5 py-8 flex justify-center">
                  <Loader2 size={16} className="animate-spin text-slate-500" />
                </div>
              )}

              {visible.map((repo) => (
                <button
                  key={repo.id}
                  type="button"
                  onClick={() => setSelected(repo)}
                  className="w-full text-left px-5 py-2 hover:bg-slate-700/30 transition-colors cursor-pointer border-b border-slate-700/30"
                >
                  <div className="flex items-center gap-2">
                    {repo.private && <Lock size={11} className="text-slate-500 shrink-0" />}
                    <span className="text-xs font-medium text-slate-200 truncate">{repo.full_name}</span>
                    <span className="ml-auto text-xs text-slate-500 shrink-0">{timeAgoStr(repo.pushed_at)}</span>
                  </div>
                  {repo.description && <p className="text-xs text-slate-500 mt-0.5 truncate">{repo.description}</p>}
                </button>
              ))}

              {!error && !loading && filtered.length === 0 && (
                <p className="px-5 py-8 text-center text-xs text-slate-500">
                  {searchScanning
                    ? 'Searching all repositories…'
                    : query
                      ? 'No repositories match your search.'
                      : 'No repositories found.'}
                </p>
              )}
            </div>

            {!error && filtered.length > 0 && (
              <div className="px-5 py-2.5 border-t border-slate-700/50 shrink-0 flex items-center justify-between gap-2">
                <button
                  type="button"
                  onClick={() => showPage(Math.max(1, current - 1))}
                  disabled={current <= 1 || loading}
                  className="flex items-center gap-1 px-2 py-1 rounded-md border border-slate-700/50 text-xs text-slate-300 hover:border-slate-600 transition-colors cursor-pointer disabled:opacity-40"
                >
                  <ChevronLeft size={12} />
                  Prev
                </button>
                <span className="text-xs text-slate-500 tabular-nums">
                  {(current - 1) * PAGE_SIZE + 1}–{Math.min(current * PAGE_SIZE, filtered.length)} of {filtered.length}
                  {hasMore ? '+' : ''}
                </span>
                <button
                  type="button"
                  onClick={goNext}
                  disabled={!canGoNext || loading}
                  className="flex items-center gap-1 px-2 py-1 rounded-md border border-slate-700/50 text-xs text-slate-300 hover:border-slate-600 transition-colors cursor-pointer disabled:opacity-40"
                >
                  {loading && <Loader2 size={12} className="animate-spin" />}
                  Next
                  <ChevronRight size={12} />
                </button>
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
}
