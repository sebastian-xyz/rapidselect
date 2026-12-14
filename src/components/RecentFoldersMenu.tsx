import { useEffect, useId, useRef, useState, type FocusEvent, type KeyboardEvent } from "react";
import { ChevronDown, Clock, FolderOpen } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { pathsEqual, splitFolderDisplay } from "../types/gallery";

interface RecentFoldersMenuProps {
  onOpenFolder: () => void;
}

export function RecentFoldersMenu({ onOpenFolder }: RecentFoldersMenuProps) {
  const t = useT();
  const folderPath = useGalleryStore((s) => s.folderPath);
  const recentFolders = useGalleryStore((s) => s.settings.recentFolders);
  const openFolder = useGalleryStore((s) => s.openFolder);

  const menuId = useId();
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);

  const closeMenu = (restoreFocus: boolean) => {
    setOpen(false);
    if (restoreFocus) {
      triggerRef.current?.focus({ preventScroll: true });
    }
  };

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    window.addEventListener("mousedown", onDown);
    return () => {
      window.removeEventListener("mousedown", onDown);
    };
  }, [open]);

  const handleKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (open && e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      closeMenu(true);
    }
  };

  const handleBlur = (e: FocusEvent<HTMLDivElement>) => {
    if (open && !rootRef.current?.contains(e.relatedTarget as Node | null)) {
      setOpen(false);
    }
  };

  return (
    <div ref={rootRef} onKeyDown={handleKeyDown} onBlur={handleBlur} className="relative flex items-center shrink-0">
      <button
        type="button"
        onClick={onOpenFolder}
        title={t("openFolderShortcut")}
        className={`flex items-center gap-1.5 px-2.5 py-1.5 bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] text-[var(--ui-text)] font-medium transition-colors cursor-pointer ${
          recentFolders.length > 0 ? "rounded-l-md" : "rounded-md"
        }`}
      >
        <FolderOpen className="w-3.5 h-3.5 text-emerald-500" />
        <span>{t("folder")}</span>
      </button>

      {recentFolders.length > 0 && (
        <button
          ref={triggerRef}
          type="button"
          onClick={() => setOpen((o) => !o)}
          title={t("recentFoldersTitle")}
          aria-label={t("recentFoldersTitle")}
          aria-haspopup="menu"
          aria-expanded={open}
          aria-controls={open ? menuId : undefined}
          className="px-1.5 py-1.5 rounded-r-md border-l border-[var(--ui-border)] bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
        >
          <ChevronDown className="w-3.5 h-3.5" />
        </button>
      )}

      {open && recentFolders.length > 0 && (
        <div
          id={menuId}
          role="menu"
          aria-label={t("recentFolders")}
          className="absolute left-0 top-full mt-1.5 w-72 rounded-xl border border-[var(--ui-border)] bg-[var(--ui-panel)] shadow-2xl py-1.5 z-50"
        >
          <div className="px-3 py-1 flex items-center gap-1.5 text-[10px] font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
            <Clock className="w-3 h-3" />
            <span>{t("recentFolders")}</span>
          </div>
          {recentFolders.map((rf) => {
            const { name, parentTrail } = splitFolderDisplay(rf.path);
            const isCurrent = pathsEqual(rf.path, folderPath);
            return (
              <button
                key={rf.path}
                type="button"
                role="menuitem"
                onClick={() => {
                  closeMenu(false);
                  void openFolder(rf.path);
                }}
                title={rf.path}
                className={`w-full px-3 py-1.5 flex items-center justify-between gap-2 text-left text-xs transition-colors cursor-pointer ${
                  isCurrent
                    ? "bg-emerald-500/15 text-emerald-500 font-medium"
                    : "text-[var(--ui-text-secondary)] hover:bg-[var(--ui-control)]"
                }`}
              >
                <div className="min-w-0 flex-1">
                  <div className="truncate">{name}</div>
                  {parentTrail && (
                    <div className="text-[10px] font-mono text-[var(--ui-text-muted)] truncate">
                      {parentTrail}
                    </div>
                  )}
                </div>
                {rf.lastStem && (
                  <span className="text-[10px] font-mono text-[var(--ui-text-muted)] shrink-0">
                    ↻ {rf.lastStem}
                  </span>
                )}
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}
