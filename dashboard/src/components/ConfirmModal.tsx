import { AlertTriangle } from 'lucide-react';
import { MODAL_NARROW, MODAL_OVERLAY } from './modalStyles';

interface ConfirmModalProps {
  title: string;
  /** Body text; newlines render as line breaks. */
  body: string;
  confirmLabel?: string;
  busy?: boolean;
  /** Red confirm button + icon for destructive actions. */
  danger?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}

/** Styled confirm dialog — the replacement for native confirm(). Works
 * standalone and inside popovers (data-l8b-modal keeps the popover open). */
export default function ConfirmModal({
  title,
  body,
  confirmLabel = 'Confirm',
  busy = false,
  danger = false,
  onConfirm,
  onCancel,
}: ConfirmModalProps) {
  return (
    <div data-l8b-modal className={MODAL_OVERLAY}>
      <div className={`${MODAL_NARROW} bg-slate-800 border border-slate-700/50 rounded-lg shadow-2xl`}>
        <div className="flex items-center gap-2 px-5 py-4 border-b border-slate-700/50">
          <AlertTriangle size={16} className={`shrink-0 ${danger ? 'text-red-400' : 'text-amber-400'}`} />
          <h2 className="text-sm font-semibold text-slate-100">{title}</h2>
        </div>
        <div className="px-5 py-4">
          <p className="text-xs text-slate-400 whitespace-pre-line leading-relaxed">{body}</p>
        </div>
        <div className="flex gap-2 px-5 py-3 border-t border-slate-700/50">
          <button
            type="button"
            onClick={onCancel}
            disabled={busy}
            className="flex-1 py-2 rounded-md text-xs font-medium bg-slate-700 text-slate-300 hover:bg-slate-600 transition-colors disabled:opacity-50 cursor-pointer"
          >
            Cancel
          </button>
          <button
            type="button"
            onClick={onConfirm}
            disabled={busy}
            className={`flex-1 py-2 rounded-md text-xs font-medium text-white transition-colors disabled:opacity-50 cursor-pointer ${
              danger ? 'bg-red-600 hover:bg-red-500' : 'bg-violet-600 hover:bg-violet-500'
            }`}
          >
            {busy ? 'Working…' : confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
