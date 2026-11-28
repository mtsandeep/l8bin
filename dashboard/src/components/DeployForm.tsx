import {
  AlertTriangle,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  FileKey2,
  Loader2,
  Moon,
  Rocket,
  Server,
  Shield,
  X,
} from 'lucide-react';
import { useEffect, useMemo, useState } from 'react';
import {
  type CapabilityInfo,
  type CompatibilityFinding,
  DeployType,
  deployComposeProject,
  deployProject,
  fetchGlobalSettings,
  fetchNodes,
  type Node,
  NodeStatus,
  recreateProject,
  updateProjectEnv,
  type ValidateComposeResponse,
  validateCompose,
} from '../api';
import DeployProgressModal from './DeployProgressModal';
import GitHubRepoBrowser from './GitHubRepoBrowser';
import GithubMark from './GithubMark';
import ResourceLimitInput from './ResourceLimitInput';
import { useToast } from './ToastContext';

type DeployStep = 'details' | 'validate' | 'settings';
type CapabilityChoice = 'grant' | 'strip' | 'skip';

interface DeployFormProps {
  onDeploy: () => void;
  onClose: () => void;
  domain: string;
}

function catalogForId(catalog: CapabilityInfo[], id: string): CapabilityInfo | undefined {
  return catalog.find((c) => c.id === id);
}

function groupFindings(findings: CompatibilityFinding[]) {
  return {
    supported: findings.filter((f) => f.disposition === 'supported'),
    translated: findings.filter((f) => f.disposition === 'translated'),
    overridden: findings.filter((f) => f.disposition === 'overridden'),
    permissionRequired: findings.filter((f) => f.disposition === 'permission_required'),
    unsupported: findings.filter((f) => f.disposition === 'unsupported'),
  };
}

type FindingSections = {
  unsupported: string[];
  supported: string[];
  translated: string[];
  overridden: string[];
};

type ServiceFindings = {
  service: string | null;
  sections: FindingSections;
};

function emptyFindingSections(): FindingSections {
  return { unsupported: [], supported: [], translated: [], overridden: [] };
}

/** Group disposition sections under project/service cards. */
function findingsByService(findings: CompatibilityFinding[]): ServiceFindings[] {
  const project = emptyFindingSections();
  const services = new Map<string, FindingSections>();
  const supportedFields = new Map<string, string[]>();

  for (const finding of findings) {
    if (finding.disposition === 'permission_required') continue;

    const sections = finding.service ? (services.get(finding.service) ?? emptyFindingSections()) : project;
    if (finding.service) services.set(finding.service, sections);

    if (finding.disposition === 'supported') {
      const field = /^([\w.-]+) is supported$/.exec(finding.message)?.[1];
      if (field && finding.service) {
        const fields = supportedFields.get(finding.service) ?? [];
        fields.push(field);
        supportedFields.set(finding.service, fields);
        continue;
      }
      sections.supported.push(finding.message);
    } else if (finding.disposition === 'unsupported') {
      const servicePrefix = finding.service ? `services.${finding.service}.` : '';
      const path =
        servicePrefix && finding.path.startsWith(servicePrefix)
          ? finding.path.slice(servicePrefix.length)
          : finding.path;
      sections.unsupported.push(`${path} — ${finding.message}`);
    } else {
      sections[finding.disposition].push(finding.message);
    }
  }

  for (const [service, fields] of supportedFields) {
    services.get(service)?.supported.unshift(fields.join(', '));
  }

  const cards: ServiceFindings[] = [];
  if (Object.values(project).some((lines) => lines.length > 0)) {
    cards.push({ service: null, sections: project });
  }
  for (const service of [...services.keys()].sort()) {
    cards.push({ service, sections: services.get(service) ?? emptyFindingSections() });
  }
  return cards;
}

function messagesByService(findings: CompatibilityFinding[]) {
  const groups = new Map<string | null, string[]>();
  for (const finding of findings) {
    const lines = groups.get(finding.service) ?? [];
    lines.push(finding.message);
    groups.set(finding.service, lines);
  }
  return [...groups].map(([service, lines]) => ({ service, lines }));
}

function formatCapabilityReason(capabilityId: string, rawLines: string[]): string {
  if (capabilityId === 'raw-ports') {
    return rawLines.some((l) => l.includes('additional'))
      ? 'Publishes additional HOST:CONTAINER ports directly on the host.'
      : 'Publishes HOST:CONTAINER port directly on the host.';
  }
  if (capabilityId === 'docker-observe') {
    return "Mounts the Docker socket (routed via LiteBin's read-only proxy).";
  }
  if (capabilityId === 'host-network') {
    return 'Runs directly on the host network without isolation.';
  }
  return rawLines.map((l) => l.replace(/\s*—\s*requires the [\w-]+ capability\.?$/i, '')).join('; ');
}

