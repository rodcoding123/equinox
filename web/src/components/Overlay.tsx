import { CSSProperties, ReactNode, useEffect, useRef } from 'react';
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
 * Reference-counted scroll lock & background inert manager (safe under nested & out-of-order dismissal!).
 * Restores `document.body.style.overflow` and clears `#root` `inert`/`aria-hidden` ONLY when the final overlay closes.
 */
let activeOverlayLocks = 0;
let savedBodyOverflow = '';

function acquireOverlayLock() {
  if (activeOverlayLocks === 0) {
    savedBodyOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    const rootEl = document.getElementById('root') as (HTMLElement & { inert?: boolean }) | null;
    if (rootEl) {
      rootEl.inert = true;
      rootEl.setAttribute('aria-hidden', 'true');
    }
  }
  activeOverlayLocks += 1;
}

function releaseOverlayLock() {
  activeOverlayLocks = Math.max(0, activeOverlayLocks - 1);
  if (activeOverlayLocks === 0) {
    document.body.style.overflow = savedBodyOverflow;
    const rootEl = document.getElementById('root') as (HTMLElement & { inert?: boolean }) | null;
    if (rootEl) {
      rootEl.inert = false;
      rootEl.removeAttribute('aria-hidden');
    }
  }
}

/**
 * Unified Apple/Linear Overlay primitive for EVERY modal & slide-over drawer in Equinox Studio:
 * - Portals cleanly to `document.body` so `#root` becomes truly `inert` while any modal is open
 * - Enforces `role="dialog"` + `aria-modal="true"` + accessible label
 * - Stacked zero-steal focus trap (`useFocusTrap`) with Escape & Tab containment
 * - Reference-counted scroll lock immune to out-of-order nested overlay dismissal
 */
export function Overlay({
  open,
  onClose,
  ariaLabel,
  variant = 'modal',
  style,
  children,
}: OverlayProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  useFocusTrap(panelRef, open, onClose);

  useEffect(() => {
    if (!open) return;
    acquireOverlayLock();
    return () => {
      releaseOverlayLock();
    };
  }, [open]);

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
