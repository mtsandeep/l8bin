import { AlertTriangle, HardDrive } from 'lucide-react';
import { useState } from 'react';
import type { Project, ServiceVolumeInfo } from '../../api';
import { MODAL_NARROW, MODAL_OVERLAY } from '../modalStyles';

interface DeleteConfirmModalProps {
  project: Project;
  isDeleting: boolean;
  /** When true, the project's node is offline — deletion only removes the DB record. */
  nodeOffline?: boolean;
  /** Volumes the user chose to remove; undefined = keep the API default (scoped only). */
  onConfirm: (volumes: string[] | undefined) => void;
  onCancel: () => void;
}

export default function DeleteConfirmModal({
  project,
  isDeleting,
  nodeOffline,
  onConfirm,
  onCancel,
}: DeleteConfirmModalProps) {
  const [confirmed, setConfirmed] = useState(false);

  const volumes: ServiceVolumeInfo[] = project.public_stats?.volumes ?? [];

  // The predicates narrow `volume_name` to string — the checkbox rows read it
  // directly.
  const withName = (prefix: string) =>
    volumes.filter((v): v is ServiceVolumeInfo & { volume_name: string } => v.volume_name?.startsWith(prefix) ?? false);
  const namedVolumes = withName('litebin_');
  const relativeBinds = withName('projects/');
  const absoluteBinds = volumes.filter((v) => {
    const path = v.volume_name || v.container_path || '';
    if (path.includes('/docker.sock')) return false;
    return v.volume_name?.startsWith('/') || !v.volume_name;
  });
  // Adopted at import — original names, kept unless explicitly selected.
  const adoptedVolumes = volumes.filter(
    (v): v is ServiceVolumeInfo & { volume_name: string } =>
      !!v.volume_name &&
      !v.volume_name.startsWith('litebin_') &&
      !v.volume_name.startsWith('projects/') &&
      !v.volume_name.startsWith('/'),
  );
  // Anonymous volumes get a 64-hex docker-generated name.
  const isAnonymous = (name: string) => /^[0-9a-f]{64}$/.test(name);

  const hasAnyVolumes =
    namedVolumes.length > 0 || relativeBinds.length > 0 || absoluteBinds.length > 0 || adoptedVolumes.length > 0;

  // Volume selection: LiteBin-managed volumes checked, adopted (imported)
  // volumes unchecked — they predate LiteBin and outlive the project by default.
  const [selected, setSelected] = useState<Set<string>>(() => {
    const initial = new Set<string>();
    for (const v of namedVolumes) initial.add(v.volume_name);
    return initial;
  });
  const toggleVolume = (name: string) =>
    setSelected((s) => {
      const next = new Set(s);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  const selectedList = Array.from(selected);

  // Spec form the user wrote (`dockhand_data:/app/data`) — the scoped real
  // name is the prefix + original, so stripping it recovers the label.
  // Spec form the user wrote (`dockhand_data:/app/data`, `./site:/…`): the
  // stored names are the prefix + original, so stripping recovers the label.
  const specLabel = (v: ServiceVolumeInfo & { volume_name: string }) => {
    const scopedPrefix = `litebin_${project.id}_`;
    const relativePrefix = `projects/${project.id}/`;
    const source = v.volume_name.startsWith(scopedPrefix)
      ? v.volume_name.slice(scopedPrefix.length)
      : v.volume_name.startsWith(relativePrefix)
        ? `./${v.volume_name.slice(relativePrefix.length)}`
        : v.volume_name;
    return `${source}:${v.container_path}`;
  };

  const VolumeRow = ({
    label,
    sub,
    checked,
    onToggle,
  }: {
    label: string;
    sub: React.ReactNode;
    checked?: boolean;
    onToggle?: () => void;
  }) => (
    <div className="flex items-start gap-2 bg-slate-900/60 border border-slate-700/40 rounded-md px-3 py-2">
      {onToggle && (
        <input
          type="checkbox"
          checked={checked}
          onChange={onToggle}
          disabled={isDeleting}
          className="mt-0.5 rounded border-slate-600 bg-slate-900 text-red-500 focus:ring-red-500/25 focus:ring-offset-0 cursor-pointer"
        />
      )}
      <HardDrive size={12} className={`${checked === false ? 'text-emerald-400' : 'text-red-400'} mt-0.5 shrink-0`} />
      <div className="min-w-0">
        <p className="text-[11px] text-slate-300 font-mono truncate" title={label}>
          {label}
        </p>
        <p className="text-[10px] text-slate-500 mt-0.5 truncate" title={typeof sub === 'string' ? sub : undefined}>
          {sub}
        </p>
      </div>
    </div>
  );

  return (
    <div className={MODAL_OVERLAY}>
      <div className={`${MODAL_NARROW} bg-slate-800 border border-slate-700/50 rounded-lg shadow-2xl`}>
        {/* Header */}
        <div className="flex items-center gap-2 px-5 py-4 border-b border-slate-700/50">
          <AlertTriangle size={16} className="text-red-400 shrink-0" />
          <h2 className="text-sm font-semibold text-slate-100">Delete {project.name || project.id}?</h2>
        </div>

        {/* Body */}
        <div className="px-5 py-4 space-y-3">
          {nodeOffline ? (
            <p className="text-xs text-slate-400">
              This project's node is <span className="text-amber-400 font-medium">offline</span>. Deleting removes the
              database record only — no remote containers or volumes can be cleaned up since the agent is unreachable.
              This action is <span className="text-red-400 font-medium">permanent and irreversible</span>.
            </p>
          ) : (
            <p className="text-xs text-slate-400">
              This action is <span className="text-red-400 font-medium">permanent and irreversible</span>.
            </p>
          )}

          {!nodeOffline && hasAnyVolumes && (
            <div className="space-y-2">
              <p className="text-xs font-medium text-slate-300">Volume cleanup</p>

              {namedVolumes.map((v) => (
                <VolumeRow
                  key={v.volume_name}
                  label={specLabel(v)}
                  sub={`named volume: ${v.volume_name}`}
                  checked={selected.has(v.volume_name)}
                  onToggle={() => toggleVolume(v.volume_name)}
                />
              ))}

              {relativeBinds.map((v) => (
                <VolumeRow key={v.volume_name} label={specLabel(v)} sub={`bind mount (relative): ${v.volume_name}`} />
              ))}

              {adoptedVolumes.map((v) => (
                <VolumeRow
                  key={v.volume_name}
                  label={specLabel(v)}
                  sub={isAnonymous(v.volume_name) ? 'anonymous volume (imported)' : 'named volume (imported)'}
                  checked={selected.has(v.volume_name)}
                  onToggle={() => toggleVolume(v.volume_name)}
                />
              ))}

              {absoluteBinds.map((v) => (
                <VolumeRow
                  key={v.volume_name || v.container_path}
                  label={v.volume_name ? `${v.volume_name}:${v.container_path}` : v.container_path}
                  sub={v.volume_name ? `bind mount (absolute): ${v.volume_name}` : 'bind mount (absolute)'}
                />
              ))}
            </div>
          )}

          <label className="flex items-center gap-2 cursor-pointer">
            <input
              type="checkbox"
              checked={confirmed}
              onChange={(e) => setConfirmed(e.target.checked)}
              className="rounded border-slate-600 bg-slate-900 text-red-500 focus:ring-red-500/25 focus:ring-offset-0"
            />
            <span className="text-xs text-slate-400">I understand this cannot be undone</span>
          </label>
        </div>

        {/* Footer */}
        <div className="flex gap-2 px-5 py-3 border-t border-slate-700/50">
          <button
            type="button"
            onClick={onCancel}
            className="flex-1 py-2 rounded-md text-xs font-medium bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors cursor-pointer"
          >
            Cancel
          </button>
          <button
            type="button"
            // No volume info loaded → undefined keeps the server default.
            onClick={() => onConfirm(volumes.length > 0 ? selectedList : undefined)}
            disabled={!confirmed || isDeleting}
            className="flex-1 py-2 rounded-md text-xs font-medium bg-red-600 text-white hover:bg-red-500 transition-colors disabled:opacity-50 cursor-pointer"
          >
            {isDeleting ? 'Deleting...' : 'Delete'}
          </button>
        </div>
      </div>
    </div>
  );
}
