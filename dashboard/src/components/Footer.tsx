import { ArrowUpCircle } from 'lucide-react';
import { useEffect, useState } from 'react';
import { Link } from 'react-router-dom';
import { checkUpdates } from '../api';

export default function Footer() {
  const [version, setVersion] = useState('');
  const [latest, setLatest] = useState<string | null>(null);

  useEffect(() => {
    (async () => {
      try {
        const res = await fetch('/status', { credentials: 'include' });
        if (res.ok) {
          const data = await res.json();
          if (data.version) setVersion(data.version);
        }
      } catch {}
    })();
    checkUpdates(false, false)
      .then((u) => {
        if (u.update_available && u.latest_version) setLatest(u.latest_version);
      })
      .catch(() => {});
  }, []);

  return (
    <footer className="text-center py-6 text-xs text-slate-600">
      Powered by{' '}
      <a
        href="https://l8bin.com"
        target="_blank"
        rel="noopener noreferrer"
        className="text-slate-500 hover:text-slate-300 transition-colors"
      >
        l8bin.com
      </a>
      {version && <span className="ml-1.5 text-slate-400 font-medium">v{version}</span>}
      {latest && (
        <Link
          to="/settings/about"
          className="ml-2 inline-flex items-center gap-1 align-middle px-2 py-0.5 rounded-full border border-amber-500/30 bg-amber-500/10 text-[10px] font-medium text-amber-300 hover:bg-amber-500/20 transition-colors"
        >
          <ArrowUpCircle size={10} />v{latest} available
        </Link>
      )}
    </footer>
  );
}
