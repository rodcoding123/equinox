import { CSSProperties, ReactNode, useLayoutEffect, useRef } from 'react';
import { createPortal } from 'react-dom';
import { useFocusTrap } from '../hooks/useFocusTrap';

export interface OverlayProps {
  open: boolean;
  onClose: () => void;
  ariaLabel: string;
  variant?: 'modal' | 'modal-wide' | 'drawer';
  style?: CSSProperties;
  children: ReactNode;
}

/**
 * INVARIANT (Cycle 12): ALL modal content, sheets, drawers, settings, and command palettes
 * MUST render through `<Overlay>` so they portal to `document.body` outside `#root.inert`.
 *
 * Reference-counted scroll lock & background inert manager stored on `window` (HMR-safe)
 * and executed in `useLayoutEffect` BEFORE `useFocusTrap` so `#root.inert` is cleared
 * synchronously BEFORE opener focus is restored on close (Codex L10-01 / M11-04).
 */
interface OverlayWindowState {
  locks: number;
  savedOverflow: string;
}

function getLockState(): OverlayWindowState {
  const w = window as unknown as { __eqxOverlayState?: OverlayWindowState };
  if (!w.__eqxOverlayState) {
    w.__eqxOverlayState = { locks: 0, savedOverflow: '' };
  }
  return w.__eqxOverlayState;
}

function acquireOverlayLock() {
  const st = getLockState();
  if (st.locks === 0) {
    st.savedOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    const rootEl = document.getElementById('root') as (HTMLElement & { inert?: boolean }) | null;
    if (rootEl) {
      rootEl.inert = true;
      rootEl.setAttribute('aria-hidden', 'true');
    }
  }
  st.locks += 1;
}

function releaseOverlayLock() {
  const st = getLockState();
  st.locks = Math.max(0, st.locks - 1);
  if (st.locks === 0) {
    document.body.style.overflow = st.savedOverflow;
    const rootEl = document.getElementById('root') as (HTMLElement & { inert?: boolean }) | null;
    if (rootEl) {
      rootEl.inert = false;
      rootEl.removeAttribute('aria-hidden');
    }
  }
}

export function Overlay({
  open,
  onClose,
  ariaLabel,
  variant = 'modal',
  style,
  children,
}: OverlayProps) {
  const panelRef = useRef<HTMLDivElement>(null);

  // Registered FIRST in useLayoutEffect so cleanup releases `#root.inert` BEFORE
  // `useFocusTrap`'s layout cleanup restores focus to the triggering element!
  useLayoutEffect(() => {
    if (!open) return;
    acquireOverlayLock();
    return () => {
      releaseOverlayLock();
    };
  }, [open]);

  useFocusTrap(panelRef, open, onClose);

  if (!open) return null;

  const isDrawer = variant === 'drawer';
  const panelClass = isDrawer
    ? 'st-drawer'
    : variant === 'modal-wide'
      ? 'st-modal wide'
      : 'st-modal';

  return createPortal(
    <div
      className={isDrawer ? 'st-backdrop' : 'st-backdrop center'}
      onClick={onClose}
    >
      <div
        ref={panelRef}
        className={panelClass}
        role="dialog"
        aria-modal="true"
        aria-label={ariaLabel}
        style={style}
        onClick={(e) => e.stopPropagation()}
      >
        {children}
      </div>
    </div>,
    document.body
  );
}
