import { Check, Copy, FileCode2, Loader2, ShieldCheck, X } from 'lucide-react';
import { useEffect, useState } from 'react';
import { fetchProjectCompose, type ProjectCompose } from '../../api';
import { MODAL_OVERLAY_TOP, MODAL_WIDE } from '../modalStyles';

interface ComposeModalProps {
  projectId: string;
  projectName: string;
  onClose: () => void;
}

export default function ComposeModal({ projectId, projectName, onClose }: ComposeModalProps) {
  const [compose, setCompose] = useState<ProjectCompose | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [copied, setCopied] = useState(false);
  const [pathCopied, setPathCopied] = useState(false);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    fetchProjectCompose(projectId)
      .then((data) => !cancelled && setCompose(data))
      .catch((e) => !cancelled && setError(e instanceof Error ? e.message : 'Failed to load compose file'))
      .finally(() => !cancelled && setLoading(false));
    return () => {
      cancelled = true;
    };
  }, [projectId]);

  const content = compose?.content.replace(/\r\n/g, '\n') ?? '';
  const lines = content.split('\n');
  if (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();

  const copy = () => {
    navigator.clipboard.writeText(compose?.content ?? '').then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    });
  };

  const copyPath = () => {
    navigator.clipboard.writeText(compose?.compose_path ?? '').then(() => {
      setPathCopied(true);
      setTimeout(() => setPathCopied(false), 1500);
    });
  };

  return (
    <div className={MODAL_OVERLAY_TOP}>
      <div
        className={`${MODAL_WIDE} bg-slate-800 border border-slate-700/50 rounded-lg shadow-2xl max-h-[88vh] flex flex-col`}
      >
        {/* Header */}
        <div className="flex items-center justify-between gap-3 px-5 py-4 border-b border-slate-700/50">
          <div className="flex items-center gap-2 min-w-0">
            <FileCode2 size={15} className="text-violet-400 shrink-0" />
            <span className="text-sm font-semibold text-slate-100 truncate">{projectName}</span>
            {compose && (
              <span className="text-[10px] px-1.5 py-0.5 rounded bg-slate-700/60 text-slate-400 font-mono shrink-0">
                {compose.filename}
              </span>
            )}
            <span
              title="Read-only. Edit the compose file in your repo and redeploy to change it."
              className="text-[10px] px-1.5 py-0.5 rounded bg-slate-700/60 text-slate-400 shrink-0 cursor-default"
            >
              read-only
            </span>
          </div>
          <div className="flex items-center gap-1 shrink-0">
            {compose && (
              <button
                type="button"
                onClick={copy}
                className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-[11px] text-slate-400 hover:text-slate-200 hover:bg-slate-700/50 transition-colors cursor-pointer"
              >
                {copied ? <Check size={12} className="text-emerald-400" /> : <Copy size={12} />}
                {copied ? 'Copied' : 'Copy'}
              </button>
            )}
            <button
              type="button"
              onClick={onClose}
              className="text-slate-400 hover:text-slate-200 transition-colors p-1 cursor-pointer"
            >
              <X size={16} />
            </button>
          </div>
        </div>

        {/* Notice */}
        <div className="flex flex-wrap items-center gap-x-1.5 gap-y-1 px-5 py-2 border-b border-slate-700/50 text-[11px] text-slate-500">
          <ShieldCheck size={12} className="text-emerald-500/70 shrink-0" />
          <span
            title="Environment values, build args, and sensitive labels are replaced with redacted text. Values from .env are never included."
            className="cursor-default shrink-0"
          >
            Secrets redacted
          </span>
          <span className="text-slate-700">·</span>
          <span className="shrink-0">Compose path:</span>
          {compose ? (
            <>
              <span className="font-mono text-slate-400 select-all break-all" title={compose.compose_path}>
                {compose.compose_path}
              </span>
              <button
                type="button"
                onClick={copyPath}
                title="Copy path"
                className="inline-flex items-center text-slate-500 hover:text-slate-300 transition-colors cursor-pointer"
              >
                {pathCopied ? <Check size={11} className="text-emerald-400" /> : <Copy size={11} />}
              </button>
            </>
          ) : (
            <span className="text-slate-600">…</span>
          )}
        </div>

        {/* Body */}
        <div className="flex-1 overflow-auto bg-slate-900/30 min-h-[30vh]">
          {loading ? (
            <div className="flex items-center justify-center gap-2 py-12 text-xs text-slate-500">
              <Loader2 size={14} className="animate-spin" />
              Loading compose file…
            </div>
          ) : error ? (
            <div className="m-5 px-3 py-2.5 rounded-md bg-amber-500/10 border border-amber-500/20 text-xs text-amber-400">
              {error}
            </div>
          ) : (
            <div className="flex min-w-max font-mono text-[11px] leading-5">
              <div className="select-none text-right tabular-nums px-3 text-slate-600 shrink-0 border-r border-slate-800/70">
                {Array.from({ length: lines.length }, (_, i) => i + 1).map((n) => (
                  <div key={n}>{n}</div>
                ))}
              </div>
              <pre className="text-slate-300 px-4 whitespace-pre">{content}</pre>
            </div>
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between gap-3 px-5 py-3 border-t border-slate-700/50">
          <span className="text-[10px] text-slate-600">
            Values from <span className="font-mono">.env</span> are never shown here — use Environment for those keys.
          </span>
          <button
            type="button"
            onClick={onClose}
            className="px-4 py-2 rounded-md text-xs font-medium bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors cursor-pointer"
          >
            Close
          </button>
        </div>
      </div>
    </div>
  );
}
