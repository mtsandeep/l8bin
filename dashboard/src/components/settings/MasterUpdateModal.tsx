import {
  AlertTriangle,
  ArrowUpCircle,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Clock,
  ExternalLink,
  Loader2,
  RefreshCw,
  RotateCw,
  Star,
} from 'lucide-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { fetchMasterUpdateLogs, fetchVersion, triggerMasterRestart } from '../../api';
import GithubMark from '../GithubMark';

const REPO_URL = 'https://github.com/mtsandeep/l8bin';
const ISSUES_URL = `${REPO_URL}/issues`;

type Phase = 'updating' | 'staged' | 'restarting' | 'deferred' | 'done' | 'error';

interface Props {
  fromVersion?: string | null;
  targetVersion?: string | null;
  releaseUrl?: string | null;
  initialRestartOnly?: boolean;
  onStaged?: () => void;
  onClose: () => void;
}

const ANSI_CSI_RE = new RegExp(`${String.fromCharCode(27)}\\[[0-9;]*[A-Za-z]`, 'g');

function cleanLogLine(line: string): string {
  // Strip ANSI CSI escape sequences if an older backend returns raw terminal colors.
  return line.replace(ANSI_CSI_RE, '');
}

function estimateUpdateProgress(lines: string[]): number {
  const joined = lines.join('\n').toLowerCase();
  let pct = 12;
  if (joined.includes('updating litebin') || joined.includes('downloading')) pct = 28;
  if (joined.includes('dashboard') || joined.includes('extracting')) pct = 52;
  if (joined.includes('writing') || joined.includes('dockerfile')) pct = 72;
  if (joined.includes('staging') || joined.includes('restart litebin') || joined.includes('update_pending')) pct = 92;
  return Math.min(95, Math.max(pct, Math.min(88, 12 + lines.length * 4)));
}

