import {
  ArrowUpCircle,
  CheckCircle,
  ChevronRight,
  Clock,
  Copy,
  HardDrive,
  Loader,
  Pencil,
  Plus,
  RefreshCw,
  RotateCw,
  Search,
  Server,
  Trash2,
  X,
  XCircle,
} from 'lucide-react';
import { useCallback, useEffect, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import {
  addNode,
  checkUpdates,
  cleanNodeBackupCache,
  connectNode,
  deleteNode,
  fetchNodeBackupCache,
  fetchNodeImageStats,
  fetchNodes,
  fetchProjects,
  fetchVersion,
  formatBytes,
  invalidateUpdateChecks,
  type Node,
  type NodeImageStats,
  NodeStatus,
  type Project,
  pruneNodeImages,
  timeAgo,
  triggerAgentRestart,
  triggerAgentUpdate,
  type UpdateCheckResponse,
  updateNode,
} from '../api';
import { useIntervalWhileVisible } from '../hooks/useIntervalWhileVisible';
import AgentUpdateModal from './AgentUpdateModal';
import { MODAL_NARROW, MODAL_OVERLAY } from './modalStyles';

function statusColor(status: NodeStatus) {
  if (status === NodeStatus.Online) return 'text-emerald-400';
  if (status === NodeStatus.Offline) return 'text-rose-400';
  return 'text-slate-500';
}

function StatusDot({ status }: { status: NodeStatus }) {
  const color =
    status === NodeStatus.Online ? 'bg-emerald-400' : status === NodeStatus.Offline ? 'bg-rose-400' : 'bg-slate-600';
  return <span className={`inline-block w-2 h-2 rounded-full ${color}`} />;
}

function formatMem(bytes: number | null) {
  if (!bytes) return '—';
  const gb = bytes / 1024 / 1024 / 1024;
  if (gb < 1) return `${Math.round(bytes / 1024 / 1024)} MB`;
  return `${gb.toFixed(1)} GB`;
}

// ── Add Agent Wizard ───────────────────────────────────────────────────────────

type WizardStep = 'form' | 'instructions' | 'connecting' | 'result' | 'connected';

function isAlreadyOnlineError(e: unknown): boolean {
  return e instanceof Error && e.message.includes("node status is 'online'");
}

interface AddAgentWizardProps {
  onClose: () => void;
  onAdded: () => void;
}

function AddAgentWizard({ onClose, onAdded }: AddAgentWizardProps) {
  const [step, setStep] = useState<WizardStep>('form');
  const [name, setName] = useState('');
  const [host, setHost] = useState('');
  const [port, setPort] = useState('5083');
  const [region, setRegion] = useState('');
  const [error, setError] = useState('');
  const [connecting, setConnecting] = useState(false);
  const [copied, setCopied] = useState(false);
  const [createdNodeId, setCreatedNodeId] = useState<string | null>(null);
  const [masterVersion, setMasterVersion] = useState('');

  useEffect(() => {
    fetchVersion().then(setMasterVersion);
  }, []);

  // Pin the agent to this master's version so a fresh install can't race ahead of it.
  const installCommand = masterVersion
    ? `curl -fsSL https://l8b.in | L8B_VERSION=v${masterVersion} bash -s agent`
    : 'curl -fsSL https://l8b.in | bash -s agent';

  function copyCommand() {
    navigator.clipboard.writeText(installCommand);
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  }

  async function handleAdd() {
    setConnecting(true);
    setError('');
    setStep('connecting');
    try {
      // Create the node
      let nodeId = createdNodeId;
      if (!nodeId) {
        const node = await addNode({
          name,
          host,
          agent_port: parseInt(port, 10) || 5083,
          region: region || undefined,
        });
        nodeId = node.id;
        setCreatedNodeId(nodeId);
      }
      // Try to connect via mTLS health check
      try {
        await connectNode(nodeId);
        onAdded();
        onClose();
      } catch (e: unknown) {
        if (isAlreadyOnlineError(e)) {
          onAdded();
          setStep('connected');
          return;
        }
        setError(e instanceof Error ? e.message : 'Connection failed');
        setStep('result');
      }
    } catch (e: unknown) {
      // addNode failed — node was NOT created
      setError(e instanceof Error ? e.message : 'Failed to add agent');
      setStep('instructions');
    } finally {
      setConnecting(false);
    }
  }

  async function handleRetryConnect() {
    if (!createdNodeId) return;
    setConnecting(true);
    setError('');
    setStep('connecting');
    try {
      await connectNode(createdNodeId);
      onAdded();
      setStep('connected');
    } catch (e: unknown) {
      if (isAlreadyOnlineError(e)) {
        onAdded();
        setStep('connected');
        return;
      }
      setError(e instanceof Error ? e.message : 'Connection failed');
      setStep('result');
    } finally {
      setConnecting(false);
    }
  }

  return (
    <div className={MODAL_OVERLAY}>
      <div className={`${MODAL_NARROW} bg-slate-900 border border-slate-700/60 rounded-xl shadow-2xl`}>
        {/* Header */}
        <div className="flex items-center justify-between px-6 py-4 border-b border-slate-800">
          <div className="flex items-center gap-2">
            <Server size={16} className="text-violet-400" />
            <h2 className="text-sm font-semibold text-slate-100">Add Agent</h2>
          </div>
          <button type="button" onClick={onClose} className="text-slate-500 hover:text-slate-300 text-lg leading-none">
            ×
          </button>
        </div>

        {/* Step indicator */}
        <div className="flex items-center gap-1 px-6 pt-4">
          {(['form', 'instructions', 'connecting'] as WizardStep[]).map((s, i) => (
            <div key={s} className="flex items-center gap-1">
              <div
                className={`w-6 h-6 rounded-full flex items-center justify-center text-[10px] font-medium
                ${
                  step === s || ((step === 'result' || step === 'connected') && s === 'connecting')
                    ? 'bg-violet-600 text-white'
                    : (step === 'instructions' && s === 'form') ||
                        step === 'connecting' ||
                        step === 'result' ||
                        step === 'connected'
                      ? 'bg-violet-900/50 text-violet-400'
                      : 'bg-slate-800 text-slate-500'
                }`}
              >
                {i + 1}
              </div>
              {i < 2 && <ChevronRight size={12} className="text-slate-700" />}
            </div>
          ))}
          <span className="ml-2 text-xs text-slate-500">
            {step === 'form'
              ? 'Server details'
              : step === 'instructions'
                ? 'Install agent'
                : step === 'connecting'
                  ? 'Connecting…'
                  : step === 'connected'
                    ? 'Connected'
                    : 'Verify'}
          </span>
        </div>

        <div className="px-6 py-5 space-y-4">
          {/* Step 1: Form */}
          {step === 'form' && (
            <>
              <div className="grid grid-cols-2 gap-3">
                <div className="col-span-2">
                  <label htmlFor="agent-name" className="block text-xs text-slate-400 mb-1">
                    Agent server name
                  </label>
                  <input
                    id="agent-name"
                    className="w-full bg-slate-800 border border-slate-700 rounded-lg px-3 py-2 text-sm text-slate-100 focus:outline-none focus:border-violet-500"
                    placeholder="server-eu-1"
                    value={name}
                    onChange={(e) => setName(e.target.value)}
                  />
                </div>
                <div>
                  <label htmlFor="agent-host" className="block text-xs text-slate-400 mb-1">
                    Server IP / hostname
                  </label>
                  <input
                    id="agent-host"
                    className="w-full bg-slate-800 border border-slate-700 rounded-lg px-3 py-2 text-sm text-slate-100 focus:outline-none focus:border-violet-500"
                    placeholder="10.0.0.5"
                    value={host}
                    onChange={(e) => setHost(e.target.value)}
                  />
                </div>
                <div>
                  <label htmlFor="agent-port" className="block text-xs text-slate-400 mb-1">
                    Agent port
                  </label>
                  <input
                    id="agent-port"
                    className="w-full bg-slate-800 border border-slate-700 rounded-lg px-3 py-2 text-sm text-slate-100 focus:outline-none focus:border-violet-500"
                    placeholder="5083"
                    value={port}
                    onChange={(e) => setPort(e.target.value)}
                  />
                </div>
                <div className="col-span-2">
                  <label htmlFor="agent-region" className="block text-xs text-slate-400 mb-1">
                    Region / Label <span className="text-slate-600">(optional)</span>
                  </label>
                  <input
                    id="agent-region"
                    className="w-full bg-slate-800 border border-slate-700 rounded-lg px-3 py-2 text-sm text-slate-100 focus:outline-none focus:border-violet-500"
                    placeholder="eu-west"
                    value={region}
                    onChange={(e) => setRegion(e.target.value)}
                  />
                </div>
              </div>
              <button
                type="button"
                disabled={!name || !host}
                onClick={() => setStep('instructions')}
                className="w-full py-2 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 disabled:opacity-40 disabled:cursor-not-allowed transition-colors"
              >
                Next — Install agent
              </button>
            </>
          )}

          {/* Step 2: Instructions */}
          {step === 'instructions' && (
            <>
              <p className="text-xs text-slate-400">
                SSH into <span className="text-slate-200 font-mono">{host}</span> and run this command to install the
                LiteBin agent:
              </p>
              <div className="relative bg-slate-950 border border-slate-700/60 rounded-lg p-3">
                <pre className="text-xs text-emerald-400 font-mono whitespace-pre-wrap break-all pr-8">
                  {installCommand}
                </pre>
                <button
                  type="button"
                  onClick={copyCommand}
                  className="absolute top-2 right-2 p-1.5 rounded text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors"
                  title="Copy"
                >
                  {copied ? <CheckCircle size={14} className="text-emerald-400" /> : <Copy size={14} />}
                </button>
              </div>
              {masterVersion && (
                <p className="text-xs text-slate-500">
                  Pinned to this master's version (<span className="text-slate-300 font-mono">v{masterVersion}</span>)
                  so the agent installs in sync.
                </p>
              )}
              <p className="text-xs text-slate-500">
                The script installs Docker, configures the firewall, and starts the agent on port{' '}
                <span className="text-slate-300">{port}</span>. Once it's running, click{' '}
                <span className="text-slate-300">Connect</span> to verify and register the agent.
              </p>
              {error && (
                <div className="flex items-start gap-2 p-3 rounded-lg bg-rose-500/10 border border-rose-500/20 text-xs text-rose-400">
                  <XCircle size={14} className="mt-0.5 shrink-0" />
                  {error}
                </div>
              )}
              <div className="flex gap-2">
                <button
                  type="button"
                  onClick={() => setStep('form')}
                  className="flex-1 py-2 rounded-lg text-sm text-slate-400 hover:text-slate-200 border border-slate-700 hover:border-slate-600 transition-colors"
                >
                  Back
                </button>
                <button
                  type="button"
                  onClick={handleAdd}
                  disabled={connecting}
                  className="flex-1 py-2 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 disabled:opacity-40 transition-colors"
                >
                  Add agent
                </button>
              </div>
            </>
          )}

          {/* Step 3: Connecting */}
          {step === 'connecting' && (
            <div className="flex flex-col items-center py-6 gap-3">
              <Loader size={24} className="text-violet-400 animate-spin" />
              <p className="text-sm text-slate-400">
                Adding and connecting to{' '}
                <span className="text-slate-200">
                  {host}:{port}
                </span>
                …
              </p>
              <p className="text-xs text-slate-600">Verifying mTLS health check</p>
            </div>
          )}

          {/* Step 4: Result (connect failed after node was created) */}
          {step === 'result' && createdNodeId && (
            <>
              <div className="flex flex-col items-center py-4 gap-3">
                <div className="flex items-center gap-2">
                  <div className="w-8 h-8 rounded-full bg-emerald-500/10 border border-emerald-500/20 flex items-center justify-center">
                    <CheckCircle size={16} className="text-emerald-400" />
                  </div>
                  <span className="text-sm font-medium text-slate-100">{name} added</span>
                </div>
                <p className="text-xs text-slate-500">The agent server was added. Connection verification failed:</p>
                <div className="w-full flex items-start gap-2 p-3 rounded-lg bg-rose-500/10 border border-rose-500/20 text-xs text-rose-400">
                  <XCircle size={14} className="mt-0.5 shrink-0" />
                  {error}
                </div>
                <p className="text-xs text-slate-600">You can retry now or later from the agent card.</p>
              </div>
              <div className="flex gap-2">
                <button
                  type="button"
                  onClick={() => {
                    onAdded();
                    onClose();
                  }}
                  className="flex-1 py-2 rounded-lg text-sm text-slate-400 hover:text-slate-200 border border-slate-700 hover:border-slate-600 transition-colors"
                >
                  Close
                </button>
                <button
                  type="button"
                  onClick={handleRetryConnect}
                  disabled={connecting}
                  className="flex-1 py-2 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 disabled:opacity-40 disabled:cursor-not-allowed transition-colors"
                >
                  {connecting ? 'Connecting…' : 'Connect'}
                </button>
              </div>
            </>
          )}

          {/* Step 4b: Connected */}
          {step === 'connected' && (
            <>
              <div className="flex flex-col items-center py-4 gap-3">
                <div className="w-10 h-10 rounded-full bg-emerald-500/10 border border-emerald-500/20 flex items-center justify-center">
                  <CheckCircle size={20} className="text-emerald-400" />
                </div>
                <div className="text-center">
                  <h3 className="text-sm font-semibold text-slate-100">{name} is connected</h3>
                  <p className="text-xs text-slate-400 mt-1">The agent is online and ready to receive deployments.</p>
                </div>
              </div>
              <button
                type="button"
                onClick={onClose}
                className="w-full py-2 rounded-lg text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors"
              >
                Done
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}

// ── Backup Cache Modal ─────────────────────────────────────────────────────────

type CacheModalState = 'loading' | 'confirming' | 'cleaning' | 'success' | 'error';

interface BackupCacheModalProps {
  nodeId: string;
  nodeName: string;
  onClose: () => void;
}

function BackupCacheModal({ nodeId, nodeName, onClose }: BackupCacheModalProps) {
  const [state, setState] = useState<CacheModalState>('loading');
  const [imageBytes, setImageBytes] = useState(0);
  const [rusticBytes, setRusticBytes] = useState(0);
  const [clearImages, setClearImages] = useState(false);
  const [clearRustic, setClearRustic] = useState(false);
  const [reclaimed, setReclaimed] = useState(0);
  const [error, setError] = useState('');

  useEffect(() => {
    let active = true;
    fetchNodeBackupCache(nodeId)
      .then((usage) => {
        if (!active) return;
        setImageBytes(usage.image_cache_bytes);
        setRusticBytes(usage.rustic_cache_bytes);
        setState('confirming');
      })
      .catch((e: unknown) => {
        if (!active) return;
        setError(e instanceof Error ? e.message : 'Failed to fetch backup cache usage');
        setState('error');
      });
    return () => {
      active = false;
    };
  }, [nodeId]);

  async function handleConfirm() {
    setState('cleaning');
    try {
      const res = await cleanNodeBackupCache(nodeId, {
        image_cache: clearImages,
        rustic_cache: clearRustic,
      });
      setReclaimed(res.bytes_reclaimed);
      setImageBytes(res.image_cache_bytes);
      setRusticBytes(res.rustic_cache_bytes);
      setState('success');
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : 'Failed to clear backup cache');
      setState('error');
    }
  }

  return (
    <div className={MODAL_OVERLAY}>
      <div className={`${MODAL_NARROW} bg-slate-900 border border-slate-700/60 rounded-xl shadow-2xl`}>
        <div className="px-6 py-5 space-y-4">
          {state === 'loading' && (
            <div className="flex flex-col items-center py-4 gap-3">
              <Loader size={24} className="text-sky-400 animate-spin" />
              <p className="text-sm text-slate-400">
                Checking cache usage on <span className="text-slate-200">{nodeName}</span>…
              </p>
            </div>
          )}

          {state === 'confirming' && (
            <>
              <div className="flex items-center gap-3">
                <div className="w-9 h-9 rounded-lg bg-sky-500/10 border border-sky-500/20 flex items-center justify-center shrink-0">
                  <HardDrive size={16} className="text-sky-400" />
                </div>
                <div>
                  <h3 className="text-sm font-semibold text-slate-100">Clear LiteBin backup cache</h3>
                  <p className="text-xs text-slate-500 mt-0.5">{nodeName}</p>
                </div>
              </div>
              <p className="text-xs text-slate-400">
                Select LiteBin-managed caches to delete. Both are safe to remove and will be rebuilt on the next backup.
              </p>
              <div className="space-y-2">
                <label className="flex items-start gap-2.5 p-2.5 rounded-lg border border-slate-800 hover:border-slate-700 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={clearImages}
                    onChange={(e) => setClearImages(e.target.checked)}
                    className="mt-0.5 accent-sky-500"
                  />
                  <div className="flex-1 min-w-0">
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-xs font-medium text-slate-200">Uploaded image cache</span>
                      <span className="text-xs text-slate-400 font-mono">{formatBytes(imageBytes)}</span>
                    </div>
                    <p className="text-[11px] text-slate-500 mt-0.5">
                      <code className="text-slate-400">.l8b-image-cache</code> — next backup re-exports uploaded images.
                    </p>
                  </div>
                </label>
                <label className="flex items-start gap-2.5 p-2.5 rounded-lg border border-slate-800 hover:border-slate-700 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={clearRustic}
                    onChange={(e) => setClearRustic(e.target.checked)}
                    className="mt-0.5 accent-sky-500"
                  />
                  <div className="flex-1 min-w-0">
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-xs font-medium text-slate-200">Rustic metadata cache</span>
                      <span className="text-xs text-slate-400 font-mono">{formatBytes(rusticBytes)}</span>
                    </div>
                    <p className="text-[11px] text-slate-500 mt-0.5">
                      <code className="text-slate-400">.l8b-rustic-cache</code> — next backup re-downloads repo indexes.
                    </p>
                  </div>
                </label>
              </div>
              <div className="flex gap-2">
                <button
                  type="button"
                  onClick={onClose}
                  className="flex-1 py-2 rounded-lg text-sm text-slate-400 hover:text-slate-200 border border-slate-700 hover:border-slate-600 transition-colors"
                >
                  Cancel
                </button>
                <button
                  type="button"
                  disabled={!clearImages && !clearRustic}
                  onClick={handleConfirm}
                  className="flex-1 py-2 rounded-lg text-sm font-medium bg-sky-500/80 text-white hover:bg-sky-500 disabled:opacity-40 disabled:cursor-not-allowed transition-colors"
                >
                  Clear selected
                </button>
              </div>
            </>
          )}

          {state === 'cleaning' && (
            <div className="flex flex-col items-center py-4 gap-3">
              <Loader size={24} className="text-sky-400 animate-spin" />
              <p className="text-sm text-slate-400">
                Clearing backup cache on <span className="text-slate-200">{nodeName}</span>…
              </p>
            </div>
          )}

          {state === 'success' && (
            <>
              <div className="flex flex-col items-center py-4 gap-3">
                <div className="w-10 h-10 rounded-full bg-emerald-500/10 border border-emerald-500/20 flex items-center justify-center">
                  <CheckCircle size={20} className="text-emerald-400" />
                </div>
                <div className="text-center">
                  <h3 className="text-sm font-semibold text-slate-100">Cache cleared</h3>
                  <p className="text-xs text-slate-400 mt-1">
                    Reclaimed <span className="text-emerald-400 font-medium">{formatBytes(reclaimed)}</span>
                  </p>
                </div>
              </div>
              <button
                type="button"
                onClick={onClose}
                className="w-full py-2 rounded-lg text-sm font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 transition-colors"
              >
                Done
              </button>
            </>
          )}

          {state === 'error' && (
            <>
              <div className="flex flex-col items-center py-4 gap-3">
                <div className="w-10 h-10 rounded-full bg-rose-500/10 border border-rose-500/20 flex items-center justify-center">
                  <XCircle size={20} className="text-rose-400" />
                </div>
                <div className="text-center">
                  <h3 className="text-sm font-semibold text-slate-100">Cache cleanup failed</h3>
                  <p className="text-xs text-rose-400 mt-1">{error}</p>
                </div>
              </div>
              <button
                type="button"
                onClick={onClose}
                className="w-full py-2 rounded-lg text-sm font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 transition-colors"
              >
                OK
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}

// ── Prune Modal ────────────────────────────────────────────────────────────────

type PruneModalState = 'confirming' | 'pruning' | 'success' | 'error';

interface PruneModalProps {
  nodeName: string;
  danglingCount: number;
  danglingSize: number;
  state: PruneModalState;
  reclaimed: number | null;
  error: string;
  onConfirm: () => void;
  onClose: () => void;
}

function PruneModal({
  nodeName,
  danglingCount,
  danglingSize,
  state,
  reclaimed,
  error,
  onConfirm,
  onClose,
}: PruneModalProps) {
  return (
    <div className={MODAL_OVERLAY}>
      <div className={`${MODAL_NARROW} bg-slate-900 border border-slate-700/60 rounded-xl shadow-2xl`}>
        <div className="px-6 py-5 space-y-4">
          {state === 'confirming' && (
            <>
              <div className="flex items-center gap-3">
                <div className="w-9 h-9 rounded-lg bg-amber-500/10 border border-amber-500/20 flex items-center justify-center shrink-0">
                  <Trash2 size={16} className="text-amber-400" />
                </div>
                <div>
                  <h3 className="text-sm font-semibold text-slate-100">Prune dangling images</h3>
                  <p className="text-xs text-slate-500 mt-0.5">{nodeName}</p>
                </div>
              </div>
              <p className="text-xs text-slate-400">
                This will remove{' '}
                <span className="text-amber-400 font-medium">
                  {danglingCount} dangling image{danglingCount !== 1 ? 's' : ''}
                </span>{' '}
                and free up <span className="text-amber-400 font-medium">{formatBytes(danglingSize)}</span> of disk
                space. This action cannot be undone.
              </p>
              <div className="flex gap-2">
                <button
                  type="button"
                  onClick={onClose}
                  className="flex-1 py-2 rounded-lg text-sm text-slate-400 hover:text-slate-200 border border-slate-700 hover:border-slate-600 transition-colors"
                >
                  Cancel
                </button>
                <button
                  type="button"
                  onClick={onConfirm}
                  className="flex-1 py-2 rounded-lg text-sm font-medium bg-amber-500/80 text-white hover:bg-amber-500 transition-colors"
                >
                  Prune
                </button>
              </div>
            </>
          )}

          {state === 'pruning' && (
            <div className="flex flex-col items-center py-4 gap-3">
              <Loader size={24} className="text-amber-400 animate-spin" />
              <p className="text-sm text-slate-400">
                Pruning images on <span className="text-slate-200">{nodeName}</span>…
              </p>
            </div>
          )}

          {state === 'success' && (
            <>
              <div className="flex flex-col items-center py-4 gap-3">
                <div className="w-10 h-10 rounded-full bg-emerald-500/10 border border-emerald-500/20 flex items-center justify-center">
                  <CheckCircle size={20} className="text-emerald-400" />
                </div>
                <div className="text-center">
                  <h3 className="text-sm font-semibold text-slate-100">Prune complete</h3>
                  <p className="text-xs text-slate-400 mt-1">
                    Reclaimed <span className="text-emerald-400 font-medium">{formatBytes(reclaimed ?? 0)}</span> from{' '}
                    {danglingCount} image{danglingCount !== 1 ? 's' : ''}
                  </p>
                </div>
              </div>
              <button
                type="button"
                onClick={onClose}
                className="w-full py-2 rounded-lg text-sm font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 transition-colors"
              >
                OK
              </button>
            </>
          )}

          {state === 'error' && (
            <>
              <div className="flex flex-col items-center py-4 gap-3">
                <div className="w-10 h-10 rounded-full bg-rose-500/10 border border-rose-500/20 flex items-center justify-center">
                  <XCircle size={20} className="text-rose-400" />
                </div>
                <div className="text-center">
                  <h3 className="text-sm font-semibold text-slate-100">Prune failed</h3>
                  <p className="text-xs text-rose-400 mt-1">{error}</p>
                </div>
              </div>
              <button
                type="button"
                onClick={onClose}
                className="w-full py-2 rounded-lg text-sm font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 transition-colors"
              >
                OK
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}

// ── Nodes Page ─────────────────────────────────────────────────────────────────

function EditNodeModal({ node, onClose, onSaved }: { node: Node; onClose: () => void; onSaved: () => void }) {
  const isLocal = node.id === 'local';
  const [name, setName] = useState(node.name);
  const [host, setHost] = useState(node.host);
  const [port, setPort] = useState(String(node.agent_port || 5083));
  const [region, setRegion] = useState(node.region ?? '');
  const [publicIp, setPublicIp] = useState(node.public_ip ?? '');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');

  async function handleSave(e: React.FormEvent) {
    e.preventDefault();
    if (!name.trim()) {
      setError('Name cannot be empty');
      return;
    }
    if (!isLocal && !host.trim()) {
      setError('Host / IP cannot be empty');
      return;
    }
    setSaving(true);
    setError('');
    try {
      await updateNode(
        node.id,
        isLocal
          ? {
              name: name.trim(),
              region: region.trim(),
              public_ip: publicIp.trim(),
            }
          : {
              name: name.trim(),
              host: host.trim(),
              agent_port: parseInt(port, 10) || 5083,
              region: region.trim(),
            },
      );
      onSaved();
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to update node');
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className={MODAL_OVERLAY}>
      <div className={`${MODAL_NARROW} bg-slate-900 border border-slate-700/60 rounded-xl shadow-2xl`}>
        <div className="flex items-center justify-between px-5 py-4 border-b border-slate-800">
          <div className="flex items-center gap-2">
            <Pencil size={15} className="text-violet-400" />
            <h2 className="text-sm font-semibold text-slate-100">Edit {isLocal ? 'Local Node' : 'Agent'}</h2>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="p-1 rounded text-slate-400 hover:text-slate-200 hover:bg-slate-800 transition-colors cursor-pointer"
          >
            <X size={15} />
          </button>
        </div>
        <form onSubmit={handleSave} className="p-5 space-y-3.5">
          <div>
            <label htmlFor="edit-node-name" className="block text-xs text-slate-400 mb-1">
              Name
            </label>
            <input
              id="edit-node-name"
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
              className="w-full px-3 py-2 rounded-lg bg-slate-800/70 border border-slate-700/60 text-sm text-slate-100 focus:outline-none focus:border-violet-500/60"
            />
          </div>
          {!isLocal ? (
            <div className="grid grid-cols-3 gap-2.5">
              <div className="col-span-2">
                <label htmlFor="edit-node-host" className="block text-xs text-slate-400 mb-1">
                  Host / IP
                </label>
                <input
                  id="edit-node-host"
                  type="text"
                  value={host}
                  onChange={(e) => setHost(e.target.value)}
                  className="w-full px-3 py-2 rounded-lg bg-slate-800/70 border border-slate-700/60 text-sm text-slate-100 font-mono focus:outline-none focus:border-violet-500/60"
                />
              </div>
              <div>
                <label htmlFor="edit-node-port" className="block text-xs text-slate-400 mb-1">
                  Port
                </label>
                <input
                  id="edit-node-port"
                  type="number"
                  min={1}
                  max={65535}
                  value={port}
                  onChange={(e) => setPort(e.target.value)}
                  className="w-full px-3 py-2 rounded-lg bg-slate-800/70 border border-slate-700/60 text-sm text-slate-100 font-mono focus:outline-none focus:border-violet-500/60"
                />
              </div>
            </div>
          ) : (
            <div>
              <label htmlFor="edit-node-public-ip" className="block text-xs text-slate-400 mb-1">
                Public IP
              </label>
              <input
                id="edit-node-public-ip"
                type="text"
                value={publicIp}
                onChange={(e) => setPublicIp(e.target.value)}
                placeholder="Auto-detected"
                className="w-full px-3 py-2 rounded-lg bg-slate-800/70 border border-slate-700/60 text-sm text-slate-100 font-mono focus:outline-none focus:border-violet-500/60"
              />
            </div>
          )}
          <div>
            <label htmlFor="edit-node-region" className="block text-xs text-slate-400 mb-1">
              Region / Label <span className="text-slate-600">(optional)</span>
            </label>
            <input
              id="edit-node-region"
              type="text"
              value={region}
              onChange={(e) => setRegion(e.target.value)}
              placeholder="e.g. us-east"
              className="w-full px-3 py-2 rounded-lg bg-slate-800/70 border border-slate-700/60 text-sm text-slate-100 focus:outline-none focus:border-violet-500/60"
            />
          </div>
          {error && (
            <div className="p-2.5 rounded-lg bg-rose-500/10 border border-rose-500/20 text-xs text-rose-400">
              {error}
            </div>
          )}
          <div className="flex gap-2 pt-1">
            <button
              type="button"
              onClick={onClose}
              className="flex-1 py-2 rounded-lg text-xs font-medium bg-slate-800 text-slate-300 hover:bg-slate-700 transition-colors cursor-pointer"
            >
              Cancel
            </button>
            <button
              type="submit"
              disabled={saving}
              className="flex-1 inline-flex items-center justify-center gap-1.5 py-2 rounded-lg text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 disabled:opacity-50 transition-colors cursor-pointer"
            >
              {saving && <Loader size={12} className="animate-spin" />}
              Save
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}

interface NodesPageProps {
  onBack: () => void;
}

export default function NodesPage({ onBack }: NodesPageProps) {
  const navigate = useNavigate();
  const [nodes, setNodes] = useState<Node[]>([]);
  const [projects, setProjects] = useState<Project[]>([]);
  const [imageStats, setImageStats] = useState<NodeImageStats[]>([]);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [showAdd, setShowAdd] = useState(false);
  const [editingNode, setEditingNode] = useState<Node | null>(null);
  const [removing, setRemoving] = useState<string | null>(null);
  const [connecting, setConnecting] = useState<string | null>(null);
  const [updatingNode, setUpdatingNode] = useState<string | null>(null);
  const [updateInfo, setUpdateInfo] = useState<UpdateCheckResponse | null>(null);
  const [agentUpdateModal, setAgentUpdateModal] = useState<{
    nodeId: string;
    nodeName: string;
    fromVersion: string | null;
    targetVersion: string | null;
    initialRestartOnly: boolean;
  } | null>(null);
  const [pruning, setPruning] = useState<string | null>(null);
  const [error, setError] = useState('');
  const [deleteModal, setDeleteModal] = useState<{
    nodeId: string;
    nodeName: string;
    state: 'confirming' | 'deleting' | 'error';
    error: string;
  } | null>(null);
  const [pruneModal, setPruneModal] = useState<{
    nodeId: string;
    nodeName: string;
    danglingCount: number;
    danglingSize: number;
    state: 'confirming' | 'pruning' | 'success' | 'error';
    reclaimed: number | null;
    error: string;
  } | null>(null);
  const [cacheModal, setCacheModal] = useState<{ nodeId: string; nodeName: string } | null>(null);

  const load = useCallback(async (fresh = false) => {
    setRefreshing(true);
    const startedAt = Date.now();
    if (fresh) invalidateUpdateChecks();
    const fetchAll = () =>
      Promise.all([
        fetchNodes(),
        fetchNodeImageStats().catch(() => []),
        fetchProjects(),
        checkUpdates().catch(() => null),
      ]);
    try {
      let result: Awaited<ReturnType<typeof fetchAll>>;
      try {
        result = await fetchAll();
      } catch {
        // Retry once immediately on transient connection drops (e.g. HTTP/3 / Caddy reload)
        result = await fetchAll();
      }
      const [n, stats, p, upd] = result;
      setNodes(n);
      setImageStats(stats);
      setProjects(p);
      setUpdateInfo(upd);
      setError('');
    } catch {
      setError('Failed to load agents');
    } finally {
      setLoading(false);
      // Tailwind's `animate-spin` is 1s per rotation; keep spinning at least 1 full turn.
      const remaining = 1000 - (Date.now() - startedAt);
      if (remaining > 0) {
        setTimeout(() => setRefreshing(false), remaining);
      } else {
        setRefreshing(false);
      }
    }
  }, []);

  function openAgentModal(node: Node, initialRestartOnly: boolean) {
    setAgentUpdateModal({
      nodeId: node.id,
      nodeName: node.name,
      fromVersion: node.version,
      targetVersion: updateInfo?.latest_version ?? updateInfo?.current_version ?? null,
      initialRestartOnly,
    });
  }

  async function handleUpdateAgent(node: Node) {
    setUpdatingNode(node.id);
    setError('');
    try {
      await triggerAgentUpdate(node.id);
      openAgentModal(node, false);
    } catch (e) {
      const msg = e instanceof Error ? e.message : 'Failed to start agent update';
      if (msg.toLowerCase().includes('already in progress')) {
        openAgentModal(node, false);
      } else {
        setError(msg);
      }
    } finally {
      setUpdatingNode(null);
    }
  }

  async function handleRestartAgent(node: Node) {
    setUpdatingNode(node.id);
    setError('');
    try {
      await triggerAgentRestart(node.id);
      openAgentModal(node, true);
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Failed to restart agent');
    } finally {
      setUpdatingNode(null);
    }
  }

  useIntervalWhileVisible(() => void load(), 30000);

  async function handleRemove(id: string) {
    setRemoving(id);
    setDeleteModal((prev) => (prev ? { ...prev, state: 'deleting' } : null));
    try {
      await deleteNode(id);
      setDeleteModal(null);
      await load();
    } catch (e: unknown) {
      setDeleteModal((prev) =>
        prev
          ? {
              ...prev,
              state: 'error',
              error: e instanceof Error ? e.message : 'Failed to remove agent',
            }
          : null,
      );
    } finally {
      setRemoving(null);
    }
  }

  async function handleConnect(id: string) {
    setConnecting(id);
    setError('');
    try {
      await connectNode(id);
      await load();
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : 'Failed to connect to agent');
    } finally {
      setConnecting(null);
    }
  }

  async function handlePruneConfirm() {
    if (!pruneModal) return;
    const { nodeId } = pruneModal;
    setPruning(nodeId);
    setPruneModal((prev) => (prev ? { ...prev, state: 'pruning' } : null));
    try {
      const result = await pruneNodeImages(nodeId);
      setPruneModal((prev) => (prev ? { ...prev, state: 'success', reclaimed: result.bytes_reclaimed } : null));
      await load();
    } catch (e: unknown) {
      setPruneModal((prev) =>
        prev
          ? {
              ...prev,
              state: 'error',
              error: e instanceof Error ? e.message : 'Failed to prune images',
            }
          : null,
      );
    } finally {
      setPruning(null);
    }
  }

  return (
    <div className="flex-1 bg-slate-950 text-slate-200">
      <header className="border-b border-slate-800/80 bg-slate-900/50 backdrop-blur-md sticky top-0 z-40">
        <div className="max-w-6xl mx-auto px-4 sm:px-6 py-3 sm:py-4 flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
          <div className="flex items-center justify-between w-full sm:w-auto">
            <div className="flex items-center gap-3">
              <button
                type="button"
                onClick={onBack}
                className="text-slate-500 hover:text-slate-300 text-sm transition-colors"
              >
                ← Back
              </button>
              <div className="w-px h-4 bg-slate-700" />
              <Server size={16} className="text-violet-400" />
              <h1 className="text-sm font-semibold text-slate-100">Agents</h1>
            </div>
            <button
              type="button"
              onClick={() => void load(true)}
              disabled={refreshing}
              className="sm:hidden p-1.5 rounded-md text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors disabled:opacity-60 cursor-pointer"
              title="Refresh"
            >
              <RefreshCw size={14} className={refreshing ? 'animate-spin' : ''} />
            </button>
          </div>
          <div className="flex items-center justify-end gap-2 sm:justify-start">
            <button
              type="button"
              onClick={() => void load(true)}
              disabled={refreshing}
              className="hidden sm:inline-flex p-1.5 rounded-md text-slate-500 hover:text-slate-300 hover:bg-slate-800 transition-colors disabled:opacity-60 cursor-pointer"
              title="Refresh"
            >
              <RefreshCw size={14} className={refreshing ? 'animate-spin' : ''} />
            </button>
            <button
              type="button"
              onClick={() => navigate('/manage/import')}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs font-medium bg-slate-800 text-slate-300 hover:bg-slate-700 border border-slate-700/60 transition-colors"
            >
              <Search size={13} />
              Scan &amp; Import
            </button>
            <button
              type="button"
              onClick={() => setShowAdd(true)}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors"
            >
              <Plus size={13} />
              Add agent
            </button>
          </div>
        </div>
      </header>

      <main className="max-w-6xl mx-auto px-6 py-6">
        {error && (
          <div className="mb-4 p-3 rounded-lg bg-rose-500/10 border border-rose-500/20 text-xs text-rose-400">
            {error}
          </div>
        )}

        {loading ? (
          <div className="flex items-center justify-center py-20">
            <div className="w-6 h-6 border-2 border-slate-700 border-t-violet-500 rounded-full animate-spin" />
          </div>
        ) : (
          <div className="space-y-3">
            {nodes.map((node) => {
              const stats = imageStats.find((s) => s.node_id === node.id)?.image_stats;
              const agentUpdate = updateInfo?.agents.find((a) => a.id === node.id);
              return (
                <div
                  key={node.id}
                  className="p-4 rounded-xl bg-slate-900/60 border border-slate-800/60 hover:border-slate-700/60 transition-colors"
                >
                  {/* Top row: icon + name + badges | status */}
                  <div className="flex items-start gap-3">
                    <div className="w-9 h-9 rounded-lg bg-slate-800 border border-slate-700/50 flex items-center justify-center shrink-0 mt-0.5">
                      <Server size={16} className="text-slate-400" />
                    </div>
                    <div className="flex-1 min-w-0">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="text-sm font-medium text-slate-100">{node.name}</span>
                        {node.id === 'local' && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded bg-violet-500/20 text-violet-400">
                            local
                          </span>
                        )}
                        {node.recommended && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded bg-emerald-500/15 text-emerald-400">
                            recommended
                          </span>
                        )}
                        {node.architecture && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded bg-slate-800 text-slate-500">
                            {node.architecture}
                          </span>
                        )}
                        {node.version && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded bg-slate-800 text-slate-600">
                            v{node.version}
                          </span>
                        )}
                        {node.region && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded bg-slate-800 text-slate-500">
                            {node.region}
                          </span>
                        )}
                      </div>
                      <span className="text-xs font-mono text-slate-600 truncate">{node.id}</span>
                    </div>
                    <div className="flex items-center gap-3 shrink-0">
                      <div className="flex items-center gap-1.5">
                        <StatusDot status={node.status} />
                        <span className={`text-xs ${statusColor(node.status)}`}>{node.status}</span>
                      </div>
                      {node.fail_count > 0 && (
                        <span className="text-[10px] px-1.5 py-0.5 rounded bg-rose-500/10 text-rose-400">
                          {node.fail_count} fail{node.fail_count > 1 ? 's' : ''}
                        </span>
                      )}
                      {(node.status === NodeStatus.PendingSetup || node.status === NodeStatus.Offline) && (
                        <button
                          type="button"
                          onClick={() => handleConnect(node.id)}
                          disabled={connecting === node.id}
                          className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium bg-violet-500/15 text-violet-400 border border-violet-500/25 hover:bg-violet-500/25 disabled:opacity-40 transition-colors"
                        >
                          {connecting === node.id ? (
                            <Loader size={11} className="animate-spin" />
                          ) : (
                            <RefreshCw size={11} />
                          )}
                          {connecting === node.id
                            ? 'Connecting…'
                            : node.status === NodeStatus.Offline
                              ? 'Recheck'
                              : 'Connect'}
                        </button>
                      )}
                      {node.id !== 'local' && node.status === NodeStatus.Online && agentUpdate?.updating && (
                        <button
                          type="button"
                          onClick={() => openAgentModal(node, false)}
                          className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium bg-violet-500/15 text-violet-300 border border-violet-500/25 hover:bg-violet-500/25 transition-colors cursor-pointer"
                          title="View agent update progress"
                        >
                          <Loader size={11} className="animate-spin" />
                          Updating…
                        </button>
                      )}
                      {node.id !== 'local' &&
                        node.status === NodeStatus.Online &&
                        !agentUpdate?.updating &&
                        agentUpdate?.pending_restart && (
                          <button
                            type="button"
                            onClick={() => handleRestartAgent(node)}
                            disabled={updatingNode === node.id}
                            className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium bg-amber-500/15 text-amber-300 border border-amber-500/25 hover:bg-amber-500/25 disabled:opacity-40 transition-colors cursor-pointer"
                            title="Restart agent containers to apply staged update"
                          >
                            {updatingNode === node.id ? (
                              <Loader size={11} className="animate-spin" />
                            ) : (
                              <RotateCw size={11} />
                            )}
                            Restart now
                          </button>
                        )}
                      {node.id !== 'local' &&
                        node.status === NodeStatus.Online &&
                        !agentUpdate?.updating &&
                        !agentUpdate?.pending_restart &&
                        agentUpdate?.update_available && (
                          <button
                            type="button"
                            onClick={() => handleUpdateAgent(node)}
                            disabled={updatingNode === node.id}
                            className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium bg-amber-500/15 text-amber-300 border border-amber-500/25 hover:bg-amber-500/25 disabled:opacity-40 transition-colors cursor-pointer"
                            title={`Update agent to v${updateInfo?.latest_version ?? updateInfo?.current_version ?? 'latest'}`}
                          >
                            {updatingNode === node.id ? (
                              <Loader size={11} className="animate-spin" />
                            ) : (
                              <ArrowUpCircle size={11} />
                            )}
                            {updatingNode === node.id ? 'Starting…' : 'Update'}
                          </button>
                        )}
                      <button
                        type="button"
                        onClick={() => setEditingNode(node)}
                        className="p-1.5 rounded text-slate-600 hover:text-slate-200 hover:bg-slate-800 transition-colors cursor-pointer"
                        title="Edit node"
                      >
                        <Pencil size={14} />
                      </button>
                      {node.id !== 'local' && (
                        <button
                          type="button"
                          onClick={() =>
                            setDeleteModal({
                              nodeId: node.id,
                              nodeName: node.name,
                              state: 'confirming',
                              error: '',
                            })
                          }
                          disabled={removing === node.id}
                          className="p-1.5 rounded text-slate-600 hover:text-rose-400 hover:bg-rose-500/10 transition-colors disabled:opacity-40"
                          title="Remove agent"
                        >
                          {removing === node.id ? <Loader size={14} className="animate-spin" /> : <Trash2 size={14} />}
                        </button>
                      )}
                    </div>
                  </div>

                  {/* Details grid */}
                  <div className="mt-3 grid grid-cols-2 sm:grid-cols-4 gap-2">
                    <div className="bg-slate-800/40 rounded-md px-2.5 py-1.5">
                      <span className="text-[10px] text-slate-600 uppercase tracking-wider block">Address</span>
                      <span className="text-xs text-slate-400 font-mono truncate">
                        {node.id === 'local' ? node.public_ip || node.host : `${node.host}:${node.agent_port}`}
                      </span>
                    </div>
                    <div className="bg-slate-800/40 rounded-md px-2.5 py-1.5">
                      <span className="text-[10px] text-slate-600 uppercase tracking-wider block">Resources</span>
                      <span className="text-xs text-slate-400">
                        {node.total_memory
                          ? `${node.available_memory != null ? `${formatMem(node.available_memory)}/` : ''}${formatMem(node.total_memory)}`
                          : '—'}
                        {node.total_cpu ? ` · ${Math.round(node.total_cpu)} vCPU` : ''}
                      </span>
                    </div>
                    <div className="bg-slate-800/40 rounded-md px-2.5 py-1.5">
                      <span className="text-[10px] text-slate-600 uppercase tracking-wider block">Projects</span>
                      <span className="text-xs text-slate-400">
                        {projects.filter((p) => p.node_id === node.id).length}
                        <span className="text-slate-600 ml-1">
                          (
                          {projects
                            .filter((p) => p.node_id === node.id)
                            .reduce((sum, p) => sum + (p.service_count || 0), 0)}{' '}
                          services)
                        </span>
                      </span>
                    </div>
                    <div className="bg-slate-800/40 rounded-md px-2.5 py-1.5">
                      <span className="text-[10px] text-slate-600 uppercase tracking-wider block">Disk</span>
                      <span className="text-xs text-slate-400">
                        {node.disk_free != null ? `${formatBytes(node.disk_free)} free` : '—'}
                      </span>
                    </div>
                  </div>

                  {/* Last seen + images + scan button */}
                  <div className="mt-2 flex flex-wrap items-center justify-between gap-y-2 gap-x-2">
                    <div className="flex flex-wrap items-center gap-2">
                      {node.last_seen_at && (
                        <span className="text-[10px] text-slate-600 flex items-center gap-1">
                          <Clock size={10} />
                          Last seen {timeAgo(node.last_seen_at)}
                        </span>
                      )}
                      {stats && stats.total_count > 0 && (
                        <span className="text-xs text-slate-500">
                          Images: {stats.total_count} ({formatBytes(stats.total_size)})
                        </span>
                      )}
                    </div>
                    <div className="flex items-center gap-2">
                      {node.status === NodeStatus.Online && (
                        <button
                          type="button"
                          onClick={() => navigate(`/manage/import?node=${node.id}`)}
                          className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium bg-violet-500/10 text-violet-400 border border-violet-500/20 hover:bg-violet-500/20 transition-colors cursor-pointer"
                          title="Scan for existing containers"
                        >
                          <Search size={11} />
                          Scan & Import
                        </button>
                      )}
                      {stats && stats.dangling_count > 0 && (
                        <span className="flex items-center gap-1.5">
                          <span className="text-xs text-amber-400">
                            {stats.dangling_count} dangling ({formatBytes(stats.dangling_size)})
                          </span>
                          <button
                            type="button"
                            onClick={() =>
                              setPruneModal({
                                nodeId: node.id,
                                nodeName: node.name,
                                danglingCount: stats.dangling_count,
                                danglingSize: stats.dangling_size,
                                state: 'confirming',
                                reclaimed: null,
                                error: '',
                              })
                            }
                            disabled={pruning === node.id}
                            className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium bg-amber-500/15 text-amber-400 border border-amber-500/25 hover:bg-amber-500/25 disabled:opacity-40 transition-colors cursor-pointer"
                          >
                            <Trash2 size={11} />
                            {pruning === node.id ? 'Pruning…' : 'Prune'}
                          </button>
                        </span>
                      )}
                      {node.status === 'online' && (
                        <button
                          type="button"
                          onClick={() => setCacheModal({ nodeId: node.id, nodeName: node.name })}
                          title="Clear LiteBin backup caches"
                          className="inline-flex items-center gap-1 px-2 py-1 rounded-md text-xs font-medium bg-sky-500/10 text-sky-400 border border-sky-500/20 hover:bg-sky-500/20 transition-colors cursor-pointer"
                        >
                          <HardDrive size={11} />
                          Cache
                        </button>
                      )}
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </main>

      {showAdd && <AddAgentWizard onClose={() => setShowAdd(false)} onAdded={load} />}

      {deleteModal && (
        <div className={MODAL_OVERLAY}>
          <div className={`${MODAL_NARROW} bg-slate-900 border border-slate-700/60 rounded-xl shadow-2xl`}>
            <div className="px-6 py-5 space-y-4">
              {deleteModal.state === 'confirming' && (
                <>
                  <div className="flex items-center gap-3">
                    <div className="w-9 h-9 rounded-lg bg-rose-500/10 border border-rose-500/20 flex items-center justify-center shrink-0">
                      <Trash2 size={16} className="text-rose-400" />
                    </div>
                    <div>
                      <h3 className="text-sm font-semibold text-slate-100">Remove agent</h3>
                      <p className="text-xs text-slate-500 mt-0.5">{deleteModal.nodeName}</p>
                    </div>
                  </div>
                  <p className="text-xs text-slate-400">
                    This will remove <span className="text-rose-400 font-medium">{deleteModal.nodeName}</span> from the
                    dashboard. Any containers running on this agent will not be affected. This action cannot be undone.
                  </p>
                  <div className="flex gap-2">
                    <button
                      type="button"
                      onClick={() => setDeleteModal(null)}
                      className="flex-1 py-2 rounded-lg text-sm text-slate-400 hover:text-slate-200 border border-slate-700 hover:border-slate-600 transition-colors"
                    >
                      Cancel
                    </button>
                    <button
                      type="button"
                      onClick={() => handleRemove(deleteModal.nodeId)}
                      className="flex-1 py-2 rounded-lg text-sm font-medium bg-rose-500/80 text-white hover:bg-rose-500 transition-colors"
                    >
                      Remove
                    </button>
                  </div>
                </>
              )}

              {deleteModal.state === 'deleting' && (
                <div className="flex flex-col items-center py-4 gap-3">
                  <Loader size={24} className="text-rose-400 animate-spin" />
                  <p className="text-sm text-slate-400">
                    Removing <span className="text-slate-200">{deleteModal.nodeName}</span>…
                  </p>
                </div>
              )}

              {deleteModal.state === 'error' && (
                <>
                  <div className="flex flex-col items-center py-4 gap-3">
                    <div className="w-10 h-10 rounded-full bg-rose-500/10 border border-rose-500/20 flex items-center justify-center">
                      <XCircle size={20} className="text-rose-400" />
                    </div>
                    <div className="text-center">
                      <h3 className="text-sm font-semibold text-slate-100">Failed to remove agent</h3>
                      <p className="text-xs text-rose-400 mt-1">{deleteModal.error}</p>
                    </div>
                  </div>
                  <button
                    type="button"
                    onClick={() => setDeleteModal(null)}
                    className="w-full py-2 rounded-lg text-sm font-medium bg-slate-800 text-slate-200 hover:bg-slate-700 transition-colors"
                  >
                    OK
                  </button>
                </>
              )}
            </div>
          </div>
        </div>
      )}

      {editingNode && <EditNodeModal node={editingNode} onClose={() => setEditingNode(null)} onSaved={load} />}

      {cacheModal && (
        <BackupCacheModal
          nodeId={cacheModal.nodeId}
          nodeName={cacheModal.nodeName}
          onClose={() => setCacheModal(null)}
        />
      )}

      {pruneModal && (
        <PruneModal
          nodeName={pruneModal.nodeName}
          danglingCount={pruneModal.danglingCount}
          danglingSize={pruneModal.danglingSize}
          state={pruneModal.state}
          reclaimed={pruneModal.reclaimed}
          error={pruneModal.error}
          onConfirm={handlePruneConfirm}
          onClose={() => setPruneModal(null)}
        />
      )}

      {agentUpdateModal && (
        <AgentUpdateModal
          nodeId={agentUpdateModal.nodeId}
          nodeName={agentUpdateModal.nodeName}
          fromVersion={agentUpdateModal.fromVersion}
          targetVersion={agentUpdateModal.targetVersion}
          initialRestartOnly={agentUpdateModal.initialRestartOnly}
          onStaged={() => void load(true)}
          onDone={() => void load(true)}
          onClose={() => {
            setAgentUpdateModal(null);
            void load(true);
          }}
        />
      )}
    </div>
  );
}
