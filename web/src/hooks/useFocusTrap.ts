import { RefObject, useLayoutEffect, useRef } from 'react';

const FOCUSABLE_SELECTOR = [
  'a[href]',
  'button:not([disabled])',
  'input:not([disabled])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[tabindex]:not([tabindex="-1"])',
].join(',');

const trapStack: symbol[] = [];
const nonModalOverlays = new Set<symbol>();

/**
 * Returns true while any modal, drawer, command palette, or open popover menu holds focus,
 * allowing global single-key shortcuts (`1`/`2`/`3`/`?`) to suspend automatically.
 */
export function hasActiveFocusTrap(): boolean {
  return trapStack.length > 0 || nonModalOverlays.size > 0;
}

/**
 * Registers a non-modal popover (like the topbar `[⋯]` menu) so single-key shortcuts pause
 * without locking `#root` inert or trapping Tab.
 */
export function registerNonModalOverlay(): () => void {
  const id = Symbol('non-modal');
  nonModalOverlays.add(id);
  return () => {
    nonModalOverlays.delete(id);
  };
}

/**
 * WCAG 2.4.3 / 2.1.2 zero-dependency focus trap for modals & slide-over drawers:
 * - Saves trigger focus synchronously (`useLayoutEffect`) before paint and restores it cleanly on close
 * - Focuses the first `[data-autofocus]` or focusable descendant (or container) when opened
 * - Traps Tab / Shift+Tab inside the dialog container so focus never escapes behind the backdrop
 * - Supports nested LIFO stacks so only the topmost overlay handles Escape / Tab
 */
export function useFocusTrap(
  containerRef: RefObject<HTMLElement | null>,
  active: boolean,
  onEscape?: () => void
): void {
  const onEscapeRef = useRef(onEscape);
  onEscapeRef.current = onEscape;

  useLayoutEffect(() => {
    if (!active) return;
    const container = containerRef.current;
    if (!container) return;

    const rawActive = document.activeElement as HTMLElement | null;
    const prevFocused = rawActive && !container.contains(rawActive) ? rawActive : null;

    const getFocusable = (): HTMLElement[] =>
      Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
        (el) => el.offsetParent !== null || el === document.activeElement
      );

    if (!container.contains(document.activeElement)) {
      const preferred = container.querySelector<HTMLElement>('[data-autofocus]:not([disabled])');
      const items = getFocusable();
      if (preferred && preferred.offsetParent !== null) {
        preferred.focus({ preventScroll: true });
      } else if (items.length > 0) {
        items[0].focus({ preventScroll: true });
      } else {
        if (!container.hasAttribute('tabindex')) {
          container.setAttribute('tabindex', '-1');
        }
        container.focus({ preventScroll: true });
      }
    }

    const trapId = Symbol('focus-trap');
    trapStack.push(trapId);

    const onKeyDown = (e: KeyboardEvent) => {
      if (trapStack[trapStack.length - 1] !== trapId) return;

      if (e.key === 'Escape' && onEscapeRef.current) {
        e.preventDefault();
        e.stopPropagation();
        onEscapeRef.current();
        return;
      }
      if (e.key !== 'Tab') return;
      const items = getFocusable();
      if (items.length === 0) {
        e.preventDefault();
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      const current = document.activeElement as HTMLElement | null;
      if (e.shiftKey) {
        if (!current || current === first || !container.contains(current)) {
          e.preventDefault();
          last.focus();
        }
      } else {
        if (!current || current === last || !container.contains(current)) {
          e.preventDefault();
          first.focus();
        }
      }
    };

    document.addEventListener('keydown', onKeyDown, true);
    return () => {
      const idx = trapStack.indexOf(trapId);
      if (idx !== -1) trapStack.splice(idx, 1);
      document.removeEventListener('keydown', onKeyDown, true);
      if (prevFocused && typeof prevFocused.focus === 'function' && document.contains(prevFocused)) {
        prevFocused.focus({ preventScroll: true });
      }
    };
  }, [containerRef, active]);
}
