import { CSSProperties, ReactNode, useEffect, useRef } from 'react';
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
 * Unified Apple/Linear Overlay primitive for EVERY modal & slide-over drawer in Equinox Studio:
 * - Enforces `role="dialog"` + `aria-modal="true"` + accessible label
 * - Stacked zero-steal focus trap (`useFocusTrap`) with Escape & Tab containment
 * - Clean backdrop click dismissal & scroll lock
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
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    return () => {
      document.body.style.overflow = prevOverflow;
    };
  }, [open]);

  if (!open) return null;

  const isDrawer = variant === 'drawer';
  const panelClass = isDrawer
    ? 'st-drawer'
    : variant === 'modal-wide'
      ? 'st-modal wide'
      : 'st-modal';

  return (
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
    </div>
  );
}
