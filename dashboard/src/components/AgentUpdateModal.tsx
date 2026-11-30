import { AlertTriangle, ArrowUpCircle, CheckCircle2, Clock, Loader2, RotateCw, X } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { fetchAgentUpdateLogs, triggerAgentRestart } from '../api';
import { cleanLogLine, estimateUpdateProgress } from './settings/updateUtils';

type Phase = 'updating' | 'staged' | 'restarting' | 'deferred' | 'done' | 'error';

interface Props {
  nodeId: string;
  nodeName: string;
  fromVersion?: string | null;
  targetVersion?: string | null;
  demoMode?: boolean;
  initialRestartOnly?: boolean;
  onStaged?: () => void;
  onDone?: () => void;
  onClose: () => void;
}

function makeMockAgentStageLogs(nodeName: string, fromVer: string, toVer: string): string[] {
  return [
    `[mock] Connecting to agent ${nodeName} (v${fromVer})...`,
    `[mock] Docker found: Docker version 29.10.1`,
    `[mock] LiteBin Agent Update: v${fromVer} -> v${toVer}`,
    `[mock] Downloading litebin-agent-v${toVer}-linux-amd64.tar.gz...`,
    `[mock]   50% [=========>          ] 4.2 MB / 8.4 MB`,
    `[mock]  100% [====================] 8.4 MB / 8.4 MB`,
    `[mock] Verifying SHA256 checksum... ok`,
    `[mock] Staging binary to /opt/litebin-agent/agent/litebin-agent`,
    `[mock] Writing /opt/litebin-agent/.version (${toVer})`,
    `[mock] Restart now to apply it?: no (L8B_NO_RESTART=1)`,
    `[mock] Update v${toVer} staged on ${nodeName}.`,
  ];
}

function makeMockAgentRestartLogs(nodeName: string, toVer: string): string[] {
  return [
    `[mock] Applying staged update v${toVer} on ${nodeName}...`,
    `[mock] Running: docker compose up -d --build --force-recreate`,
    `[mock] Container litebin-agent Recreate`,
    `[mock] Container litebin-agent Recreated`,
    `[mock] Container litebin-agent Starting`,
    `[mock] Container litebin-agent Started`,
    `[mock] Applied — litebin-agent is now running v${toVer}.`,
  ];
}

