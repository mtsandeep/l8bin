import { ChevronDown, ChevronRight, FileCode, Info, Layers, Terminal } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { DeployType, type Project, recreateProject, type ServiceInfo, updateProjectSettings } from '../../api';
import ResourceLimitInput from '../ResourceLimitInput';
import { useToast } from '../ToastContext';

interface AppSettingsPopoverProps {
  project: Project;
  service?: ServiceInfo | null;
  isStopping: boolean;
  onRefresh: () => void;
  onClose: () => void;
  onViewServices?: () => void;
  onViewCompose?: () => void;
}

export default function AppSettingsPopover({
  project,
  service,
  isStopping,
  onRefresh,
  onClose,
  onViewServices,
  onViewCompose,
}: AppSettingsPopoverProps) {
  const ps = service ?? project.public_stats;
  const isCompose = project.deploy_type === DeployType.Compose;
  const isMultiService = (project.service_count ?? 0) > 1;

  const initialMem = ps?.memory_limit_mb ?? 1024;
  const initialCpu = ps?.cpu_limit ?? 1;

  const [appImage, setAppImage] = useState(ps?.image ?? '');
  const [appPort, setAppPort] = useState(String(ps?.port ?? 3000));
  const [cmd, setCmd] = useState(ps?.cmd ?? '');
  const [memMb, setMemMb] = useState(initialMem);
  const [cpuLimit, setCpuLimit] = useState(initialCpu);
  const [settingsError, setSettingsError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);

  const ref = useRef<HTMLDivElement>(null);
  const { showToast } = useToast();

  // Sync from project prop (e.g. after refresh)
  useEffect(() => {
    setAppImage(ps?.image ?? '');
    setAppPort(String(ps?.port ?? 3000));
    setCmd(ps?.cmd ?? '');
    setMemMb(ps?.memory_limit_mb ?? 1024);
    setCpuLimit(ps?.cpu_limit ?? 1);
  }, [ps?.image, ps?.port, ps?.cmd, ps?.memory_limit_mb, ps?.cpu_limit]);

  // Close on outside click
  useEffect(() => {
    const handler = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) {
        onClose();
      }
    };
    document.addEventListener('mousedown', handler);
    return () => document.removeEventListener('mousedown', handler);
  }, [onClose]);

  // Compose ports come from compose.yaml; background projects have none.
  const canEditPort = !isCompose && !project.is_background;
  // Text input so clearing never snaps a 0 back in; validate at save time.
  const parsedPort = Number(appPort);
  const portValid = appPort.trim() !== '' && Number.isInteger(parsedPort) && parsedPort >= 1 && parsedPort <= 65535;

  const handleSave = async () => {
    const prev = { cmd, memMb, cpuLimit, appPort };
    setSettingsError(null);

    if (canEditPort && !portValid) {
      setSettingsError('App port must be a whole number between 1 and 65535');
      return;
    }

    const resourcePatch = {
      ...(memMb !== initialMem ? { memory_limit_mb: memMb } : {}),
      ...(cpuLimit !== initialCpu ? { cpu_limit: cpuLimit } : {}),
    };

    try {
      await updateProjectSettings(project.id, {
        cmd,
        ...resourcePatch,
        ...(canEditPort ? { port: parsedPort } : {}),
      });
      onClose();
      onRefresh();
    } catch (e) {
      setCmd(prev.cmd);
      setMemMb(prev.memMb);
      setCpuLimit(prev.cpuLimit);
      setAppPort(prev.appPort);
      setSettingsError(e instanceof Error ? e.message : 'Failed to update settings');
      showToast(e instanceof Error ? e.message : 'Failed to update settings');
    }
  };

  const handleSaveAndRecreate = async () => {
    setSettingsError(null);

    if (canEditPort && !portValid) {
      setSettingsError('App port must be a whole number between 1 and 65535');
      return;
    }

    const resourcePatch = {
      ...(memMb !== initialMem ? { memory_limit_mb: memMb } : {}),
      ...(cpuLimit !== initialCpu ? { cpu_limit: cpuLimit } : {}),
    };

    setLoading(true);
    try {
      await updateProjectSettings(project.id, {
        cmd,
        ...resourcePatch,
        ...(canEditPort ? { port: parsedPort } : {}),
      });
      const warnings = await recreateProject(project.id);
      for (const w of warnings) showToast(w, 'warning');
      onClose();
      onRefresh();
    } catch (e) {
      setSettingsError(e instanceof Error ? e.message : 'Failed to save and recreate');
      showToast(e instanceof Error ? e.message : 'Failed to save and recreate');
    } finally {
      setLoading(false);
    }
  };

  return (
    <div ref={ref}>
      <button
        type="button"
        onClick={(e) => e.stopPropagation()}
        className={`w-full flex items-center justify-between px-3 py-2 rounded-md border transition-colors cursor-pointer ${'bg-slate-900/80 border-violet-500/40 text-slate-300'}`}
      >
        <div className="flex items-center gap-1.5">
          <Terminal size={12} />
          <span className="text-[10px] uppercase tracking-wider">App</span>
        </div>
        {loading ? (
          <span className="text-[10px] text-violet-400 animate-pulse">recreating...</span>
        ) : (
          <ChevronDown size={12} className="text-slate-500" />
        )}
      </button>
      <div className="absolute left-0 right-0 top-full mt-1 z-20 bg-slate-800 border border-slate-700/70 rounded-md shadow-xl px-3 py-3 space-y-3">
        {settingsError && (
          <div className="text-xs text-red-400 bg-red-500/10 border border-red-500/20 rounded px-2 py-1.5">
            {settingsError}
          </div>
        )}
        {isCompose && (
          <div className="flex items-center justify-between gap-2">
            <span className="text-xs text-slate-400 flex items-center gap-1.5">
              <FileCode size={11} />
              Docker Compose
              {project.service_count != null && project.service_count > 0 && (
                <span className="text-slate-500">
                  ({project.service_count} service{project.service_count > 1 ? 's' : ''})
                </span>
              )}
            </span>
            {onViewCompose && (
              <button
                type="button"
                onClick={onViewCompose}
                className="text-[10px] text-violet-400 hover:text-violet-300 transition-colors cursor-pointer shrink-0"
              >
                View
              </button>
            )}
          </div>
        )}
        <div>
          <span className="text-xs text-slate-400 block mb-1.5">
            Docker image{' '}
            {(isMultiService || isCompose) && ps?.service_name && (
              <span className="text-slate-500">({ps.service_name})</span>
            )}
          </span>
          {isCompose ? (
            <input
              type="text"
              value={appImage}
              readOnly
              className="w-full bg-slate-800 border border-slate-700/50 rounded px-2 py-1.5 text-xs text-slate-500 font-mono cursor-default"
            />
          ) : (
            <input
              type="text"
              value={appImage}
              onChange={(e) => setAppImage(e.target.value)}
              placeholder="nginx:alpine"
              className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 font-mono placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
            />
          )}
        </div>
        {!project.is_background && (
          <div>
            <span className="text-xs text-slate-400 block mb-1.5">App port</span>
            {isCompose ? (
              <input
                type="number"
                value={appPort}
                readOnly
                className="w-full bg-slate-800 border border-slate-700/50 rounded px-2 py-1.5 text-xs text-slate-500 font-mono cursor-default"
              />
            ) : (
              <input
                type="text"
                inputMode="numeric"
                value={appPort}
                onChange={(e) => setAppPort(e.target.value)}
                placeholder="3000"
                className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 font-mono placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
              />
            )}
          </div>
        )}
        {!isCompose && (
          <div>
            <span className="text-xs text-slate-400 block mb-1.5">Command override</span>
            <input
              type="text"
              value={cmd}
              onChange={(e) => setCmd(e.target.value)}
              placeholder="default (image entrypoint)"
              className="w-full bg-slate-700 border border-slate-600 rounded px-2 py-1.5 text-xs text-slate-200 font-mono placeholder:text-slate-500 focus:outline-none focus:border-violet-500"
            />
          </div>
        )}
        <div className="grid grid-cols-2 gap-2.5">
          <ResourceLimitInput
            label="Memory"
            value={memMb}
            onChange={setMemMb}
            unit="MB"
            min={64}
            step={256}
            defaultValue={1024}
            inputClass="bg-slate-700"
          />
          <ResourceLimitInput
            label="CPU"
            value={cpuLimit}
            onChange={setCpuLimit}
            unit="vCPU"
            min={0.1}
            step={0.5}
            defaultValue={1}
            decimals={2}
            inputClass="bg-slate-700"
          />
        </div>
        <div className="flex gap-2">
          <button
            type="button"
            onClick={handleSave}
            disabled={loading}
            className="flex-1 py-1.5 rounded text-xs font-medium bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors disabled:opacity-50 cursor-pointer"
          >
            Save
          </button>
          <button
            type="button"
            onClick={handleSaveAndRecreate}
            disabled={loading || isStopping}
            className="flex-1 py-1.5 rounded text-xs font-medium bg-violet-600 text-white hover:bg-violet-500 transition-colors disabled:opacity-50 cursor-pointer"
          >
            Save & Recreate
          </button>
        </div>
        {isCompose && (
          <div className="flex items-start gap-1.5 text-[10px] text-slate-500">
            <Info size={10} className="mt-0.5 shrink-0" />
            <span>Image and port are managed via compose.yaml. Update it and use Redeploy to apply changes.</span>
          </div>
        )}
        {isMultiService && onViewServices && (
          <>
            <div className="border-t border-slate-700/50" />
            <button
              type="button"
              onClick={() => {
                onClose();
                onViewServices();
              }}
              className="w-full flex items-center justify-center gap-1.5 py-2 text-xs font-medium text-violet-300 hover:bg-violet-500/10 rounded transition-colors cursor-pointer"
            >
              <Layers size={12} />
              View all services
              <ChevronRight size={12} />
            </button>
          </>
        )}
      </div>
    </div>
  );
}
