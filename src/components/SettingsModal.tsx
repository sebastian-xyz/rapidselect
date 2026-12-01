import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  CheckCircle2,
  ChevronDown,
  Cloud,
  FolderSearch,
  Layers,
  Loader2,
  Moon,
  PlugZap,
  RotateCcw,
  Sun,
  Trash2,
  X,
} from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useSeriesStore } from "../store/useSeriesStore";
import { useT } from "../i18n";
import { Dropdown } from "./Dropdown";
import type {
  ImmichConfigStatus,
  ImmichConnectionInfo,
  SaveImmichConfigResponse,
  SeriesOverrides,
  SeriesWeights,
  ShootingProfile,
  UiTheme,
  ViewMode,
} from "../types/gallery";

export function SettingsModal() {
  const t = useT();
  const sourceMode = useGalleryStore((s) => s.sourceMode);
  const settings = useGalleryStore((s) => s.settings);
  const rapidrawInfo = useGalleryStore((s) => s.rapidrawInfo);
  const immichStatus = useGalleryStore((s) => s.immichStatus);
  const setShowSettings = useGalleryStore((s) => s.setShowSettings);
  const saveSettings = useGalleryStore((s) => s.saveSettings);
  const refreshRapidRawDetection = useGalleryStore((s) => s.refreshRapidRawDetection);
  const refreshImmichStatus = useGalleryStore((s) => s.refreshImmichStatus);
  const closeImmichSession = useGalleryStore((s) => s.closeImmichSession);
  const viewMode = useGalleryStore((s) => s.viewMode);
  const activeId = useGalleryStore((s) => s.activeId);
  const shots = useGalleryStore((s) => s.shots);

  const presets = useSeriesStore((s) => s.presets);
  const loadPresets = useSeriesStore((s) => s.loadPresets);
  const clearSessionConfig = useSeriesStore((s) => s.clearSessionConfig);
  const startSeriesAnalysis = useSeriesStore((s) => s.startAnalysis);
  const resetSeries = useSeriesStore((s) => s.reset);

  const [rapidrawCmd, setRapidrawCmd] = useState(settings.rapidrawCommand ?? "");
  const [defaultViewMode, setDefaultViewMode] = useState<ViewMode>(settings.defaultViewMode);
  const [syncJpgSidecar, setSyncJpgSidecar] = useState(settings.syncJpgSidecar);
  const [enableXmpSync, setEnableXmpSync] = useState(settings.enableXmpSync);
  const [autoAdvance, setAutoAdvance] = useState(settings.autoAdvance);
  const [confirmDelete, setConfirmDelete] = useState(settings.confirmDelete);
  const [includeSubfolders, setIncludeSubfolders] = useState(settings.includeSubfolders);
  const [language, setLanguage] = useState(settings.language || "auto");
  const [theme, setTheme] = useState<UiTheme>(settings.theme === "light" ? "light" : "dark");

  const [seriesEnabled, setSeriesEnabled] = useState(settings.seriesEnabled ?? true);
  const [shootingProfile, setShootingProfile] = useState<ShootingProfile>(
    settings.shootingProfile ?? "general",
  );
  const [seriesOverrides, setSeriesOverrides] = useState<SeriesOverrides>(
    settings.seriesOverrides ?? {},
  );
  const [showSeriesAdvanced, setShowSeriesAdvanced] = useState(false);

  const [immichUrl, setImmichUrl] = useState(immichStatus?.serverUrl ?? settings.immichUrl ?? "");
  const [immichApiKey, setImmichApiKey] = useState("");
  const [immichAllowInvalidCerts, setImmichAllowInvalidCerts] = useState(
    immichStatus?.allowInvalidCerts ?? settings.immichAllowInvalidCerts ?? false,
  );
  const [immichTesting, setImmichTesting] = useState(false);
  const [immichTestOk, setImmichTestOk] = useState<ImmichConnectionInfo | null>(null);
  const [immichTestErr, setImmichTestErr] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    void refreshRapidRawDetection();
    void refreshImmichStatus();
    if (presets.length === 0) {
      void loadPresets();
    }
  }, [loadPresets, presets.length, refreshImmichStatus, refreshRapidRawDetection]);

  useEffect(() => {
    if (immichStatus) {
      setImmichUrl(immichStatus.serverUrl);
      setImmichAllowInvalidCerts(immichStatus.allowInvalidCerts);
    }
  }, [immichStatus]);

  const browseBinary = async () => {
    const picked = await open({
      directory: false,
      multiple: false,
      title: t("settingsRapidRawBrowseTitle"),
    });
    if (typeof picked === "string") {
      setRapidrawCmd(picked);
    }
  };

  const handleTestImmich = async () => {
    setImmichTesting(true);
    setImmichTestOk(null);
    setImmichTestErr(null);
    try {
      const info = await invoke<ImmichConnectionInfo>("test_immich_connection", {
        serverUrl: immichUrl,
        apiKey: immichApiKey.trim() || null,
        allowInvalidCerts: immichAllowInvalidCerts,
      });
      setImmichTestOk(info);
    } catch (err) {
      setImmichTestErr(String(err));
    } finally {
      setImmichTesting(false);
    }
  };

  const handleClearImmichKey = async () => {
    setImmichTestOk(null);
    setImmichTestErr(null);
    try {
      await invoke<ImmichConfigStatus>("clear_immich_api_key");
      setImmichApiKey("");
      if (sourceMode === "immich") {
        closeImmichSession();
      }
      await refreshImmichStatus();
    } catch (err) {
      setImmichTestErr(String(err));
    }
  };

  const handleSave = async () => {
    setSaving(true);
    setImmichTestErr(null);
    try {
      const savedImmich = await invoke<SaveImmichConfigResponse>("save_immich_config", {
        serverUrl: immichUrl,
        apiKey: immichApiKey.trim() || null,
        allowInvalidCerts: immichAllowInvalidCerts,
      });
      const prevSeriesEnabled = settings.seriesEnabled ?? true;
      await saveSettings({
        rapidrawCommand: rapidrawCmd.trim() || null,
        defaultViewMode,
        syncJpgSidecar,
        enableXmpSync,
        autoAdvance,
        confirmDelete,
        includeSubfolders,
        language,
        theme,
        immichUrl: savedImmich.status.serverUrl || null,
        immichAllowInvalidCerts: savedImmich.status.allowInvalidCerts,
        seriesEnabled,
        shootingProfile,
        seriesOverrides,
      });
      if (seriesEnabled) {
        clearSessionConfig(useGalleryStore.getState().settings);
      }
      if (seriesEnabled && !prevSeriesEnabled && shots.length > 0) {
        const activeShot = shots.find((s) => s.id === activeId);
        void startSeriesAnalysis(activeShot?.primaryPath ?? null, viewMode, true);
      } else if (!seriesEnabled && prevSeriesEnabled) {
        resetSeries();
      }
      if (savedImmich.sessionReset && sourceMode === "immich") {
        closeImmichSession();
      }
      await refreshImmichStatus();
      setShowSettings(false);
    } catch (err) {
      setImmichTestErr(String(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div
      onClick={() => setShowSettings(false)}
      className="fixed inset-0 z-50 bg-black/65 backdrop-blur-xs flex items-center justify-center p-4"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-lg max-h-[90vh] flex flex-col rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
      >
        <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between shrink-0">
          <h2 className="font-semibold text-[var(--ui-text)]">{t("settings")}</h2>
          <button
            onClick={() => setShowSettings(false)}
            className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-5 overflow-y-auto">
          {/* UI Theme (only chrome: top/bottom/modals; photo stage always stays dark) */}
          <div className="space-y-2">
            <label className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
              {t("settingsAppearance")}
            </label>
            <div className="grid grid-cols-2 gap-2">
              <button
                type="button"
                onClick={() => setTheme("dark")}
                className={`flex items-center justify-center gap-2 px-3 py-2 rounded-lg border text-xs font-medium transition-colors cursor-pointer ${
                  theme === "dark"
                    ? "bg-emerald-500/15 border-emerald-500 text-emerald-500"
                    : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <Moon className="w-3.5 h-3.5" />
                <span>{t("settingsThemeDark")}</span>
              </button>
              <button
                type="button"
                onClick={() => setTheme("light")}
                className={`flex items-center justify-center gap-2 px-3 py-2 rounded-lg border text-xs font-medium transition-colors cursor-pointer ${
                  theme === "light"
                    ? "bg-emerald-500/15 border-emerald-500 text-emerald-600"
                    : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <Sun className="w-3.5 h-3.5" />
                <span>{t("settingsThemeLight")}</span>
              </button>
            </div>
          </div>

          {/* RapidRAW detection & command override */}
          <div className="space-y-2">
            <label className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
              {t("settingsRapidRawIntegration")}
            </label>

            {rapidrawInfo && (
              <div
                className={`flex items-center gap-2 px-3 py-2 rounded-lg text-xs border ${
                  rapidrawInfo.found
                    ? "bg-emerald-500/10 border-emerald-500/40 text-emerald-500"
                    : "bg-amber-500/10 border-amber-500/40 text-amber-500"
                }`}
              >
                {rapidrawInfo.found ? (
                  <CheckCircle2 className="w-4 h-4 shrink-0" />
                ) : (
                  <AlertTriangle className="w-4 h-4 shrink-0" />
                )}
                <span className="truncate font-mono">{rapidrawInfo.label}</span>
              </div>
            )}

            <div className="flex items-center gap-2">
              <input
                type="text"
                value={rapidrawCmd}
                onChange={(e) => setRapidrawCmd(e.target.value)}
                placeholder={t("settingsRapidRawPlaceholder")}
                className="flex-1 px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] placeholder:text-[var(--ui-text-subtle)] focus:outline-none focus:border-emerald-500 font-mono"
              />
              <button
                type="button"
                onClick={browseBinary}
                title={t("settingsRapidRawBrowseTooltip")}
                className="px-2.5 py-2 rounded-lg bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] text-[var(--ui-text)] cursor-pointer"
              >
                <FolderSearch className="w-4 h-4" />
              </button>
            </div>
          </div>

          {/* Immich integration (RapidRAW server-side metadata sync) */}
          <div className="space-y-2.5 p-3.5 rounded-xl bg-[var(--ui-input)]/50 border border-[var(--ui-border)]">
            <div className="flex items-center justify-between gap-2">
              <label className="flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
                <Cloud className="w-3.5 h-3.5 text-sky-400" />
                <span>{t("immichSectionTitle")}</span>
              </label>
              <span
                className={`px-2 py-0.5 rounded-full text-[10px] font-medium ${
                  immichStatus?.configured
                    ? "bg-emerald-500/15 text-emerald-500"
                    : "bg-[var(--ui-control)] text-[var(--ui-text-muted)]"
                }`}
              >
                {immichStatus?.configured
                  ? t("immichStatusConfigured")
                  : t("immichStatusUnconfigured")}
              </span>
            </div>

            <div className="space-y-1.5">
              <label className="block text-[11px] font-medium text-[var(--ui-text-muted)]">
                {t("immichServerUrlLabel")}
              </label>
              <input
                type="url"
                value={immichUrl}
                onChange={(e) => {
                  setImmichUrl(e.target.value);
                  setImmichTestOk(null);
                  setImmichTestErr(null);
                }}
                placeholder={t("immichServerUrlPlaceholder")}
                className="w-full px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] placeholder:text-[var(--ui-text-subtle)] focus:outline-none focus:border-emerald-500 font-mono"
              />
            </div>

            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <label className="block text-[11px] font-medium text-[var(--ui-text-muted)]">
                  {t("immichApiKeyLabel")}
                </label>
                {immichStatus?.hasApiKey && immichStatus.apiKeyPreview && (
                  <span className="text-[10px] font-mono text-emerald-500">
                    {immichStatus.apiKeyPreview}
                  </span>
                )}
              </div>
              <div className="flex items-center gap-2">
                <input
                  type="password"
                  value={immichApiKey}
                  onChange={(e) => {
                    setImmichApiKey(e.target.value);
                    setImmichTestOk(null);
                    setImmichTestErr(null);
                  }}
                  placeholder={
                    immichStatus?.hasApiKey
                      ? t("immichApiKeySavedPlaceholder")
                      : t("immichApiKeyPlaceholder")
                  }
                  autoComplete="off"
                  className="flex-1 px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] placeholder:text-[var(--ui-text-subtle)] focus:outline-none focus:border-emerald-500 font-mono"
                />
                {immichStatus?.hasApiKey && (
                  <button
                    type="button"
                    onClick={() => void handleClearImmichKey()}
                    title={t("immichClearKeyTooltip")}
                    className="px-2.5 py-2 rounded-lg bg-[var(--ui-control)] hover:bg-rose-500/20 text-[var(--ui-text-muted)] hover:text-rose-400 cursor-pointer"
                  >
                    <Trash2 className="w-4 h-4" />
                  </button>
                )}
              </div>
            </div>

            <label className="flex items-start gap-2.5 cursor-pointer pt-0.5">
              <input
                type="checkbox"
                checked={immichAllowInvalidCerts}
                onChange={(e) => {
                  setImmichAllowInvalidCerts(e.target.checked);
                  setImmichTestOk(null);
                  setImmichTestErr(null);
                }}
                className="mt-0.5 accent-emerald-500"
              />
              <div>
                <div className="text-xs font-medium text-[var(--ui-text)]">
                  {t("immichAllowInvalidCertsTitle")}
                </div>
                <div className="text-[11px] text-[var(--ui-text-muted)]">
                  {t("immichAllowInvalidCertsDesc")}
                </div>
              </div>
            </label>

            <div className="flex items-center justify-between gap-2 pt-0.5">
              <button
                type="button"
                disabled={immichTesting || !immichUrl.trim()}
                onClick={() => void handleTestImmich()}
                className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] disabled:opacity-50 text-xs font-medium text-[var(--ui-text)] cursor-pointer disabled:cursor-default"
              >
                {immichTesting ? (
                  <Loader2 className="w-3.5 h-3.5 animate-spin" />
                ) : (
                  <PlugZap className="w-3.5 h-3.5 text-sky-400" />
                )}
                <span>
                  {immichTesting ? t("immichTestingConnection") : t("immichTestConnection")}
                </span>
              </button>
            </div>

            {immichTestOk && (
              <div className="flex items-center gap-2 px-3 py-2 rounded-lg text-xs border bg-emerald-500/10 border-emerald-500/40 text-emerald-500">
                <CheckCircle2 className="w-4 h-4 shrink-0" />
                <span className="truncate">
                  {t("immichConnectedPrefix")}{" "}
                  <strong className="font-semibold">
                    {immichTestOk.userName || immichTestOk.userEmail}
                  </strong>{" "}
                  · Immich v{immichTestOk.version}
                </span>
              </div>
            )}

            {immichTestErr && (
              <div className="flex items-start gap-2 px-3 py-2 rounded-lg text-xs border bg-rose-500/10 border-rose-500/40 text-rose-400">
                <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
                <span className="break-words">{immichTestErr}</span>
              </div>
            )}

            <p className="text-[11px] leading-relaxed text-[var(--ui-text-muted)]">
              {t("immichSchemaHint")}
            </p>
          </div>

          {/* Image Stacks & Series Detection */}
          {(() => {
            const preset = presets.find((p) => p.profile === shootingProfile);
            const effCut = seriesOverrides.cut ?? preset?.cut ?? 0.35;
            const effDetectHdr = seriesOverrides.detectHdr ?? preset?.detectHdr ?? true;
            const effDetectStack =
              seriesOverrides.detectFocusStack ?? preset?.detectFocusStack ?? true;
            const effMaxGap = seriesOverrides.maxGapS ?? preset?.maxGapS ?? 10;
            const effPatience = seriesOverrides.patience ?? preset?.patience ?? 2;
            const effMaxShiftPct = Math.round(
              (seriesOverrides.maxShift ?? preset?.maxShift ?? 0.25) * 100,
            );
            const effWeights: SeriesWeights = seriesOverrides.weights ??
              preset?.weights ?? { visual: 0.5, color: 0.2, time: 0.2, settings: 0.1 };
            const hasOverrides = Object.keys(seriesOverrides).length > 0;
            const profileMeta: {
              id: ShootingProfile;
              label: string;
              desc: string;
            }[] = [
              { id: "general", label: t("seriesProfileGeneral"), desc: t("seriesProfileGeneralDesc") },
              {
                id: "landscape",
                label: t("seriesProfileLandscape"),
                desc: t("seriesProfileLandscapeDesc"),
              },
              {
                id: "portrait",
                label: t("seriesProfilePortrait"),
                desc: t("seriesProfilePortraitDesc"),
              },
              { id: "street", label: t("seriesProfileStreet"), desc: t("seriesProfileStreetDesc") },
            ];
            const activeDesc = profileMeta.find((p) => p.id === shootingProfile)?.desc ?? "";

            const updateWeight = (key: keyof SeriesWeights, rawVal: number) => {
              const next: SeriesWeights = { ...effWeights, [key]: Math.max(0, rawVal) };
              const sum = next.visual + next.color + next.time + next.settings;
              const norm =
                sum > 0.001
                  ? {
                      visual: Number((next.visual / sum).toFixed(2)),
                      color: Number((next.color / sum).toFixed(2)),
                      time: Number((next.time / sum).toFixed(2)),
                      settings: Number((next.settings / sum).toFixed(2)),
                    }
                  : effWeights;
              setSeriesOverrides((o) => ({ ...o, weights: norm }));
            };

            return (
              <div className="space-y-3 p-3.5 rounded-xl bg-[var(--ui-input)]/50 border border-[var(--ui-border)]">
                <div className="flex items-center justify-between gap-2">
                  <label className="flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
                    <Layers className="w-3.5 h-3.5 text-teal-400" />
                    <span>{t("seriesMenuTitle")}</span>
                    {hasOverrides && (
                      <span className="px-1.5 py-0.2 rounded-full bg-teal-500/15 text-teal-400 text-[10px] font-medium normal-case">
                        {t("seriesCustomizedBadge")}
                      </span>
                    )}
                  </label>
                  <input
                    type="checkbox"
                    checked={seriesEnabled}
                    onChange={(e) => setSeriesEnabled(e.target.checked)}
                    className="accent-teal-500 cursor-pointer"
                  />
                </div>

                {seriesEnabled && (
                  <>
                    <div className="space-y-1.5">
                      <div className="grid grid-cols-4 gap-1.5">
                        {profileMeta.map((p) => (
                          <button
                            key={p.id}
                            type="button"
                            onClick={() => {
                              setShootingProfile(p.id);
                              setSeriesOverrides({});
                            }}
                            className={`px-2 py-1.5 rounded-lg border text-xs font-medium transition-colors cursor-pointer ${
                              shootingProfile === p.id
                                ? "bg-teal-500/15 border-teal-500 text-teal-400"
                                : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                            }`}
                          >
                            {p.label}
                          </button>
                        ))}
                      </div>
                      <p className="text-[11px] text-[var(--ui-text-muted)]">{activeDesc}</p>
                    </div>

                    {/* Sensitivity slider */}
                    <div className="space-y-1">
                      <div className="flex items-center justify-between text-[11px]">
                        <span className="text-[var(--ui-text-muted)]">{t("seriesSensitivity")}</span>
                        <span className="font-mono tabular-nums text-[var(--ui-text)]">
                          {effCut.toFixed(2)}
                        </span>
                      </div>
                      <input
                        type="range"
                        min={0.05}
                        max={0.85}
                        step={0.01}
                        value={effCut}
                        onChange={(e) =>
                          setSeriesOverrides((o) => ({ ...o, cut: Number(e.target.value) }))
                        }
                        className="w-full accent-teal-500 cursor-pointer"
                      />
                      <div className="flex justify-between text-[10px] text-[var(--ui-text-subtle)]">
                        <span>{t("seriesSensitivityStrict")}</span>
                        <span>{t("seriesSensitivityLoose")}</span>
                      </div>
                    </div>

                    {/* Special series detection toggles */}
                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                      <label className="flex items-center gap-2 text-xs text-[var(--ui-text)] cursor-pointer">
                        <input
                          type="checkbox"
                          checked={effDetectHdr}
                          onChange={(e) =>
                            setSeriesOverrides((o) => ({ ...o, detectHdr: e.target.checked }))
                          }
                          className="accent-amber-500"
                        />
                        <span>{t("seriesDetectHdr")}</span>
                      </label>
                      <label className="flex items-center gap-2 text-xs text-[var(--ui-text)] cursor-pointer">
                        <input
                          type="checkbox"
                          checked={effDetectStack}
                          onChange={(e) =>
                            setSeriesOverrides((o) => ({
                              ...o,
                              detectFocusStack: e.target.checked,
                            }))
                          }
                          className="accent-violet-500"
                        />
                        <span>{t("seriesDetectFocusStack")}</span>
                      </label>
                    </div>

                    {/* Advanced collapsible */}
                    <div className="pt-1 border-t border-[var(--ui-border)]">
                      <div className="flex items-center justify-between">
                        <button
                          type="button"
                          onClick={() => setShowSeriesAdvanced((v) => !v)}
                          className="inline-flex items-center gap-1 text-[11px] font-medium text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
                        >
                          <ChevronDown
                            className={`w-3.5 h-3.5 transition-transform ${
                              showSeriesAdvanced ? "rotate-180" : ""
                            }`}
                          />
                          <span>{t("seriesAdvancedHeading")}</span>
                        </button>
                        {hasOverrides && (
                          <button
                            type="button"
                            onClick={() => setSeriesOverrides({})}
                            className="inline-flex items-center gap-1 text-[11px] text-teal-400 hover:underline cursor-pointer"
                          >
                            <RotateCcw className="w-3 h-3" />
                            <span>{t("seriesResetToProfile")}</span>
                          </button>
                        )}
                      </div>

                      {showSeriesAdvanced && (
                        <div className="mt-3 space-y-2.5 text-[11px]">
                          <div className="grid grid-cols-3 gap-2">
                            <label className="space-y-1">
                              <span className="block text-[var(--ui-text-muted)]">
                                {t("seriesMaxGap")}
                              </span>
                              <input
                                type="number"
                                min={1}
                                max={3600}
                                value={effMaxGap}
                                onChange={(e) =>
                                  setSeriesOverrides((o) => ({
                                    ...o,
                                    maxGapS: Math.max(1, Number(e.target.value) || 10),
                                  }))
                                }
                                className="w-full px-2 py-1 rounded bg-[var(--ui-input)] border border-[var(--ui-border)] font-mono text-[var(--ui-text)]"
                              />
                            </label>
                            <label className="space-y-1">
                              <span className="block text-[var(--ui-text-muted)]">
                                {t("seriesPatience")}
                              </span>
                              <input
                                type="number"
                                min={1}
                                max={10}
                                value={effPatience}
                                onChange={(e) =>
                                  setSeriesOverrides((o) => ({
                                    ...o,
                                    patience: Math.max(1, Math.min(10, Number(e.target.value) || 2)),
                                  }))
                                }
                                className="w-full px-2 py-1 rounded bg-[var(--ui-input)] border border-[var(--ui-border)] font-mono text-[var(--ui-text)]"
                              />
                            </label>
                            <label className="space-y-1">
                              <span className="block text-[var(--ui-text-muted)]">
                                {t("seriesMaxShift")}
                              </span>
                              <input
                                type="number"
                                min={2}
                                max={50}
                                value={effMaxShiftPct}
                                onChange={(e) =>
                                  setSeriesOverrides((o) => ({
                                    ...o,
                                    maxShift: Math.max(0.02, Math.min(0.5, (Number(e.target.value) || 25) / 100)),
                                  }))
                                }
                                className="w-full px-2 py-1 rounded bg-[var(--ui-input)] border border-[var(--ui-border)] font-mono text-[var(--ui-text)]"
                              />
                            </label>
                          </div>

                          <div className="grid grid-cols-2 gap-2">
                            {(
                              [
                                ["visual", t("seriesWeightVisual")],
                                ["color", t("seriesWeightColor")],
                                ["time", t("seriesWeightTime")],
                                ["settings", t("seriesWeightSettings")],
                              ] as const
                            ).map(([k, lbl]) => (
                              <label key={k} className="space-y-0.5">
                                <div className="flex justify-between text-[var(--ui-text-muted)]">
                                  <span>{lbl}</span>
                                  <span className="font-mono tabular-nums">
                                    {Math.round(effWeights[k] * 100)}%
                                  </span>
                                </div>
                                <input
                                  type="range"
                                  min={0}
                                  max={1}
                                  step={0.05}
                                  value={effWeights[k]}
                                  onChange={(e) => updateWeight(k, Number(e.target.value))}
                                  className="w-full accent-teal-500 cursor-pointer"
                                />
                              </label>
                            ))}
                          </div>
                        </div>
                      )}
                    </div>
                  </>
                )}
              </div>
            );
          })()}

          {/* Default view mode (custom themed Dropdown!) */}
          <div className="space-y-1.5">
            <label className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
              {t("settingsDefaultViewMode")}
            </label>
            <Dropdown<ViewMode>
              value={defaultViewMode}
              onChange={setDefaultViewMode}
              options={[
                { value: "smartPair", label: t("viewModeSmartPairOption") },
                { value: "rawOnly", label: t("viewModeRawOnlyOption") },
                { value: "jpgOnly", label: t("viewModeJpgOnlyOption") },
                { value: "allSeparate", label: t("viewModeAllSeparateOption") },
              ]}
            />
          </div>

          {/* Include subfolders */}
          <label className="flex items-start gap-3 cursor-pointer">
            <input
              type="checkbox"
              checked={includeSubfolders}
              onChange={(e) => setIncludeSubfolders(e.target.checked)}
              className="mt-0.5 accent-emerald-500"
            />
            <div>
              <div className="text-xs font-medium text-[var(--ui-text)]">
                {t("settingsSubfoldersTitle")}
              </div>
              <div className="text-[11px] text-[var(--ui-text-muted)]">
                {t("settingsSubfoldersDesc")}
              </div>
            </div>
          </label>

          {/* RAW+JPG sidecar sync toggle */}
          <label className="flex items-start gap-3 cursor-pointer">
            <input
              type="checkbox"
              checked={syncJpgSidecar}
              onChange={(e) => setSyncJpgSidecar(e.target.checked)}
              className="mt-0.5 accent-emerald-500"
            />
            <div>
              <div className="text-xs font-medium text-[var(--ui-text)]">
                {t("settingsSyncJpgTitle")}
              </div>
              <div className="text-[11px] text-[var(--ui-text-muted)]">
                {t("settingsSyncJpgDesc")}
              </div>
            </div>
          </label>

          {/* Optional XMP dual-sync */}
          <label className="flex items-start gap-3 cursor-pointer">
            <input
              type="checkbox"
              checked={enableXmpSync}
              onChange={(e) => setEnableXmpSync(e.target.checked)}
              className="mt-0.5 accent-emerald-500"
            />
            <div>
              <div className="text-xs font-medium text-[var(--ui-text)]">{t("xmpSyncTitle")}</div>
              <div className="text-[11px] text-[var(--ui-text-muted)]">{t("xmpSyncDesc")}</div>
            </div>
          </label>

          {/* Auto-Advance */}
          <label className="flex items-start gap-3 cursor-pointer">
            <input
              type="checkbox"
              checked={autoAdvance}
              onChange={(e) => setAutoAdvance(e.target.checked)}
              className="mt-0.5 accent-emerald-500"
            />
            <div>
              <div className="text-xs font-medium text-[var(--ui-text)]">
                {t("settingsAutoAdvanceTitle")}
              </div>
              <div className="text-[11px] text-[var(--ui-text-muted)]">
                {t("settingsAutoAdvanceDesc")}
              </div>
            </div>
          </label>

          {/* Confirm before Trash */}
          <label className="flex items-start gap-3 cursor-pointer">
            <input
              type="checkbox"
              checked={confirmDelete}
              onChange={(e) => setConfirmDelete(e.target.checked)}
              className="mt-0.5 accent-emerald-500"
            />
            <div>
              <div className="text-xs font-medium text-[var(--ui-text)]">
                {t("settingsConfirmDeleteTitle")}
              </div>
              <div className="text-[11px] text-[var(--ui-text-muted)]">
                {t("settingsConfirmDeleteDesc")}
              </div>
            </div>
          </label>

          {/* Language (custom themed Dropdown!) */}
          <div className="space-y-1.5">
            <label className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
              {t("languageLabel")}
            </label>
            <Dropdown<string>
              value={language}
              onChange={setLanguage}
              options={[
                { value: "auto", label: t("languageAuto") },
                { value: "de", label: "Deutsch" },
                { value: "en", label: "English" },
              ]}
            />
          </div>
        </div>

        <div className="px-5 py-3.5 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex justify-end gap-2 shrink-0">
          <button
            type="button"
            onClick={() => setShowSettings(false)}
            className="px-3.5 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] cursor-pointer"
          >
            {t("cancel")}
          </button>
          <button
            type="button"
            disabled={saving}
            onClick={() => void handleSave()}
            className="px-4 py-1.5 rounded-lg text-xs font-medium bg-emerald-600 hover:bg-emerald-500 disabled:opacity-60 text-white cursor-pointer"
          >
            {t("save")}
          </button>
        </div>
      </div>
    </div>
  );
}