const sectionStyles = {
  unsupported: { label: 'Unsupported', color: 'text-red-400', line: 'border-red-500/25 text-red-300/90' },
  supported: { label: 'Supported', color: 'text-emerald-400', line: 'border-emerald-500/25 text-emerald-300/80' },
  translated: { label: 'Adapted by LiteBin', color: 'text-sky-400', line: 'border-sky-500/25 text-sky-300/80' },
  overridden: { label: 'Overridden by LiteBin', color: 'text-slate-400', line: 'border-slate-600/40 text-slate-400' },
} as const;

function ServiceFindingCard({ card }: { card: ServiceFindings }) {
  return (
    <div className="space-y-2.5">
      {(Object.keys(sectionStyles) as Array<keyof FindingSections>).map((key) => {
        const lines = card.sections[key];
        if (lines.length === 0) return null;
        const style = sectionStyles[key];
        return (
          <div key={key}>
            <div className={`text-[11px] font-medium ${style.color}`}>
              {style.label}
              <span className="ml-1 opacity-60 font-normal">({lines.length})</span>
            </div>
            <ul className="mt-1 space-y-1">
              {lines.map((line, index) => (
                // biome-ignore lint/suspicious/noArrayIndexKey: static report lines, never reordered
                <li key={index} className={`text-[11px] leading-relaxed pl-2 border-l ${style.line}`}>
                  {line}
                </li>
              ))}
            </ul>
          </div>
        );
      })}
    </div>
  );
}

