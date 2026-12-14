import { useEffect, useRef, type ReactNode, type RefObject } from "react";

const FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not([disabled])",
  "input:not([disabled]):not([type='hidden'])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  "[tabindex]:not([tabindex='-1'])",
].join(",");

function getFocusableElements(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter((el) => {
    if (el.hasAttribute("disabled") || el.getAttribute("aria-hidden") === "true") return false;
    return el.offsetParent !== null || el === document.activeElement || el.tabIndex >= 0;
  });
}

interface ModalFrameProps {
  children: ReactNode;
  role?: "dialog" | "alertdialog";
  labelledBy?: string;
  label?: string;
  describedBy?: string;
  onClose?: () => void;
  disableEscape?: boolean;
  disableBackdropClose?: boolean;
  className?: string;
  backdropClassName?: string;
  initialFocusRef?: RefObject<HTMLElement | null>;
}

/**
 * Shared accessible modal wrapper enforcing dialog semantics, focus trapping,
 * Escape handling (even from inside form controls), and focus restoration on unmount.
 */
export function ModalFrame({
  children,
  role = "dialog",
  labelledBy,
  label,
  describedBy,
  onClose,
  disableEscape = false,
  disableBackdropClose = false,
  className = "",
  backdropClassName = "fixed inset-0 z-50 flex items-center justify-center bg-black/70 backdrop-blur-xs p-4",
  initialFocusRef,
}: ModalFrameProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);

  useEffect(() => {
    previousFocusRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;

    const panel = panelRef.current;
    if (panel && !panel.contains(document.activeElement)) {
      const target = initialFocusRef?.current ?? getFocusableElements(panel)[0] ?? panel;
      target.focus({ preventScroll: true });
    }

    return () => {
      const prev = previousFocusRef.current;
      if (prev && prev.isConnected) {
        prev.focus({ preventScroll: true });
      }
    };
  }, [initialFocusRef]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const panel = panelRef.current;
      if (!panel) return;
      // Only the topmost mounted modal handles Tab / Escape.
      const modals = document.querySelectorAll<HTMLElement>("[data-modal-root]");
      if (modals.length === 0 || modals[modals.length - 1] !== panel) return;

      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        if (!disableEscape && onClose) {
          onClose();
        }
        return;
      }

      if (e.key === "Tab") {
        const focusables = getFocusableElements(panel);
        if (focusables.length === 0) {
          e.preventDefault();
          panel.focus({ preventScroll: true });
          return;
        }
        const first = focusables[0];
        const last = focusables[focusables.length - 1];
        const active = document.activeElement as HTMLElement | null;
        if (e.shiftKey) {
          if (!active || active === first || !panel.contains(active)) {
            e.preventDefault();
            last.focus({ preventScroll: true });
          }
        } else if (!active || active === last || !panel.contains(active)) {
          e.preventDefault();
          first.focus({ preventScroll: true });
        }
      }
    };

    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [disableEscape, onClose]);

  return (
    <div
      className={backdropClassName}
      onMouseDown={(e) => {
        if (!disableBackdropClose && onClose && e.target === e.currentTarget) {
          onClose();
        }
      }}
    >
      <div
        ref={panelRef}
        data-modal-root=""
        role={role}
        aria-modal="true"
        aria-labelledby={labelledBy}
        aria-label={labelledBy ? undefined : label}
        aria-describedby={describedBy}
        tabIndex={-1}
        className={`outline-none ${className}`}
      >
        {children}
      </div>
    </div>
  );
}
