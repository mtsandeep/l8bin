/**
 * Shared modal framing. Every modal uses one of the two widths; overlays are
 * either centered or pinned to the same top offset (`pt-8`).
 */
export const MODAL_OVERLAY = 'fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm p-4';
export const MODAL_OVERLAY_TOP =
  'fixed inset-0 z-50 flex items-start justify-center bg-black/60 backdrop-blur-sm p-4 pt-8';
/** Nested/secondary modal above another one. */
export const MODAL_OVERLAY_HIGH =
  'fixed inset-0 z-[60] flex items-center justify-center bg-black/70 backdrop-blur-sm p-4';

/** Confirmations and small forms. */
export const MODAL_NARROW = 'w-full max-w-lg';
/** Composer, logs, progress, and other content-heavy modals. */
export const MODAL_WIDE = 'w-full max-w-3xl';