export default function DeployForm({ onDeploy, onClose, domain: domainProp }: DeployFormProps) {
  const { showToast } = useToast();
  const [showProgress, setShowProgress] = useState(false);
  const [deployProjectId, setDeployProjectId] = useState('');
  const [step, setStep] = useState<DeployStep>('details');

  // Details step fields
  const [deployMode, setDeployMode] = useState<DeployType>(DeployType.Image);
  const [projectId, setProjectId] = useState('');
  const [projectName, setProjectName] = useState('');
  const [projectDescription, setProjectDescription] = useState('');
  const [image, setImage] = useState('');
  const [port, setPort] = useState('80');
  const [composeYaml, setComposeYaml] = useState('');
  const [isBackground, setIsBackground] = useState(false);
  const [showGithubBrowser, setShowGithubBrowser] = useState(false);

  // Validate step state
  const [validateResult, setValidateResult] = useState<ValidateComposeResponse | null>(null);
  const [validating, setValidating] = useState(false);
  const [capabilityChoices, setCapabilityChoices] = useState<Record<string, CapabilityChoice>>({});
  const [activeFindingTab, setActiveFindingTab] = useState(0);

  // Settings step fields — pre-populated with defaults
  const [autoStop, setAutoStop] = useState(true);
  const [timeoutMins, setTimeoutMins] = useState(15);
  const [autoStart, setAutoStart] = useState(true);
  const [cmd, setCmd] = useState('');
  const [runtimeEnv, setRuntimeEnv] = useState('');
  const [memMb, setMemMb] = useState<number | null>(null); // null = use global default
  const [cpuLimit, setCpuLimit] = useState<number | null>(null);
  const [globalMemMb, setGlobalMemMb] = useState(1024);
  const [globalCpu, setGlobalCpu] = useState(1);
  const [selectedNode, setSelectedNode] = useState<string | null>(null);
  const [domain, setDomain] = useState(domainProp);
  const [nodes, setNodes] = useState<Node[]>([]);

  // Fetch nodes + global settings when entering settings step
  useEffect(() => {
    if (step === 'settings') {
      if (nodes.length === 0)
        fetchNodes()
          .then(setNodes)
          .catch(() => {});
      fetchGlobalSettings()
        .then((s) => {
          setGlobalMemMb(s.default_memory_limit_mb);
          setGlobalCpu(s.default_cpu_limit);
          setDomain(s.domain);
          if (memMb === null) setMemMb(s.default_memory_limit_mb);
          if (cpuLimit === null) setCpuLimit(s.default_cpu_limit);
        })
        .catch(() => {});
    }
  }, [step, nodes.length, memMb, cpuLimit]);

  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const steps: DeployStep[] =
    deployMode === DeployType.Compose ? ['details', 'validate', 'settings'] : ['details', 'settings'];

  const stepLabels: Record<DeployStep, string> = {
    details: 'App details',
    validate: 'Validate',
    settings: 'Settings',
  };

  const detailsValid =
    projectId.trim() !== '' && (deployMode === DeployType.Image ? image.trim() !== '' : composeYaml.trim() !== '');
  const timeoutValid = timeoutMins >= 1;

  const findingGroups = useMemo(
    () => (validateResult ? groupFindings(validateResult.report.findings) : null),
    [validateResult],
  );

  const missingCaps = validateResult?.missing_capabilities ?? [];
  const hasUnsupported = (findingGroups?.unsupported.length ?? 0) > 0;
  const approvedCapabilityIds = missingCaps.filter((id) => capabilityChoices[id] === 'grant');
  const stripHostPorts = capabilityChoices['raw-ports'] === 'strip';
  const deferredCapabilityIds = missingCaps.filter((id) => capabilityChoices[id] === 'skip');
  const allCapabilitiesDecided = missingCaps.every((id) => capabilityChoices[id] !== undefined);
  const canProceedFromValidate =
    !!validateResult && validateResult.report.ok && !hasUnsupported && allCapabilitiesDecided;
  const serviceCards = useMemo(
    () => (validateResult ? findingsByService(validateResult.report.findings) : []),
    [validateResult],
  );

  const runValidate = async () => {
    setError(null);
    setValidating(true);
    try {
      const result = await validateCompose(composeYaml.trim(), {
        project_id: projectId.trim() || undefined,
        is_background: isBackground,
      });
      setValidateResult(result);
      // Keep choices that are still missing; drop ones no longer required
      setCapabilityChoices((prev) => {
        const next: Record<string, CapabilityChoice> = {};
        for (const id of result.missing_capabilities) {
          if (prev[id]) next[id] = prev[id];
        }
        return next;
      });
      setActiveFindingTab(0);
      setStep('validate');
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Compose validation failed');
    } finally {
      setValidating(false);
    }
  };

  const handleDetailsSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!detailsValid) return;
    if (deployMode === DeployType.Image) {
      setStep('settings');
      return;
    }
    await runValidate();
  };

  const setCapabilityChoice = (id: string, choice: CapabilityChoice) => {
    setCapabilityChoices((prev) => ({ ...prev, [id]: choice }));
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!timeoutValid) return;
    setError(null);
    setLoading(true);

    try {
      if (deployMode === DeployType.Compose) {
        const warnings = await deployComposeProject({
          project_id: projectId.trim(),
          compose: composeYaml.trim(),
          is_background: isBackground,
          name: projectName.trim() || undefined,
          description: projectDescription.trim() || undefined,
          node_id: selectedNode ?? 'auto',
          auto_stop_enabled: isBackground ? false : autoStop,
          auto_stop_timeout_mins: timeoutMins,
          auto_start_enabled: isBackground ? false : autoStart,
          grant_capabilities: approvedCapabilityIds.length > 0 ? approvedCapabilityIds : undefined,
          defer_capabilities: deferredCapabilityIds.length > 0 ? deferredCapabilityIds : undefined,
          strip_host_ports: stripHostPorts || undefined,
          memory_limit_mb: memMb,
          cpu_limit: cpuLimit,
        });
        for (const w of warnings) showToast(w, 'warning');
      } else {
        await deployProject({
          project_id: projectId.trim(),
          image: image.trim(),
          port: isBackground ? undefined : parseInt(port, 10),
          is_background: isBackground,
          name: projectName.trim() || undefined,
          description: projectDescription.trim() || undefined,
          node_id: selectedNode ?? 'auto',
          auto_stop_enabled: isBackground ? false : autoStop,
          auto_stop_timeout_mins: timeoutMins,
          auto_start_enabled: isBackground ? false : autoStart,
          cmd: cmd.trim() || undefined,
          memory_limit_mb: memMb,
          cpu_limit: cpuLimit,
        });
      }
      // Optional runtime env from the deploy dialog: push and apply immediately.
      const envLines = runtimeEnv
        .split('\n')
        .map((l) => l.trim())
        .filter((l) => l && !l.startsWith('#'));
      if (envLines.length > 0) {
        const vars: Record<string, string> = {};
        for (const line of envLines) {
          const eq = line.indexOf('=');
          if (eq > 0)
            vars[line.slice(0, eq).trim()] = line
              .slice(eq + 1)
              .trim()
              .replace(/^["']|["']$/g, '');
        }
        await updateProjectEnv(projectId.trim(), { env: vars, mode: 'merge' });
        // A deferred deploy can't run yet; the stored env applies on first start.
        if (deferredCapabilityIds.length === 0) {
          await recreateProject(projectId.trim());
        } else {
          showToast('Runtime env stored — it applies when the project first starts', 'info');
        }
      }

      onDeploy();
      setDeployProjectId(projectId.trim());
      setShowProgress(true);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Deploy failed');
    } finally {
      setLoading(false);
    }
  };

  const stepIndex = steps.indexOf(step);

  const StepIndicator = ({ label }: { label: string }) => (
    <div className="flex items-center gap-1">
      {steps.map((s, i) => (
        <div key={s} className="flex items-center gap-1">
          <div
            className={`w-6 h-6 rounded-full flex items-center justify-center text-[10px] font-medium ${
              step === s
                ? 'bg-violet-600 text-white'
                : stepIndex > i
                  ? 'bg-violet-900/50 text-violet-400'
                  : 'bg-slate-800 text-slate-500'
            }`}
          >
            {i + 1}
          </div>
          {i < steps.length - 1 && <ChevronRight size={12} className="text-slate-700" />}
        </div>
      ))}
      <span className="ml-2 text-xs text-slate-500">{label}</span>
    </div>
  );

  // Deploy progress modal (shown after deploy API returns)
  if (showProgress) {
    return (
      <DeployProgressModal
        projectId={deployProjectId}
        domain={domain}
        isBackground={isBackground}
        deferredCapabilities={deferredCapabilityIds}
        onClose={() => {
          setShowProgress(false);
          onClose();
        }}
      />
    );
  }

  const modalWidth = step === 'validate' ? 'max-w-2xl' : 'max-w-md';

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm">
      <div
        className={`bg-slate-800 border border-slate-700/50 rounded-lg w-full ${modalWidth} mx-4 shadow-2xl max-h-[85vh] flex flex-col`}
      >
        {/* Header */}
        <div className="flex items-center justify-between px-5 py-4 border-b border-slate-700/50 shrink-0">
          <h2 className="text-sm font-semibold text-slate-100">Deploy New App</h2>
          <button
            type="button"
            onClick={onClose}
            className="p-1 rounded-md text-slate-400 hover:text-slate-200 hover:bg-slate-700/50 transition-colors cursor-pointer"
          >
            <X size={16} />
          </button>
        </div>

        {/* Details step */}
        {step === 'details' && (
          <form onSubmit={handleDetailsSubmit} className="p-5 space-y-4 overflow-y-auto">
            <StepIndicator label={stepLabels.details} />

            {/* Deploy mode toggle */}
            <div className="flex items-center gap-2">
              <span className="text-xs text-slate-400">Docker Image</span>
              <button
                type="button"
                role="switch"
                aria-checked={deployMode === DeployType.Compose}
                onClick={() => {
                  setDeployMode((v) => (v === DeployType.Image ? DeployType.Compose : DeployType.Image));
                  setValidateResult(null);
                  setCapabilityChoices({});
                  setError(null);
                }}
                className={`relative inline-flex h-4 w-7 items-center rounded-full transition-colors cursor-pointer ${
                  deployMode === DeployType.Compose ? 'bg-violet-500' : 'bg-slate-600'
                }`}
              >
                <span
                  className={`inline-block h-3 w-3 transform rounded-full bg-white transition-transform ${
                    deployMode === DeployType.Compose ? 'translate-x-3.5' : 'translate-x-0.5'
                  }`}
                />
              </button>
              <span className="text-xs text-slate-400">Compose</span>
              <span className="text-slate-600">·</span>
              <button
                type="button"
                onClick={() => setShowGithubBrowser(true)}
                className="text-xs text-violet-400 hover:text-violet-300 transition-colors cursor-pointer flex items-center gap-1"
              >
                <GithubMark size={12} />
                GitHub repo
              </button>
            </div>

            <div>
              <span className="block text-xs font-medium text-slate-400 mb-1.5">Project type</span>
              <div className="grid grid-cols-2 gap-2">
                {[
                  {
                    background: false,
                    title: 'Web app / HTTP API',
                    description: 'Expose a managed URL',
                  },
                  {
                    background: true,
                    title: 'Background project',
                    description: 'No managed URL; stays running',
                  },
                ].map((option) => (
                  <button
                    key={option.title}
                    type="button"
                    onClick={() => {
                      setIsBackground(option.background);
                      if (option.background) {
                        setAutoStop(false);
                        setAutoStart(false);
                      }
                    }}
                    className={`rounded-md border px-3 py-2 text-left transition-colors cursor-pointer ${
                      isBackground === option.background
                        ? 'border-violet-500/50 bg-violet-500/10'
                        : 'border-slate-700/50 bg-slate-900/50 hover:border-slate-600'
                    }`}
                  >
                    <span className="block text-xs font-medium text-slate-200">{option.title}</span>
                    <span className="block text-[10px] text-slate-500 mt-0.5">{option.description}</span>
                  </button>
                ))}
              </div>
            </div>

            <div>
              <label htmlFor="deploy-project-id" className="block text-xs font-medium text-slate-400 mb-1.5">
                Project ID
              </label>
              <input
                id="deploy-project-id"
                type="text"
                value={projectId}
                onChange={(e) =>
                  setProjectId(
                    e.target.value
                      .toLowerCase()
                      .replace(/[^a-z0-9-]/g, '')
                      .slice(0, 63),
                  )
                }
                placeholder="my-app"
                required
                className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
              />
              <p className="text-[11px] text-slate-500 mt-1">
                {isBackground ? 'Hostname reserved: ' : 'Used as subdomain: '}
                <span className="text-slate-400">
                  {projectId || 'my-app'}.{domain}
                </span>
              </p>
            </div>

            <div>
              <label htmlFor="deploy-display-name" className="block text-xs font-medium text-slate-400 mb-1.5">
                Display Name <span className="text-slate-600 font-normal">(optional)</span>
              </label>
              <input
                id="deploy-display-name"
                type="text"
                value={projectName}
                onChange={(e) => setProjectName(e.target.value)}
                placeholder="My App"
                className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
              />
            </div>

            <div>
              <label htmlFor="deploy-description" className="block text-xs font-medium text-slate-400 mb-1.5">
                Description <span className="text-slate-600 font-normal">(optional)</span>
              </label>
              <input
                id="deploy-description"
                type="text"
                value={projectDescription}
                onChange={(e) => setProjectDescription(e.target.value)}
                placeholder="What this app does"
                className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
              />
            </div>

            {deployMode === DeployType.Image && (
              <>
                <div>
                  <label htmlFor="deploy-docker-image" className="block text-xs font-medium text-slate-400 mb-1.5">
                    Docker Image
                  </label>
                  <input
                    id="deploy-docker-image"
                    type="text"
                    value={image}
                    onChange={(e) => setImage(e.target.value)}
                    placeholder="nginx:alpine"
                    required
                    className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
                  />
                </div>

                {!isBackground && (
                  <div>
                    <label htmlFor="deploy-app-port" className="block text-xs font-medium text-slate-400 mb-1.5">
                      App Port
                    </label>
                    <input
                      id="deploy-app-port"
                      type="number"
                      value={port}
                      onChange={(e) => setPort(e.target.value)}
                      placeholder="80"
                      required
                      min={1}
                      max={65535}
                      className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-sm text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
                    />
                    <p className="text-[11px] text-slate-500 mt-1">
                      Port your app listens on inside the container (e.g. 80 for nginx, 3000 for Node)
                    </p>
                  </div>
                )}
              </>
            )}

            {deployMode === DeployType.Compose && (
              <div>
                <label htmlFor="deploy-docker-compose" className="block text-xs font-medium text-slate-400 mb-1.5">
                  Docker Compose
                </label>
                <textarea
                  id="deploy-docker-compose"
                  value={composeYaml}
                  onChange={(e) => setComposeYaml(e.target.value)}
                  placeholder={`services:\n  app:\n    image: nginx:alpine\n    ports:\n      - "80:80"`}
                  required
                  rows={8}
                  className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-xs text-slate-200 font-mono placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors resize-none"
                />
                <p className="text-[11px] text-slate-500 mt-1">Paste your docker-compose YAML with prebuilt images</p>
              </div>
            )}

            {error && (
              <div className="px-3 py-2 rounded-md bg-red-500/10 border border-red-500/20 text-xs text-red-400">
                {error}
              </div>
            )}

            <button
              type="submit"
              disabled={!detailsValid || validating}
              className="w-full inline-flex items-center justify-center gap-2 px-4 py-2.5 rounded-md text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
            >
              {validating ? (
                <>
                  <Loader2 size={14} className="animate-spin" />
                  Validating...
                </>
              ) : deployMode === DeployType.Compose ? (
                <>
                  Parse and validate
                  <ChevronRight size={14} />
                </>
              ) : (
                <>
                  Next
                  <ChevronRight size={14} />
                </>
              )}
            </button>
          </form>
        )}

        {showGithubBrowser && (
          <GitHubRepoBrowser
            domain={domain}
            onClose={() => setShowGithubBrowser(false)}
            onLinked={() => {
              onDeploy();
              onClose();
            }}
          />
        )}

        {/* Validate step (compose only) */}
        {step === 'validate' && validateResult && findingGroups && (
          <div className="p-5 space-y-4 overflow-y-auto">
            <StepIndicator label={stepLabels.validate} />

            <div>
              <label htmlFor="validate-docker-compose" className="block text-xs font-medium text-slate-400 mb-1.5">
                Docker Compose
              </label>
              <textarea
                id="validate-docker-compose"
                value={composeYaml}
                onChange={(e) => setComposeYaml(e.target.value)}
                rows={6}
                className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-xs text-slate-200 font-mono placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors resize-none"
              />
            </div>

            {validateResult.report.ok && !hasUnsupported && missingCaps.length === 0 && (
              <div className="flex items-center gap-2 px-3 py-2 rounded-md bg-emerald-500/10 border border-emerald-500/20 text-emerald-400">
                <CheckCircle2 size={14} />
                <span className="text-xs font-medium">All good — no extra capabilities required</span>
              </div>
            )}

            <div className="space-y-3">
              {missingCaps.length > 0 && !hasUnsupported && (
                <div className="px-3 py-2.5 rounded-md bg-amber-500/10 border border-amber-500/20 space-y-2.5">
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-2 text-amber-400">
                      <Shield size={14} />
                      <span className="text-xs font-medium">Capabilities requested</span>
                    </div>
                    <span className="text-[11px] text-amber-300/70">Pick an action for each</span>
                  </div>
                  <div className="space-y-2">
                    {missingCaps.map((id) => {
                      const info = catalogForId(validateResult.catalog, id);
                      const choice = capabilityChoices[id];
                      const reasonBuckets = messagesByService(
                        findingGroups.permissionRequired.filter((f) => f.capability === id),
                      );
                      const options: Array<{ value: CapabilityChoice; label: string; title: string }> =
                        id === 'raw-ports'
                          ? [
                              { value: 'grant', label: 'Grant', title: 'Publish HOST:CONTAINER ports on host' },
                              {
                                value: 'strip',
                                label: 'Strip ports',
                                title: 'Remove host port; reach inside stack or via a route/alias',
                              },
                              { value: 'skip', label: 'Skip (stage)', title: 'Stage now, grant later in Settings' },
                            ]
                          : [
                              { value: 'grant', label: 'Grant', title: 'Grant capability on deploy' },
                              { value: 'skip', label: 'Skip (stage)', title: 'Stage now, grant later in Settings' },
                            ];
                      return (
                        <div
                          key={id}
                          className="rounded-md bg-slate-900/40 border border-amber-500/15 px-2.5 py-2 space-y-2"
                        >
                          <div className="flex items-start justify-between gap-3 flex-wrap">
                            <div className="min-w-0">
                              <div className="flex items-center gap-1.5">
                                <span className="text-xs text-slate-200 font-medium">{info?.label ?? id}</span>
                                {info?.risk && (
                                  <span
                                    title={info.risk}
                                    className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded bg-amber-500/15 text-[10px] text-amber-300"
                                  >
                                    <AlertTriangle size={9} />
                                    {info.risk.split('—')[0].trim()}
                                  </span>
                                )}
                              </div>
                              {reasonBuckets.length > 0 && (
                                <div className="mt-1 space-y-1">
                                  {reasonBuckets.map((bucket) => (
                                    <div key={bucket.service ?? 'project'} className="space-y-0.5">
                                      {bucket.service && (
                                        <div className="text-[11px] text-amber-200/90">
                                          Service:{' '}
                                          <span className="font-mono font-medium text-amber-100">{bucket.service}</span>
                                        </div>
                                      )}
                                      <div className="text-[11px] text-slate-400">
                                        {formatCapabilityReason(id, bucket.lines)}
                                      </div>
                                    </div>
                                  ))}
                                </div>
                              )}
                            </div>
                            <fieldset
                              aria-label={info?.label ?? id}
                              className="inline-flex rounded-md bg-slate-800/80 border border-slate-700/60 p-0.5 shrink-0"
                            >
                              {options.map((opt) => {
                                const active = choice === opt.value;
                                return (
                                  <label
                                    key={opt.value}
                                    title={opt.title}
                                    className={`px-2 py-1 rounded text-[11px] font-medium transition-colors cursor-pointer ${
                                      active
                                        ? opt.value === 'skip'
                                          ? 'bg-amber-500/25 text-amber-200'
                                          : 'bg-violet-600 text-white'
                                        : 'text-slate-400 hover:text-slate-200'
                                    }`}
                                  >
                                    <input
                                      type="radio"
                                      name={`cap-${id}`}
                                      value={opt.value}
                                      checked={active}
                                      onChange={() => setCapabilityChoice(id, opt.value)}
                                      className="sr-only"
                                    />
                                    {opt.label}
                                  </label>
                                );
                              })}
                            </fieldset>
                          </div>
                          {choice === 'skip' && (
                            <p className="text-[10px] text-amber-300/80">
                              Stages without starting — grant in Settings → Capabilities to start.
                            </p>
                          )}
                          {choice === 'strip' && (
                            <p className="text-[10px] text-slate-400">
                              Host port will be removed — only reachable inside the stack unless you add a route/alias.
                            </p>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </div>
              )}

              {serviceCards.length > 0 && (
                <div className="rounded-md border border-slate-700/50 bg-slate-900/40 overflow-hidden">
                  <div
                    role="tablist"
                    className="flex items-center flex-wrap gap-1 bg-slate-900/70 border-b border-slate-700/50 px-2 pt-1.5"
                  >
                    {serviceCards.map((card, idx) => {
                      const active = (serviceCards[activeFindingTab] ? activeFindingTab : 0) === idx;
                      const isProjectWide = card.service === null;
                      const hasCardUnsupported = card.sections.unsupported.length > 0;
                      return (
                        <button
                          key={card.service ?? 'project'}
                          type="button"
                          role="tab"
                          aria-selected={active}
                          onClick={() => setActiveFindingTab(idx)}
                          className={`inline-flex items-center gap-1.5 px-3 py-1.5 text-[11px] font-medium whitespace-nowrap rounded-t-md border transition-colors cursor-pointer -mb-px ${
                            active
                              ? isProjectWide
                                ? 'bg-slate-800/90 text-violet-300 border-slate-700/60 border-b-slate-800/90'
                                : 'bg-slate-800/90 text-slate-100 border-slate-700/60 border-b-slate-800/90'
                              : isProjectWide
                                ? 'text-violet-400/80 hover:text-violet-300 border-transparent'
                                : 'text-slate-400 hover:text-slate-200 border-transparent'
                          }`}
                        >
                          {isProjectWide && <Server size={11} className="opacity-80" />}
                          <span>{card.service ?? 'Project-wide'}</span>
                          {hasCardUnsupported && <span className="w-1.5 h-1.5 rounded-full bg-red-400" />}
                        </button>
                      );
                    })}
                  </div>
                  <div role="tabpanel" className="p-3 bg-slate-800/40">
                    <ServiceFindingCard card={serviceCards[activeFindingTab] ?? serviceCards[0]} />
                  </div>
                </div>
              )}
            </div>

            {error && (
              <div className="px-3 py-2 rounded-md bg-red-500/10 border border-red-500/20 text-xs text-red-400">
                {error}
              </div>
            )}

            <div className="flex gap-2">
              <button
                type="button"
                onClick={() => {
                  setError(null);
                  setStep('details');
                }}
                className="inline-flex items-center justify-center gap-1.5 px-4 py-2.5 rounded-md text-sm font-medium bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors cursor-pointer"
              >
                <ChevronLeft size={14} />
                Back
              </button>
              {hasUnsupported ? (
                <button
                  type="button"
                  onClick={runValidate}
                  disabled={validating || !composeYaml.trim()}
                  className="flex-1 inline-flex items-center justify-center gap-2 px-4 py-2.5 rounded-md text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                >
                  {validating ? <Loader2 size={14} className="animate-spin" /> : null}
                  {validating ? 'Validating...' : 'Re-validate'}
                </button>
              ) : (
                <>
                  <button
                    type="button"
                    onClick={runValidate}
                    disabled={validating || !composeYaml.trim()}
                    className="inline-flex items-center justify-center gap-1.5 px-3 py-2.5 rounded-md text-sm font-medium bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                  >
                    {validating ? <Loader2 size={14} className="animate-spin" /> : null}
                    Re-validate
                  </button>
                  <button
                    type="button"
                    onClick={() => setStep('settings')}
                    disabled={!canProceedFromValidate}
                    className="flex-1 inline-flex items-center justify-center gap-2 px-4 py-2.5 rounded-md text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                  >
                    Next
                    <ChevronRight size={14} />
                  </button>
                </>
              )}
            </div>
          </div>
        )}

        {/* Settings step */}
        {step === 'settings' && (
          <form onSubmit={handleSubmit} className="p-5 space-y-4 overflow-y-auto">
            <StepIndicator label={stepLabels.settings} />

            {/* Runtime env (optional) */}
            <div>
              <label
                htmlFor="deploy-runtime-env"
                className="flex items-center gap-1.5 text-xs font-medium text-slate-400 mb-1.5"
              >
                <FileKey2 size={12} />
                Runtime environment (optional)
              </label>
              <textarea
                id="deploy-runtime-env"
                value={runtimeEnv}
                onChange={(e) => setRuntimeEnv(e.target.value)}
                placeholder={'DATABASE_URL=postgres://...\nSESSION_SECRET=...'}
                rows={3}
                spellCheck={false}
                className="w-full px-3 py-2 rounded-lg bg-slate-800/50 border border-slate-700/50 text-xs text-slate-200 placeholder-slate-600 font-mono focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/20 transition-colors"
              />
              <p className="text-[10px] text-slate-500 mt-1">
                One KEY=VALUE per line. Applied when the container first starts; values are write-only.
              </p>
            </div>

            {isBackground ? (
              <div className="rounded-md border border-slate-700/50 bg-slate-900/40 px-3 py-3">
                <div className="text-xs font-medium text-slate-300">Background project</div>
                <p className="text-[11px] leading-relaxed text-slate-500 mt-1">
                  Background projects stay running because there is no web request to wake them. Auto-stop and
                  request-driven auto-start are off.
                </p>
              </div>
            ) : (
              <>
                <div className="flex items-center gap-1.5 text-slate-400 mb-1">
                  <Moon size={13} />
                  <span className="text-xs font-medium">Sleep Settings</span>
                </div>

                <label className="flex items-center justify-between gap-2 cursor-pointer">
                  <span className="text-xs text-slate-300">Auto-stop when idle</span>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={autoStop}
                    aria-describedby="deploy-auto-stop-warning"
                    onClick={() => setAutoStop((v) => !v)}
                    className={`relative inline-flex h-4 w-7 items-center rounded-full transition-colors cursor-pointer ${
                      autoStop ? 'bg-violet-500' : 'bg-slate-600'
                    }`}
                  >
                    <span
                      className={`inline-block h-3 w-3 transform rounded-full bg-white transition-transform ${
                        autoStop ? 'translate-x-3.5' : 'translate-x-0.5'
                      }`}
                    />
                  </button>
                </label>
                <p id="deploy-auto-stop-warning" className="text-[11px] leading-relaxed text-slate-500">
                  Auto-stop stops every service in this project. Disable it for scheduled jobs, queue workers, or other
                  tasks that must remain running.
                </p>

                {autoStop && (
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-xs text-slate-300">Idle timeout (mins)</span>
                    <input
                      type="number"
                      min={1}
                      value={timeoutMins}
                      onChange={(e) => setTimeoutMins(Number(e.target.value))}
                      className="w-16 bg-slate-900/50 border border-slate-700/50 rounded px-2 py-1 text-xs text-slate-200 text-right focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
                    />
                  </div>
                )}

                <label className="flex items-center justify-between gap-2 cursor-pointer">
                  <span className="text-xs text-slate-300">Auto-start on visit</span>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={autoStart}
                    onClick={() => setAutoStart((v) => !v)}
                    className={`relative inline-flex h-4 w-7 items-center rounded-full transition-colors cursor-pointer ${
                      autoStart ? 'bg-violet-500' : 'bg-slate-600'
                    }`}
                  >
                    <span
                      className={`inline-block h-3 w-3 transform rounded-full bg-white transition-transform ${
                        autoStart ? 'translate-x-3.5' : 'translate-x-0.5'
                      }`}
                    />
                  </button>
                </label>
              </>
            )}

            {/* Command override — only for single image mode */}
            {deployMode === DeployType.Image && (
              <div className="pt-1 border-t border-slate-700/50">
                <label htmlFor="deploy-cmd-override" className="block text-xs font-medium text-slate-400 mb-1.5">
                  Command override <span className="text-slate-600 font-normal">(optional)</span>
                </label>
                <input
                  id="deploy-cmd-override"
                  type="text"
                  value={cmd}
                  onChange={(e) => setCmd(e.target.value)}
                  placeholder="e.g. prefect server start --host 0.0.0.0"
                  className="w-full px-3 py-2 bg-slate-900/50 border border-slate-700/50 rounded-md text-xs text-slate-200 font-mono placeholder:text-slate-600 focus:outline-none focus:border-violet-500/50 focus:ring-1 focus:ring-violet-500/25 transition-colors"
                />
              </div>
            )}

            {/* Resource limits */}
            <div className="pt-1 border-t border-slate-700/50 grid grid-cols-2 gap-3">
              <ResourceLimitInput
                label="Memory limit"
                value={memMb ?? globalMemMb}
                onChange={setMemMb}
                unit="MB"
                min={64}
                step={256}
                defaultValue={globalMemMb || 1024}
              />
              <ResourceLimitInput
                label="CPU limit"
                value={cpuLimit ?? globalCpu}
                onChange={setCpuLimit}
                unit="vCPU"
                min={0.1}
                step={0.5}
                defaultValue={globalCpu || 1}
                decimals={2}
              />
            </div>

            {/* Node picker */}
            <div className="pt-1">
              <div className="flex items-center gap-1.5 text-slate-400 mb-2">
                <Server size={13} />
                <span className="text-xs font-medium">Agent Server</span>
              </div>
              <div className="space-y-1">
                <button
                  type="button"
                  onClick={() => setSelectedNode(null)}
                  className={`w-full flex items-center justify-between px-3 py-2 rounded-md border text-xs transition-colors cursor-pointer ${
                    selectedNode === null
                      ? 'border-violet-500/50 bg-violet-500/10 text-violet-300'
                      : 'border-slate-700/50 bg-slate-900/50 text-slate-400 hover:border-slate-600'
                  }`}
                >
                  <span>Automatic</span>
                  {selectedNode === null && <span className="text-[10px] text-violet-400">selected</span>}
                </button>
                {nodes
                  .filter((n) => n.status === NodeStatus.Online)
                  .map((node) => (
                    <button
                      key={node.id}
                      type="button"
                      onClick={() => setSelectedNode(node.id)}
                      className={`w-full flex items-center justify-between px-3 py-2 rounded-md border text-xs transition-colors cursor-pointer ${
                        selectedNode === node.id
                          ? 'border-violet-500/50 bg-violet-500/10 text-violet-300'
                          : 'border-slate-700/50 bg-slate-900/50 text-slate-400 hover:border-slate-600'
                      }`}
                    >
                      <span className="font-mono">
                        {node.name} <span className="text-slate-600">({node.id})</span>
                      </span>
                      {selectedNode === node.id && <span className="text-[10px] text-violet-400">selected</span>}
                    </button>
                  ))}
              </div>
            </div>

            {/* Validation message */}
            {autoStop && !timeoutValid && (
              <div className="px-3 py-2 rounded-md bg-amber-500/10 border border-amber-500/20 text-xs text-amber-400">
                Idle timeout must be at least 1 minute.
              </div>
            )}

            {error && (
              <div className="px-3 py-2 rounded-md bg-red-500/10 border border-red-500/20 text-xs text-red-400">
                {error}
              </div>
            )}

            <div className="flex gap-2">
              <button
                type="button"
                onClick={() => setStep(deployMode === DeployType.Compose ? 'validate' : 'details')}
                className="inline-flex items-center justify-center gap-1.5 px-4 py-2.5 rounded-md text-sm font-medium bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors cursor-pointer"
              >
                <ChevronLeft size={14} />
                Back
              </button>
              <button
                type="submit"
                disabled={loading || (autoStop && !timeoutValid)}
                className="flex-1 inline-flex items-center justify-center gap-2 px-4 py-2.5 rounded-md text-sm font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
              >
                {loading ? <Loader2 size={14} className="animate-spin" /> : <Rocket size={14} />}
                {loading
                  ? deferredCapabilityIds.length > 0
                    ? 'Staging...'
                    : 'Deploying...'
                  : deferredCapabilityIds.length > 0
                    ? 'Stage'
                    : 'Deploy'}
              </button>
            </div>
          </form>
        )}
      </div>
    </div>
  );
}
