import { useEffect, useRef, useState } from "react";
import { Check, ChevronDown } from "lucide-react";

export interface DropdownOption<T extends string> {
  value: T;
  label: string;
  title?: string;
}

interface DropdownProps<T extends string> {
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
  value,
  options,
  onChange,
  title,
  compact = false,
  className = "",
}: DropdownProps<T>) {
  const [open, setOpen] = useState(false);
  const [focusedIdx, setFocusedIdx] = useState<number>(0);
  const rootRef = useRef<HTMLDivElement>(null);

  const selectedIdx = Math.max(
    0,
    options.findIndex((o) => o.value === value),
  );
  const selected = options[selectedIdx] ?? options[0];

  useEffect(() => {
    if (!open) return;
    setFocusedIdx(selectedIdx);
  }, [open, selectedIdx]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        e.stopPropagation();
        setFocusedIdx((i) => (i + 1) % Math.max(1, options.length));
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        e.stopPropagation();
        setFocusedIdx((i) => (i - 1 + options.length) % Math.max(1, options.length));
      } else if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        e.stopPropagation();
        const opt = options[focusedIdx];
        if (opt) {
          onChange(opt.value);
          setOpen(false);
        }
      }
    };
    window.addEventListener("mousedown", onPointerDown);
    window.addEventListener("keydown", onKeyDown, true);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown, true);
    };
  }, [open, options, focusedIdx, onChange]);

  return (
    <div ref={rootRef} className={`relative ${className}`}>
      <button
        type="button"
        title={title}
        aria-haspopup="listbox"
        aria-expanded={open}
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
          role="listbox"
          className="absolute left-0 right-0 mt-1 z-50 min-w-[150px] rounded-lg border border-[var(--ui-border)] bg-[var(--ui-panel)] shadow-2xl py-1 overflow-hidden"
        >
          {options.map((opt, idx) => {
            const isSelected = opt.value === value;
            const isFocused = idx === focusedIdx;
            return (
              <button
                key={opt.value}
                type="button"
                role="option"
                title={opt.title}
                aria-selected={isSelected}
                onMouseEnter={() => setFocusedIdx(idx)}
                onClick={() => {
                  onChange(opt.value);
                  setOpen(false);
                }}
                className={`w-full flex items-center justify-between gap-2 px-3 py-1.5 text-left transition-colors cursor-pointer ${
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
