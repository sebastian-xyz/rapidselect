import { useEffect, useId, useRef, useState, type FocusEvent, type KeyboardEvent } from "react";
import { Filter, Layers, SlidersHorizontal, Star } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { COLOR_LABELS, type SeriesFilter } from "../types/gallery";

const SERIES_FILTERS: {
  id: SeriesFilter;
  labelKey:
    | "all"
    | "seriesFilterAny"
    | "seriesFilterHdr"
    | "seriesFilterStack"
    | "seriesFilterPano"
    | "seriesFilterUnpicked";
}[] = [
  { id: "all", labelKey: "all" },
  { id: "anySeries", labelKey: "seriesFilterAny" },
  { id: "unpickedSeries", labelKey: "seriesFilterUnpicked" },
  { id: "hdr", labelKey: "seriesFilterHdr" },
  { id: "focusStack", labelKey: "seriesFilterStack" },
  { id: "panorama", labelKey: "seriesFilterPano" },
];

export function AdvancedFilterMenu() {
  const t = useT();
  const minRating = useGalleryStore((s) => s.minRating);
  const colorFilter = useGalleryStore((s) => s.colorFilter);
  const editedOnly = useGalleryStore((s) => s.editedOnly);
  const seriesFilter = useGalleryStore((s) => s.seriesFilter);
  const seriesEnabled = useGalleryStore((s) => s.settings.seriesEnabled ?? true);
  const setMinRating = useGalleryStore((s) => s.setMinRating);
  const setColorFilter = useGalleryStore((s) => s.setColorFilter);
  const setEditedOnly = useGalleryStore((s) => s.setEditedOnly);
  const setSeriesFilter = useGalleryStore((s) => s.setSeriesFilter);
  const resetAdvancedFilters = useGalleryStore((s) => s.resetAdvancedFilters);

  const panelId = useId();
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

  const hasAdvancedFilter =
    minRating > 0 || colorFilter !== null || editedOnly || seriesFilter !== "all";

  return (
    <div ref={rootRef} onKeyDown={handleKeyDown} onBlur={handleBlur} className="relative">
      <button
        ref={triggerRef}
        type="button"
        onClick={() => setOpen((o) => !o)}
        title={t("advancedFilterTitle")}
        aria-label={t("advancedFilterTitle")}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        className={`relative p-1.5 rounded-md border transition-colors cursor-pointer ${
          hasAdvancedFilter || open
            ? "bg-emerald-500/15 border-emerald-500/60 text-emerald-500"
            : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
        }`}
      >
        <Filter className="w-3.5 h-3.5" />
        {hasAdvancedFilter && (
          <span className="absolute -top-0.5 -right-0.5 w-2 h-2 rounded-full bg-emerald-500" />
        )}
      </button>

      {open && (
        <div
          id={panelId}
          role="dialog"
          aria-label={t("filterHeading")}
          className="absolute right-0 top-full mt-1.5 w-64 rounded-xl border border-[var(--ui-border)] bg-[var(--ui-panel)] shadow-2xl p-3 space-y-3 z-50 text-xs"
        >
          <div className="flex items-center justify-between">
            <span className="font-semibold text-[11px] uppercase tracking-wider text-[var(--ui-text-muted)]">
              {t("filterHeading")}
            </span>
            {hasAdvancedFilter && (
              <button
                onClick={() => resetAdvancedFilters()}
                className="text-[11px] text-emerald-500 hover:underline cursor-pointer"
              >
                {t("reset")}
              </button>
            )}
          </div>

          {/* Min Star Rating */}
          <div className="space-y-1">
            <span className="text-[11px] text-[var(--ui-text-muted)]">{t("minStars")}</span>
            <div className="flex items-center gap-1">
              {[0, 1, 2, 3, 4, 5].map((r) => (
                <button
                  key={r}
                  onClick={() => setMinRating(r)}
                  className={`flex-1 py-1 rounded text-[11px] font-medium border transition-colors cursor-pointer flex items-center justify-center gap-0.5 ${
                    minRating === r
                      ? "bg-amber-500/20 border-amber-500/60 text-amber-500"
                      : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                  }`}
                >
                  {r === 0 ? (
                    t("all")
                  ) : (
                    <>
                      <span>{r}</span>
                      <Star className="w-2.5 h-2.5 fill-current" />
                    </>
                  )}
                </button>
              ))}
            </div>
          </div>

          {/* Color Label Filter */}
          <div className="space-y-1">
            <span className="text-[11px] text-[var(--ui-text-muted)]">{t("colorLabel")}</span>
            <div className="flex items-center gap-2">
              <button
                onClick={() => setColorFilter(null)}
                className={`px-2 py-0.5 rounded text-[11px] border cursor-pointer ${
                  colorFilter === null
                    ? "bg-[var(--ui-control)] border-[var(--ui-border)] text-[var(--ui-text)] font-medium"
                    : "border-transparent text-[var(--ui-text-muted)]"
                }`}
              >
                {t("all")}
              </button>
              {COLOR_LABELS.map((c) => (
                <button
                  key={c.id}
                  type="button"
                  title={t(c.labelKey)}
                  aria-label={t(c.labelKey)}
                  aria-pressed={colorFilter === c.id}
                  onClick={() => setColorFilter(colorFilter === c.id ? null : c.id)}
                  className={`w-4 h-4 rounded-full cursor-pointer transition-transform ${c.dotClass} ${
                    colorFilter === c.id
                      ? "ring-2 ring-emerald-500 ring-offset-2 ring-offset-[var(--ui-panel)] scale-110"
                      : "opacity-55 hover:opacity-100"
                  }`}
                />
              ))}
            </div>
          </div>

          {/* Series Type Filter */}
          {seriesEnabled && (
            <div className="space-y-1.5 pt-1 border-t border-[var(--ui-border)]">
              <span className="inline-flex items-center gap-1 text-[11px] text-[var(--ui-text-muted)]">
                <Layers className="w-3 h-3 text-teal-400" />
                {t("seriesFilterLabel")}
              </span>
              <div className="grid grid-cols-3 gap-1">
                {SERIES_FILTERS.map((sf) => (
                  <button
                    key={sf.id}
                    type="button"
                    onClick={() => setSeriesFilter(sf.id)}
                    className={`px-1.5 py-1 rounded text-[10px] font-medium border transition-colors cursor-pointer truncate ${
                      seriesFilter === sf.id
                        ? "bg-teal-500/20 border-teal-500/60 text-teal-300"
                        : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                    }`}
                  >
                    {t(sf.labelKey)}
                  </button>
                ))}
              </div>
            </div>
          )}

          {/* Edited in RapidRAW */}
          <label className="flex items-center gap-2 text-[var(--ui-text)] cursor-pointer pt-1 border-t border-[var(--ui-border)]">
            <input
              type="checkbox"
              checked={editedOnly}
              onChange={(e) => setEditedOnly(e.target.checked)}
              className="accent-emerald-500"
            />
            <SlidersHorizontal className="w-3.5 h-3.5 text-violet-400" />
            <span>{t("editedOnlyLabel")}</span>
          </label>
        </div>
      )}
    </div>
  );
}
