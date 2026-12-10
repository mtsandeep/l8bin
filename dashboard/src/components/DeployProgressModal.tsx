import { AlertCircle, CheckCircle2, Loader2, X } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { fetchAllStats, fetchDeployLogs, ProjectStatus } from '../api';
import { MODAL_OVERLAY_TOP, MODAL_WIDE } from './modalStyles';

interface DeployProgressModalProps {
  projectId: string;
  domain: string;
  isBackground: boolean;
  onClose: () => void;
  /** Capabilities deferred at deploy time; the project stays staged until granted. */
  deferredCapabilities?: string[];
}

export default function DeployProgressModal({
  projectId,
  domain,
  isBackground,
  onClose,
  deferredCapabilities = [],
}: DeployProgressModalProps) {
  const [deployLines, setDeployLines] = useState<string[]>([]);
  const hadLogs = useRef(false);
  const [status, setStatus] = useState<ProjectStatus>(
    deferredCapabilities.length > 0 ? ProjectStatus.Unconfigured : ProjectStatus.Deploying,
  );
  const [elapsed, setElapsed] = useState(0);
  const [showTimeoutMsg, setShowTimeoutMsg] = useState(false);
  const bottomRef = useRef<HTMLDivElement>(null);

  const isDeferred =
    deferredCapabilities.length > 0 && (status === ProjectStatus.Unconfigured || status === ProjectStatus.Pending);
  const isSuccess =
    status === ProjectStatus.Running || (isBackground && status === ProjectStatus.Completed) || isDeferred;
  const isError = status === ProjectStatus.Error;
  const isDone = isSuccess || isError;

  // Track elapsed time
  useEffect(() => {
    if (isDone) return;
    const start = Date.now();
    const timer = setInterval(() => {
      setElapsed(Math.floor((Date.now() - start) / 1000));
    }, 1000);
    return () => clearInterval(timer);
  }, [isDone]);

  // Show timeout message after 30 seconds
  useEffect(() => {
    if (elapsed >= 30 && !isDone) setShowTimeoutMsg(true);
  }, [elapsed, isDone]);

  // Poll deploy logs
  useEffect(() => {
    if (isDeferred) return;
    let cancelled = false;
    const load = async () => {
      try {
        const data = await fetchDeployLogs(projectId);
        if (!cancelled && data.lines.length > 0) {
          setDeployLines(data.lines);
          hadLogs.current = true;
        }
      } catch {}
    };
    load();
    if (isDone)
      return () => {
        cancelled = true;
      };
    const interval = setInterval(load, 2000);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, [projectId, isDeferred, isDone]);

  // Poll project status
  useEffect(() => {
    if (isDone) return;
    let cancelled = false;
    const check = async () => {
      try {
        const stats = await fetchAllStats();
        const proj = stats.find((s) => s.project_id === projectId);
        if (proj && !cancelled) {
          setStatus(proj.status);
        }
      } catch {}
    };
    check();
    const interval = setInterval(check, 3000);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, [projectId, isDone]);

  // Auto-scroll
  const lastDeployLine = deployLines[deployLines.length - 1];
  useEffect(() => {
    if (bottomRef.current && (deployLines.length > 0 || lastDeployLine !== undefined)) {
      bottomRef.current.scrollIntoView({ behavior: 'smooth' });
    }
  }, [deployLines.length, lastDeployLine]);

  const formatTime = (secs: number) => {
    const m = Math.floor(secs / 60);
    const s = secs % 60;
    return m > 0 ? `${m}m ${s}s` : `${s}s`;
  };

  return (
    <div className={MODAL_OVERLAY_TOP}>
      <div
        className={`${MODAL_WIDE} bg-slate-800 border border-slate-700/50 rounded-lg shadow-2xl flex flex-col max-h-[80vh]`}
      >
        {/* Header */}
        <div className="flex items-center justify-between px-4 py-3 border-b border-slate-700/50 flex-shrink-0">
          <div className="flex items-center gap-2">
            {isDone ? (
              isError ? (
                <AlertCircle size={16} className="text-red-400" />
              ) : (
                <CheckCircle2 size={16} className="text-emerald-400" />
              )
            ) : (
              <Loader2 size={16} className="text-amber-400 animate-spin" />
            )}
            <h2 className="text-sm font-semibold text-slate-100">
              {isDone ? (isError ? 'Deploy failed' : isDeferred ? 'Staged' : 'Deployed') : 'Deploying'}
            </h2>
            <span className="text-xs text-slate-500 font-mono">{projectId}</span>
          </div>
          <div className="flex items-center gap-3">
            <span className="text-xs text-slate-500 font-mono">{formatTime(elapsed)}</span>
            <button
              type="button"
              onClick={onClose}
              className="p-1.5 rounded-md text-slate-400 hover:text-slate-200 hover:bg-slate-700 transition-colors cursor-pointer"
            >
              <X size={14} />
            </button>
          </div>
        </div>

        {/* Info */}
        <div className="px-4 py-2 border-b border-slate-700/30 flex items-center gap-2 text-xs text-slate-400 flex-shrink-0">
          <span>{isBackground ? 'No managed URL' : `https://${projectId}.${domain}`}</span>
        </div>

        {/* Log content */}
        <div className="flex-1 overflow-y-auto p-4 font-mono text-xs leading-5 relative">
          {isDeferred && deployLines.length === 0 ? (
            <div className="py-6 text-center space-y-1.5 text-slate-400 font-sans">
              <p className="text-xs text-slate-200 font-medium">Deployment staged — no containers started yet.</p>
              <p className="text-[11px] text-slate-400">
                Skipped capabilities:{' '}
                <span className="font-mono text-amber-300">{deferredCapabilities.join(', ')}</span>
              </p>
            </div>
          ) : deployLines.length === 0 && !hadLogs.current ? (
            <div className="flex items-center justify-center py-10">
              <div className="w-5 h-5 border-2 border-slate-700 border-t-amber-500 rounded-full animate-spin" />
            </div>
          ) : (
            deployLines.map((line) => (
              <div
                key={line}
                className="text-amber-200/80 hover:text-amber-100 hover:bg-slate-800/50 px-2 py-0.5 rounded-sm transition-colors whitespace-pre-wrap break-all"
              >
                {line}
              </div>
            ))
          )}
          <div ref={bottomRef} />
        </div>

        {/* Footer */}
        <div className="px-4 py-3 border-t border-slate-700/50 flex-shrink-0">
          {showTimeoutMsg && !isDone && (
            <div className="mb-2 px-3 py-2 rounded-md bg-amber-500/10 border border-amber-500/20 text-xs text-amber-400">
              Deployment is taking longer than usual. You can continue waiting or close to check status from the project
              card.
            </div>
          )}
          {isDone && isSuccess && (
            <div className="mb-2 px-3 py-2 rounded-md bg-emerald-500/10 border border-emerald-500/20 text-xs text-emerald-400">
              {isDeferred ? (
                <>
                  Staged — the project cannot start until {deferredCapabilities.join(', ')}{' '}
                  {deferredCapabilities.length === 1 ? 'is' : 'are'} granted. Grant{' '}
                  {deferredCapabilities.length === 1 ? 'it' : 'them'} in Settings → Capabilities, then start the
                  project.
                </>
              ) : isBackground ? (
                'Deployment complete.'
              ) : (
                <>
                  Deployment complete. Your app is live at{' '}
                  <a
                    href={`https://${projectId}.${domain}`}
                    target="_blank"
                    rel="noopener noreferrer"
                    className="text-emerald-300 underline"
                  >
                    https://{projectId}.{domain}
                  </a>
                </>
              )}
            </div>
          )}
          {isDone && isError && (
            <div className="mb-2 px-3 py-2 rounded-md bg-red-500/10 border border-red-500/20 text-xs text-red-400">
              Deployment failed. Check the project card for details.
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
