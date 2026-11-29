import type { LucideIcon } from 'lucide-react';

export default function SettingsCard({
  icon: Icon,
  title,
  description,
  actions,
  children,
}: {
  icon?: LucideIcon;
  title: string;
  description?: string;
  actions?: React.ReactNode;
  children: React.ReactNode;
}) {
  return (
    <section className="rounded-lg border border-slate-700/50 bg-slate-900/50 overflow-hidden">
      <header className="px-4 py-3 border-b border-slate-700/40 flex items-center justify-between gap-3">
        <div className="flex items-start gap-2.5 min-w-0">
          {Icon && <Icon size={14} className="text-violet-400 mt-0.5 shrink-0" />}
          <div className="min-w-0">
            <h2 className="text-sm font-semibold text-slate-100">{title}</h2>
            {description && <p className="text-xs text-slate-500 mt-0.5">{description}</p>}
          </div>
        </div>
        {actions && <div className="flex items-center gap-2 shrink-0">{actions}</div>}
      </header>
      <div className="p-4">{children}</div>
    </section>
  );
}