export default function MasterUpdateModal({
  fromVersion,
  targetVersion,
  releaseUrl,
  initialRestartOnly = false,
  onStaged,
  onClose,
}: Props) {
  const [phase, setPhase] = useState<Phase>(initialRestartOnly ? 'restarting' : 'updating');
  const [lines, setLines] = useState<string[]>(() =>
    initialRestartOnly ? ['Starting container restart...'] : ['Starting master updater...'],
  );
  const [progress, setProgress] = useState(initialRestartOnly ? 15 : 10);
  const [showFullLogs, setShowFullLogs] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [restartingRequest, setRestartingRequest] = useState(false);

  const logEndRef = useRef<HTMLDivElement | null>(null);
  const sawDisconnectRef = useRef(false);

  const visiblePreviewLines = useMemo(() => lines.slice(-6), [lines]);

  useEffect(() => {
    if (showFullLogs && lines.length > 0) {
      logEndRef.current?.scrollIntoView({ behavior: 'smooth' });
    }
  }, [lines.length, showFullLogs]);

  // Live API polling for 'updating'
  useEffect(() => {
    if (phase !== 'updating') return;
    let cancelled = false;

    const poll = async () => {
      if (cancelled) return;
      try {
        const res = await fetchMasterUpdateLogs();
        if (cancelled) return;
        if (res.lines.length > 0) {
          const cleaned = res.lines.map(cleanLogLine);
          setLines(cleaned);
          setProgress(res.running ? estimateUpdateProgress(cleaned) : 100);
        }
        if (!res.running && res.exit_code !== null) {
          if (res.exit_code === 0) {
            setProgress(100);
            setPhase('staged');
            return;
          }
          setErrorMsg(`Updater exited with status ${res.exit_code}.`);
          setPhase('error');
          return;
        }
      } catch {
        // Ignore transient poll errors while helper container spins up.
      }
      if (!cancelled) {
        setTimeout(poll, 1500);
      }
    };

    const t = setTimeout(poll, 700);
    return () => {
      cancelled = true;
      clearTimeout(t);
    };
  }, [phase]);

  // Live API polling for 'restarting'
  useEffect(() => {
    if (phase !== 'restarting') return;
    let cancelled = false;
    sawDisconnectRef.current = false;

    const poll = async () => {
      if (cancelled) return;
      try {
        if (sawDisconnectRef.current) {
          await fetchVersion();
          if (!cancelled) {
            setProgress(100);
            setPhase('done');
          }
          return;
        }
        const res = await fetchMasterUpdateLogs();
        if (cancelled) return;
        if (res.lines.length > 0) {
          const cleaned = res.lines.map(cleanLogLine);
          setLines(cleaned);
          setProgress((prev) => Math.max(prev, estimateUpdateProgress(cleaned)));
        }
        if (!res.running && res.exit_code !== null) {
          if (res.exit_code === 0) {
            setProgress(100);
            setPhase('done');
            return;
          }
          setErrorMsg(`Restart exited with status ${res.exit_code}.`);
          setPhase('error');
          return;
        }
      } catch {
        sawDisconnectRef.current = true;
        setProgress(85);
        setLines((prev) => {
          const msg = 'Master container restarting — waiting for reconnect...';
          return prev[prev.length - 1] === msg ? prev : [...prev, msg];
        });
      }
      if (!cancelled) {
        setTimeout(poll, sawDisconnectRef.current ? 1500 : 1200);
      }
    };

    const t = setTimeout(poll, 700);
    return () => {
      cancelled = true;
      clearTimeout(t);
    };
  }, [phase]);

  const handleRestartNow = async () => {
    setRestartingRequest(true);
    try {
      await triggerMasterRestart();
      setLines(['Applying staged update and restarting containers...']);
      setProgress(15);
      setPhase('restarting');
    } catch (e) {
      setErrorMsg(e instanceof Error ? e.message : 'Failed to start container restart');
      setPhase('error');
    } finally {
      setRestartingRequest(false);
    }
  };

  const handleRestartLater = () => {
    onStaged?.();
    setPhase('deferred');
  };

  const versionLabel = targetVersion ? `v${targetVersion}` : 'latest version';
  const showProgressAndLogs = phase === 'updating' || phase === 'staged' || phase === 'restarting' || phase === 'error';

  return createPortal(
    <div className="fixed inset-0 z-50 flex items-start justify-center pt-[26vh] bg-slate-950/95 backdrop-blur-md p-6 overflow-hidden">
      <div className="w-full max-w-xl">
        {/* Welcome / Done state — replaces progress and logs */}
        {phase === 'done' && (
          <div className="text-center space-y-6">
            <div className="space-y-1.5">
              <div className="inline-flex items-center gap-2 text-slate-100">
                <CheckCircle2 size={18} className="text-emerald-400" />
                <h2 className="text-lg font-semibold tracking-tight">
                  Welcome to LiteBin {targetVersion ? `v${targetVersion}` : ''}
                </h2>
              </div>
              <p className="text-xs text-slate-500">Your Master node has restarted and is running the new version.</p>
            </div>

            <div className="flex flex-col sm:flex-row items-center justify-center gap-2.5">
              <button
                type="button"
                onClick={() => window.location.reload()}
                className="w-full sm:w-auto inline-flex items-center justify-center gap-2 px-5 py-2.5 rounded-lg text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 cursor-pointer"
              >
                <RefreshCw size={14} />
                Reload Dashboard
              </button>
              <a
                href={releaseUrl || `${REPO_URL}/releases`}
                target="_blank"
                rel="noopener noreferrer"
                className="w-full sm:w-auto inline-flex items-center justify-center gap-1.5 px-4 py-2.5 rounded-lg text-xs font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 border border-slate-700/70"
              >
                Release Notes
                <ExternalLink size={12} />
              </a>
            </div>

            <div className="pt-4 border-t border-slate-800/70 flex items-center justify-center gap-5 text-xs text-slate-400">
              <a
                href={ISSUES_URL}
                target="_blank"
                rel="noopener noreferrer"
                className="inline-flex items-center gap-1.5 hover:text-slate-200"
              >
                Report an issue
                <ExternalLink size={11} />
              </a>
              <a
                href={REPO_URL}
                target="_blank"
                rel="noopener noreferrer"
                className="inline-flex items-center gap-1.5 hover:text-amber-300"
              >
                <GithubMark size={13} />
                Star on GitHub
                <Star size={12} className="text-amber-400" />
              </a>
            </div>
          </div>
        )}

        {/* Deferred restart state */}
        {phase === 'deferred' && (
          <div className="text-center space-y-6">
            <div className="space-y-1.5">
              <div className="inline-flex items-center gap-2 text-slate-100">
                <Clock size={18} className="text-amber-400" />
                <h2 className="text-lg font-semibold tracking-tight">Update staged for next restart</h2>
              </div>
              <p className="text-xs text-slate-500">
                LiteBin {versionLabel} has been downloaded. Your next container restart will apply it — you can also
                restart anytime from Settings → About.
              </p>
            </div>
            <button
              type="button"
              onClick={onClose}
              className="inline-flex items-center justify-center px-5 py-2 rounded-lg text-xs font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 border border-slate-700 cursor-pointer"
            >
              Back to Dashboard
            </button>
          </div>
        )}

        {/* Minimal centered progress + faded logs */}
        {showProgressAndLogs && (
          <div className="space-y-6">
            {/* Minimal Title */}
            <div className="text-center space-y-1.5">
              <div className="inline-flex items-center gap-2 text-slate-100">
                {phase === 'error' ? (
                  <AlertTriangle size={18} className="text-red-400" />
                ) : phase === 'staged' ? (
                  <CheckCircle2 size={18} className="text-emerald-400" />
                ) : (
                  <ArrowUpCircle size={18} className="text-violet-400 animate-pulse" />
                )}
                <h2 className="text-lg font-semibold tracking-tight">
                  {phase === 'error'
                    ? 'Update failed'
                    : phase === 'staged'
                      ? `LiteBin ${versionLabel} is ready`
                      : phase === 'restarting'
                        ? 'Restarting LiteBin…'
                        : `Updating LiteBin to ${versionLabel}`}
                </h2>
              </div>
              <p className="text-xs text-slate-500">
                {phase === 'error'
                  ? errorMsg || 'Check the logs below for details.'
                  : phase === 'staged'
                    ? 'Restart containers now to switch to the new version, or restart later.'
                    : fromVersion && targetVersion
                      ? `v${fromVersion} → v${targetVersion}`
                      : 'Please wait while the update runs…'}
              </p>
            </div>

            {/* Centered Progress Bar (hidden once staged) */}
            {phase !== 'staged' && (
              <div className="h-2 w-full rounded-full bg-slate-800/90 overflow-hidden">
                <div
                  className={`h-full rounded-full transition-all duration-500 ${
                    phase === 'error' ? 'bg-red-500' : 'bg-gradient-to-r from-violet-500 to-fuchsia-500'
                  }`}
                  style={{ width: `${progress}%` }}
                />
              </div>
            )}

            {/* Restart Choice when staged */}
            {phase === 'staged' && (
              <div className="flex items-center justify-center gap-3">
                <button
                  type="button"
                  onClick={handleRestartNow}
                  disabled={restartingRequest}
                  className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 disabled:opacity-50 cursor-pointer"
                >
                  {restartingRequest ? <Loader2 size={13} className="animate-spin" /> : <RotateCw size={13} />}
                  Restart now
                </button>
                <button
                  type="button"
                  onClick={handleRestartLater}
                  disabled={restartingRequest}
                  className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg text-xs font-medium bg-slate-800 text-slate-300 hover:bg-slate-700 border border-slate-700/70 disabled:opacity-50 cursor-pointer"
                >
                  Restart later
                </button>
              </div>
            )}

            {/* Error close */}
            {phase === 'error' && (
              <div className="flex justify-center">
                <button
                  type="button"
                  onClick={onClose}
                  className="px-4 py-2 rounded-lg text-xs font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 border border-slate-700 cursor-pointer"
                >
                  Close
                </button>
              </div>
            )}

            {/* Logs: 5-6 faded lines by default, hover reveals "Show full logs" to expand */}
            <div className="relative group">
              {showFullLogs ? (
                <div className="rounded-xl border border-slate-800 bg-slate-900/70 p-3.5 max-h-64 overflow-y-auto font-mono text-[11px] leading-relaxed text-slate-300">
                  <pre className="whitespace-pre-wrap break-all font-mono">{lines.join('\n')}</pre>
                  <div ref={logEndRef} />
                </div>
              ) : (
                <div className="relative rounded-xl bg-slate-900/40 px-4 py-3 overflow-hidden font-mono text-[11px] leading-relaxed text-slate-400 select-none">
                  <pre className="whitespace-pre-wrap break-all font-mono">{visiblePreviewLines.join('\n')}</pre>
                  <div className="pointer-events-none absolute inset-x-0 top-0 h-14 bg-gradient-to-b from-slate-950 via-slate-950/70 to-transparent" />
                </div>
              )}

              <button
                type="button"
                onClick={() => setShowFullLogs((v) => !v)}
                className="absolute top-2 right-2 opacity-0 group-hover:opacity-100 focus:opacity-100 transition-opacity inline-flex items-center gap-1 px-2.5 py-1 rounded-md text-[11px] font-medium bg-slate-800/95 text-slate-200 hover:bg-slate-700 border border-slate-700/80 shadow cursor-pointer"
              >
                {showFullLogs ? (
                  <>
                    <ChevronUp size={12} />
                    Hide full logs
                  </>
                ) : (
                  <>
                    <ChevronDown size={12} />
                    Show full logs
                  </>
                )}
              </button>
            </div>
          </div>
        )}
      </div>
    </div>,
    document.body,
  );
}