export default function AgentUpdateModal({
  nodeId,
  nodeName,
  fromVersion,
  targetVersion,
  demoMode = false,
  initialRestartOnly = false,
  onStaged,
  onDone,
  onClose,
}: Props) {
  const [phase, setPhase] = useState<Phase>(initialRestartOnly ? 'restarting' : 'updating');
  const [lines, setLines] = useState<string[]>(() =>
    initialRestartOnly ? ['Starting agent container restart...'] : [`Starting update for ${nodeName}...`],
  );
  const [progress, setProgress] = useState(initialRestartOnly ? 15 : 10);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [restartingRequest, setRestartingRequest] = useState(false);

  const logEndRef = useRef<HTMLDivElement | null>(null);
  const sawDisconnectRef = useRef(false);

  useEffect(() => {
    if (lines.length > 0) {
      logEndRef.current?.scrollIntoView({ behavior: 'smooth' });
    }
  }, [lines.length]);

  useEffect(() => {
    if (!demoMode) return;
    if (phase !== 'updating' && phase !== 'restarting') return;

    const fromVer = fromVersion || '0.4.33';
    const toVer = targetVersion || '0.4.34';
    const script =
      phase === 'updating'
        ? makeMockAgentStageLogs(nodeName, fromVer, toVer)
        : makeMockAgentRestartLogs(nodeName, toVer);
    const nextPhase: Phase = phase === 'updating' ? 'staged' : 'done';

    let idx = 0;
    const timer = setInterval(() => {
      idx += 1;
      setLines(script.slice(0, idx));
      setProgress(Math.round((idx / script.length) * 100));
      if (idx >= script.length) {
        clearInterval(timer);
        setTimeout(() => setPhase(nextPhase), 300);
      }
    }, 240);

    return () => clearInterval(timer);
  }, [demoMode, phase, nodeName, fromVersion, targetVersion]);

  useEffect(() => {
    if (demoMode || phase !== 'updating') return;
    let cancelled = false;

    const poll = async () => {
      if (cancelled) return;
      try {
        const res = await fetchAgentUpdateLogs(nodeId);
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
      if (!cancelled) setTimeout(poll, 1500);
    };

    const t = setTimeout(poll, 700);
    return () => {
      cancelled = true;
      clearTimeout(t);
    };
  }, [demoMode, phase, nodeId]);

  useEffect(() => {
    if (demoMode || phase !== 'restarting') return;
    let cancelled = false;
    sawDisconnectRef.current = false;

    const poll = async () => {
      if (cancelled) return;
      try {
        const res = await fetchAgentUpdateLogs(nodeId);
        if (cancelled) return;
        if (sawDisconnectRef.current) {
          setProgress(100);
          setPhase('done');
          return;
        }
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
          const msg = `Agent ${nodeName} restarting — waiting for reconnect...`;
          return prev[prev.length - 1] === msg ? prev : [...prev, msg];
        });
      }
      if (!cancelled) setTimeout(poll, sawDisconnectRef.current ? 1500 : 1200);
    };

    const t = setTimeout(poll, 700);
    return () => {
      cancelled = true;
      clearTimeout(t);
    };
  }, [demoMode, phase, nodeId, nodeName]);

  const handleRestartNow = async () => {
    if (demoMode) {
      setLines([`[mock] Starting agent container restart on ${nodeName}...`]);
      setProgress(15);
      setPhase('restarting');
      return;
    }
    setRestartingRequest(true);
    try {
      await triggerAgentRestart(nodeId);
      setLines(['Applying staged update and restarting agent container...']);
      setProgress(15);
      setPhase('restarting');
    } catch (e) {
      setErrorMsg(e instanceof Error ? e.message : 'Failed to restart agent');
      setPhase('error');
    } finally {
      setRestartingRequest(false);
    }
  };

  const handleRestartLater = () => {
    onStaged?.();
    setPhase('deferred');
  };

  const versionLabel = targetVersion ? `v${targetVersion}` : 'latest';
  const busy = phase === 'updating' || phase === 'restarting';

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/65 backdrop-blur-xs p-4">
      <div className="w-full max-w-lg rounded-xl border border-slate-700/70 bg-slate-900 shadow-2xl overflow-hidden">
        <div className="flex items-center justify-between px-4 py-3 border-b border-slate-800">
          <div className="flex items-center gap-2 min-w-0">
            {phase === 'error' ? (
              <AlertTriangle size={15} className="text-red-400 shrink-0" />
            ) : phase === 'done' || phase === 'staged' ? (
              <CheckCircle2 size={15} className="text-emerald-400 shrink-0" />
            ) : phase === 'deferred' ? (
              <Clock size={15} className="text-amber-400 shrink-0" />
            ) : (
              <ArrowUpCircle size={15} className="text-violet-400 animate-pulse shrink-0" />
            )}
            <h3 className="text-sm font-semibold text-slate-100 truncate">
              Agent Update — <span className="text-slate-300">{nodeName}</span>
            </h3>
          </div>
          {!busy && (
            <button
              type="button"
              onClick={onClose}
              className="p-1 rounded text-slate-500 hover:text-slate-200 hover:bg-slate-800 cursor-pointer"
            >
              <X size={14} />
            </button>
          )}
        </div>

        <div className="p-4 space-y-4">
          <div className="text-xs text-slate-400">
            {phase === 'updating' && (
              <span>
                Downloading {versionLabel}
                {fromVersion && targetVersion ? ` (v${fromVersion} → v${targetVersion})` : ''}…
              </span>
            )}
            {phase === 'staged' && (
              <span className="text-slate-300">
                {versionLabel} is staged on <span className="font-medium text-slate-100">{nodeName}</span>. Restart the
                agent container now to apply it, or restart later.
              </span>
            )}
            {phase === 'restarting' && <span>Restarting agent container on {nodeName}…</span>}
            {phase === 'deferred' && (
              <span>
                Update staged for next restart. You can apply it anytime using{' '}
                <span className="text-slate-200 font-medium">Restart now</span> on the node card.
              </span>
            )}
            {phase === 'done' && (
              <span className="text-emerald-300">
                {nodeName} restarted and is now running {versionLabel}.
              </span>
            )}
            {phase === 'error' && <span className="text-red-300">{errorMsg || 'Agent update failed.'}</span>}
          </div>

          {busy && (
            <div className="h-1.5 w-full rounded-full bg-slate-800 overflow-hidden">
              <div
                className="h-full rounded-full transition-all duration-500 bg-gradient-to-r from-violet-500 to-fuchsia-500"
                style={{ width: `${progress}%` }}
              />
            </div>
          )}

          {(phase === 'updating' || phase === 'staged' || phase === 'restarting' || phase === 'error') && (
            <div className="rounded-lg border border-slate-800 bg-slate-950 p-3 h-52 overflow-y-auto font-mono text-[11px] leading-relaxed text-slate-300">
              <pre className="whitespace-pre-wrap break-all font-mono">{lines.join('\n')}</pre>
              <div ref={logEndRef} />
            </div>
          )}

          <div className="flex items-center justify-end gap-2 pt-1">
            {phase === 'staged' && (
              <>
                <button
                  type="button"
                  onClick={handleRestartLater}
                  disabled={restartingRequest}
                  className="px-3 py-1.5 rounded-md text-xs font-medium bg-slate-800 text-slate-300 hover:bg-slate-700 border border-slate-700 disabled:opacity-50 cursor-pointer"
                >
                  Restart later
                </button>
                <button
                  type="button"
                  onClick={handleRestartNow}
                  disabled={restartingRequest}
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 disabled:opacity-50 cursor-pointer"
                >
                  {restartingRequest ? <Loader2 size={12} className="animate-spin" /> : <RotateCw size={12} />}
                  Restart now
                </button>
              </>
            )}
            {(phase === 'deferred' || phase === 'done' || phase === 'error') && (
              <button
                type="button"
                onClick={() => {
                  if (phase === 'done') onDone?.();
                  onClose();
                }}
                className="px-3.5 py-1.5 rounded-md text-xs font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 border border-slate-700 cursor-pointer"
              >
                {phase === 'done' ? 'Done' : 'Close'}
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
