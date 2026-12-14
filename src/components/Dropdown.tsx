import { useEffect, useId, useRef, useState, type FocusEvent, type KeyboardEvent } from "react";
import { Check, ChevronDown } from "lucide-react";

export interface DropdownOption<T extends string> {
  value: T;
  label: string;
  title?: string;
}

interface DropdownProps<T extends string> {
  id?: string;
  ariaLabel?: string;
  value: T;
  options: DropdownOption<T>[];
  onChange: (value: T) => void;
  title?: string;
  compact?: boolean;
  className?: string;
}

/**
 * Custom themed dropdown that replaces native `<select>` to avoid WebKitGTK/GTK3
 * forced white backgrounds in dark mode and ensure identical crisp styling in dark & light UI themes.
 */
export function Dropdown<T extends string>({
  id,
  ariaLabel,
  value,
  options,
  onChange,
  title,
  compact = false,
  className = "",
}: DropdownProps<T>) {
  const listboxId = useId();
  const [open, setOpen] = useState(false);
  const [focusedIdx, setFocusedIdx] = useState<number>(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const optionRefs = useRef<Array<HTMLButtonElement | null>>([]);

  const optionId = (idx: number) => `${listboxId}-opt-${idx}`;

  const selectedIdx = Math.max(
    0,
    options.findIndex((o) => o.value === value),
  );
  const selected = options[selectedIdx] ?? options[0];

  const closeMenu = (restoreFocus: boolean) => {
    setOpen(false);
    if (restoreFocus) {
      triggerRef.current?.focus({ preventScroll: true });
    }
  };

  const focusOption = (idx: number) => {
    if (options.length === 0) return;
    const clamped = ((idx % options.length) + options.length) % options.length;
    setFocusedIdx(clamped);
    optionRefs.current[clamped]?.focus({ preventScroll: true });
  };

  useEffect(() => {
    if (!open) return;
    setFocusedIdx(selectedIdx);
    optionRefs.current[selectedIdx]?.focus({ preventScroll: true });
  }, [open, selectedIdx]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    window.addEventListener("mousedown", onPointerDown);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
    };
  }, [open]);

  const handleKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (!open) {
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        e.stopPropagation();
        setOpen(true);
      }
      return;
    }

    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      closeMenu(true);
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      e.stopPropagation();
      focusOption(focusedIdx + 1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      e.stopPropagation();
      focusOption(focusedIdx - 1);
    } else if (e.key === "Home") {
      e.preventDefault();
      e.stopPropagation();
      focusOption(0);
    } else if (e.key === "End") {
      e.preventDefault();
      e.stopPropagation();
      focusOption(options.length - 1);
    } else if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      e.stopPropagation();
      const targetIdx = optionRefs.current.indexOf(e.target as HTMLButtonElement);
      const opt = options[targetIdx >= 0 ? targetIdx : focusedIdx];
      if (opt) {
        onChange(opt.value);
        closeMenu(true);
      }
    }
  };

  const handleBlur = (e: FocusEvent<HTMLDivElement>) => {
    if (!open) return;
    if (!rootRef.current?.contains(e.relatedTarget as Node | null)) {
      setOpen(false);
    }
  };

  const activeDescendantId = open && options[focusedIdx] ? optionId(focusedIdx) : undefined;

  return (
    <div ref={rootRef} className={`relative ${className}`} onKeyDown={handleKeyDown} onBlur={handleBlur}>
      <button
        ref={triggerRef}
        id={id}
        type="button"
        title={title}
        aria-label={ariaLabel}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listboxId : undefined}
        aria-activedescendant={activeDescendantId}
        onClick={() => setOpen((o) => !o)}
        className={`w-full flex items-center justify-between gap-2 rounded-lg border transition-colors cursor-pointer text-left ${
          compact ? "px-2.5 py-1 text-[11px]" : "px-3 py-2 text-xs"
        } bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text)] hover:border-emerald-500/70 focus:outline-none focus:border-emerald-500`}
      >
        <span className="truncate">{selected?.label ?? value}</span>
        <ChevronDown
          className={`w-3.5 h-3.5 shrink-0 text-[var(--ui-text-muted)] transition-transform ${
            open ? "rotate-180" : ""
          }`}
        />
      </button>

      {open && (
        <div
          id={listboxId}
          data-modal-root=""
          role="listbox"
          aria-activedescendant={activeDescendantId}
          className="absolute left-0 right-0 mt-1 z-50 min-w-[150px] rounded-lg border border-[var(--ui-border)] bg-[var(--ui-panel)] shadow-2xl py-1 overflow-hidden"
        >
          {options.map((opt, idx) => {
            const isSelected = opt.value === value;
            const isFocused = idx === focusedIdx;
            return (
              <button
                key={opt.value}
                id={optionId(idx)}
                ref={(el) => {
                  optionRefs.current[idx] = el;
                }}
                type="button"
                role="option"
                tabIndex={-1}
                title={opt.title}
                aria-selected={isSelected}
                onFocus={() => setFocusedIdx(idx)}
                onMouseEnter={() => {
                  setFocusedIdx(idx);
                  optionRefs.current[idx]?.focus({ preventScroll: true });
                }}
                onClick={() => {
                  onChange(opt.value);
                  closeMenu(true);
                }}
                className={`w-full flex items-center justify-between gap-2 px-3 py-1.5 text-left transition-colors cursor-pointer focus:outline-none ${
                  compact ? "text-[11px]" : "text-xs"
                } ${
                  isSelected
                    ? "bg-emerald-600/15 text-emerald-500 font-medium"
                    : isFocused
                      ? "bg-[var(--ui-control)] text-[var(--ui-text)]"
                      : "text-[var(--ui-text-secondary)] hover:bg-[var(--ui-control)]"
                }`}
              >
                <span className="truncate">{opt.label}</span>
                {isSelected && <Check className="w-3.5 h-3.5 shrink-0 text-emerald-500" />}
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}
