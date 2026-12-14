import { useEffect, useId, useMemo, useRef, useState, type FocusEvent, type KeyboardEvent } from "react";
import {
  AlertTriangle,
  GalleryHorizontalEnd,
  Layers,
  Loader2,
  RotateCcw,
  Save,
  SlidersHorizontal,
} from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useSeriesStore } from "../store/useSeriesStore";
import { useT } from "../i18n";
import type { FilmstripStackMode, ShootingProfile } from "../types/gallery";

const PROFILES: { id: ShootingProfile; labelKey: "seriesProfileGeneral" | "seriesProfileLandscape" | "seriesProfilePortrait" | "seriesProfileStreet" }[] = [
  { id: "general", labelKey: "seriesProfileGeneral" },
  { id: "landscape", labelKey: "seriesProfileLandscape" },
  { id: "portrait", labelKey: "seriesProfilePortrait" },
  { id: "street", labelKey: "seriesProfileStreet" },
];

export function SeriesMenu() {
  const t = useT();
  const settings = useGalleryStore((s) => s.settings);
  const saveSettings = useGalleryStore((s) => s.saveSettings);
  const showToast = useGalleryStore((s) => s.showToast);
  const setSeriesFilter = useGalleryStore((s) => s.setSeriesFilter);

  const presets = useSeriesStore((s) => s.presets);
  const analyzing = useSeriesStore((s) => s.analyzing);
  const byId = useSeriesStore((s) => s.byId);
  const warnings = useSeriesStore((s) => s.warnings);
  const sessionProfile = useSeriesStore((s) => s.sessionProfile);
  const sessionOverrides = useSeriesStore((s) => s.sessionOverrides);
  const setSessionConfig = useSeriesStore((s) => s.setSessionConfig);
  const clearSessionConfig = useSeriesStore((s) => s.clearSessionConfig);
  const startAnalysis = useSeriesStore((s) => s.startAnalysis);
  const resetSeries = useSeriesStore((s) => s.reset);

  const panelId = useId();
  const cutId = `${panelId}-cut`;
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

  const seriesEnabled = settings.seriesEnabled ?? true;
  const stackMode: FilmstripStackMode = settings.filmstripStackMode ?? "collapsed";
  const effectiveProfile: ShootingProfile = sessionProfile ?? settings.shootingProfile ?? "general";
  const effectiveOverrides = sessionOverrides ?? settings.seriesOverrides ?? {};
  const preset = useMemo(
    () => presets.find((p) => p.profile === effectiveProfile),
    [presets, effectiveProfile],
  );
  const currentCut = effectiveOverrides.cut ?? preset?.cut ?? 0.35;
  const panoGraphEnabled =
    effectiveOverrides.panoGraphEnabled ?? preset?.panoGraphEnabled ?? true;
  const hasSessionChange = sessionProfile !== null || sessionOverrides !== null;

  const seriesCount = useMemo(
    () => Object.values(byId).filter((s) => s.members.length >= 2).length,
    [byId],
  );

  const handleToggleEnabled = async (next: boolean) => {
    const ok = await saveSettings({ seriesEnabled: next });
    if (!ok) return;
    const live = useGalleryStore.getState();
    if (next) {
      const activeShot = live.shots.find((s) => s.id === live.activeId);
      await startAnalysis(activeShot?.primaryPath ?? null, live.viewMode);
    } else {
      if (live.seriesFilter !== "all") {
        setSeriesFilter("all");
      }
      resetSeries();
    }
  };

  const handleToggleStackMode = async (mode: FilmstripStackMode) => {
    const ok = await saveSettings({ filmstripStackMode: mode });
    if (!ok) return;
    showToast(
      t(mode === "collapsed" ? "seriesStackModeCollapsedToast" : "seriesStackModeExpandedToast"),
    );
  };

  const handleSaveAsDefault = async () => {
    const ok = await saveSettings({
      shootingProfile: effectiveProfile,
      seriesOverrides: effectiveOverrides,
    });
    if (!ok) return;
    clearSessionConfig({
      ...settings,
      shootingProfile: effectiveProfile,
      seriesOverrides: effectiveOverrides,
    });
    showToast(t("seriesSavedAsDefaultToast"));
  };

  return (
    <div ref={rootRef} onKeyDown={handleKeyDown} onBlur={handleBlur} className="relative">
      <button
        ref={triggerRef}
        type="button"
        onClick={() => setOpen((o) => !o)}
        title={t("seriesMenuTitle")}
        aria-label={t("seriesMenuTitle")}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        className={`relative flex items-center gap-1 px-2 py-1.5 rounded-md border transition-colors cursor-pointer ${
          seriesEnabled && (seriesCount > 0 || open)
            ? "bg-teal-500/15 border-teal-500/50 text-teal-400"
            : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
        }`}
      >
        {analyzing ? (
          <Loader2 className="w-3.5 h-3.5 animate-spin text-teal-400" />
        ) : (
          <GalleryHorizontalEnd className="w-3.5 h-3.5" />
        )}
        {seriesEnabled && seriesCount > 0 && (
          <span className="text-[11px] font-medium tabular-nums">{seriesCount}</span>
        )}
      </button>

      {open && (
        <div
          id={panelId}
          role="dialog"
          aria-label={t("seriesMenuTitle")}
          className="absolute right-0 top-full mt-1.5 w-72 rounded-xl border border-[var(--ui-border)] bg-[var(--ui-panel)] shadow-2xl p-3.5 space-y-3.5 z-50 text-xs"
        >
          {/* Header + Enable switch */}
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-1.5 font-semibold text-[11px] uppercase tracking-wider text-[var(--ui-text-muted)]">
              <Layers className="w-3.5 h-3.5 text-teal-400" />
              <span>{t("seriesMenuTitle")}</span>
            </div>
            <input
              type="checkbox"
              aria-label={t("seriesToggleEnabled")}
              checked={seriesEnabled}
              onChange={(e) => void handleToggleEnabled(e.target.checked)}
              title={t("seriesToggleEnabled")}
              className="accent-teal-500 cursor-pointer"
            />
          </div>

          {seriesEnabled && (
            <>
              {/* Filmstrip stack mode */}
              <div className="space-y-1.5">
                <span className="text-[11px] text-[var(--ui-text-muted)]">
                  {t("seriesStackModeLabel")}
                </span>
                <div className="grid grid-cols-2 gap-1 bg-[var(--ui-bar-sub)] p-0.5 rounded-lg border border-[var(--ui-border)]">
                  <button
                    type="button"
                    onClick={() => void handleToggleStackMode("collapsed")}
                    className={`px-2 py-1 rounded-md text-[11px] font-medium transition-colors cursor-pointer ${
                      stackMode === "collapsed"
                        ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                        : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                    }`}
                  >
                    {t("seriesStackCollapsed")}
                  </button>
                  <button
                    type="button"
                    onClick={() => void handleToggleStackMode("expanded")}
                    className={`px-2 py-1 rounded-md text-[11px] font-medium transition-colors cursor-pointer ${
                      stackMode === "expanded"
                        ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                        : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                    }`}
                  >
                    {t("seriesStackExpanded")}
                  </button>
                </div>
              </div>

              {/* Session shooting profile */}
              <div className="space-y-1.5">
                <div className="flex items-center justify-between">
                  <span className="text-[11px] text-[var(--ui-text-muted)]">
                    {t("seriesProfileLabel")}
                  </span>
                  {hasSessionChange && (
                    <button
                      type="button"
                      onClick={() => clearSessionConfig(settings)}
                      className="inline-flex items-center gap-1 text-[10px] text-teal-400 hover:underline cursor-pointer"
                    >
                      <RotateCcw className="w-2.5 h-2.5" />
                      {t("reset")}
                    </button>
                  )}
                </div>
                <div className="grid grid-cols-2 gap-1">
                  {PROFILES.map((p) => (
                    <button
                      key={p.id}
                      type="button"
                      onClick={() => setSessionConfig(p.id, {})}
                      className={`px-2 py-1 rounded-md text-[11px] font-medium border transition-colors cursor-pointer ${
                        effectiveProfile === p.id
                          ? "bg-teal-500/20 border-teal-500/60 text-teal-300"
                          : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                      }`}
                    >
                      {t(p.labelKey)}
                    </button>
                  ))}
                </div>
              </div>

              {/* Live Sensitivity Slider (O(n) instant cut replay) */}
              <div className="space-y-1.5">
                <div className="flex items-center justify-between text-[11px]">
                  <label htmlFor={cutId} className="inline-flex items-center gap-1 text-[var(--ui-text-muted)]">
                    <SlidersHorizontal className="w-3 h-3" />
                    {t("seriesSensitivity")}
                  </label>
                  <span className="font-mono text-[var(--ui-text)] tabular-nums">
                    {currentCut.toFixed(2)}
                  </span>
                </div>
                <input
                  id={cutId}
                  type="range"
                  min={0.05}
                  max={0.85}
                  step={0.01}
                  value={currentCut}
                  onChange={(e) =>
                    setSessionConfig(effectiveProfile, {
                      ...effectiveOverrides,
                      cut: Number(e.target.value),
                    })
                  }
                  className="w-full accent-teal-500 cursor-pointer"
                />
                <div className="flex justify-between text-[10px] text-[var(--ui-text-subtle)]">
                  <span>{t("seriesSensitivityStrict")}</span>
                  <span>{t("seriesSensitivityLoose")}</span>
                </div>
              </div>

              {/* Panorama graph rollout toggle */}
              <label className="flex items-center justify-between gap-2 text-[11px] text-[var(--ui-text-muted)] cursor-pointer select-none">
                <span>{t("seriesPanoGraphLabel")}</span>
                <input
                  type="checkbox"
                  checked={panoGraphEnabled}
                  onChange={(e) =>
                    setSessionConfig(effectiveProfile, {
                      ...effectiveOverrides,
                      panoGraphEnabled: e.target.checked,
                    })
                  }
                  className="accent-teal-500 cursor-pointer"
                />
              </label>

              {/* Warnings / notices from analysis or partial tag writes */}
              {warnings.length > 0 && (
                <div
                  title={warnings.join("\n")}
                  className="rounded-lg border border-amber-500/40 bg-amber-500/10 px-2.5 py-2 space-y-1 text-[10px] text-amber-200"
                >
                  <div className="flex items-center gap-1 font-semibold text-amber-300">
                    <AlertTriangle className="w-3 h-3 shrink-0" />
                    <span>{t("seriesWarningsTitle")}</span>
                  </div>
                  <ul className="space-y-0.5 list-disc list-inside text-amber-100/90">
                    {warnings.slice(0, 3).map((w, idx) => (
                      <li key={idx} className="truncate">
                        {w}
                      </li>
                    ))}
                    {warnings.length > 3 && (
                      <li className="list-none text-amber-300/80">+{warnings.length - 3}</li>
                    )}
                  </ul>
                </div>
              )}

              {/* Footer status + Save as default */}
              <div className="pt-2 border-t border-[var(--ui-border)] space-y-2 text-[11px] text-[var(--ui-text-muted)]">
                <div className="flex items-center justify-between gap-2">
                  <span>
                    {analyzing
                      ? t("seriesAnalyzing")
                      : seriesCount === 0
                        ? t("seriesSummaryNone")
                        : `${seriesCount} ${t(seriesCount === 1 ? "seriesSummarySingle" : "seriesSummaryPlural")}`}
                  </span>
                  {hasSessionChange && (
                    <span className="text-[10px] text-teal-400/90">
                      {t("seriesSessionOnlyHint")}
                    </span>
                  )}
                </div>
                {hasSessionChange && (
                  <button
                    type="button"
                    onClick={() => void handleSaveAsDefault()}
                    className="w-full inline-flex items-center justify-center gap-1.5 px-2.5 py-1.5 rounded-lg bg-teal-500/15 border border-teal-500/45 text-teal-300 hover:bg-teal-500/25 text-[11px] font-medium transition-colors cursor-pointer"
                  >
                    <Save className="w-3 h-3" />
                    <span>{t("seriesSaveAsDefault")}</span>
                  </button>
                )}
              </div>
            </>
          )}
        </div>
      )}
    </div>
  );
}
