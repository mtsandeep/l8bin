import type { CompatibilityFinding } from '../api';

export function groupFindings(findings: CompatibilityFinding[]) {
  return {
    supported: findings.filter((f) => f.disposition === 'supported'),
    translated: findings.filter((f) => f.disposition === 'translated'),
    overridden: findings.filter((f) => f.disposition === 'overridden'),
    permissionRequired: findings.filter((f) => f.disposition === 'permission_required'),
    ignored: findings.filter((f) => f.disposition === 'ignored'),
    unsupported: findings.filter((f) => f.disposition === 'unsupported'),
  };
}

export type FindingSections = {
  unsupported: string[];
  supported: string[];
  translated: string[];
  overridden: string[];
  ignored: string[];
};

export type ServiceFindings = {
  service: string | null;
  sections: FindingSections;
};

function emptyFindingSections(): FindingSections {
  return { unsupported: [], supported: [], translated: [], overridden: [], ignored: [] };
}

/** Group disposition sections under project/service cards. */
export function findingsByService(findings: CompatibilityFinding[]): ServiceFindings[] {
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

const sectionStyles = {
  unsupported: { label: 'Unsupported', color: 'text-red-400', line: 'border-red-500/25 text-red-300/90' },
  supported: { label: 'Supported', color: 'text-emerald-400', line: 'border-emerald-500/25 text-emerald-300/80' },
  translated: { label: 'Adapted by LiteBin', color: 'text-sky-400', line: 'border-sky-500/25 text-sky-300/80' },
  ignored: {
    label: 'Ignored (deploys without it)',
    color: 'text-amber-400',
    line: 'border-amber-500/25 text-amber-300/80',
  },
  overridden: { label: 'Overridden by LiteBin', color: 'text-slate-400', line: 'border-slate-600/40 text-slate-400' },
} as const;

export function ServiceFindingCard({ card }: { card: ServiceFindings }) {
  return (
    <div className="space-y-2.5">
      {(Object.keys(sectionStyles) as Array<keyof FindingSections>).map((key) => {
        const lines = card.sections[key];
        if (lines.length === 0) return null;
        const style = sectionStyles[key];
        return (
          <div key={key}>
            <div className={`text-xs font-medium ${style.color}`}>
              {style.label}
              <span className="ml-1 opacity-60 font-normal">({lines.length})</span>
            </div>
            <ul className="mt-1 space-y-1">
              {lines.map((line, index) => (
                // biome-ignore lint/suspicious/noArrayIndexKey: static report lines, never reordered
                <li key={index} className={`text-xs leading-relaxed pl-2 border-l ${style.line}`}>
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

/** Compact stacked rendering of compatibility findings (per service + project). */
export default function CompatFindings({ findings }: { findings: CompatibilityFinding[] }) {
  const cards = findingsByService(findings);
  if (cards.length === 0) {
    return <p className="text-xs text-slate-500">No compatibility findings.</p>;
  }
  return (
    <div className="space-y-3">
      {cards.map((card) => (
        <div key={card.service ?? '__project'}>
          {card.service && <div className="text-xs font-mono text-slate-300 mb-1">{card.service}</div>}
          <ServiceFindingCard card={card} />
        </div>
      ))}
    </div>
  );
}
