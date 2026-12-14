import { useEffect, useId, useRef, useState } from "react";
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
import { ModalFrame } from "./ModalFrame";
import type {
  AppSettings,
  ImmichConfigStatus,
  ImmichConnectionInfo,
  SaveImmichConfigResponse,
  SeriesOverrides,
  SeriesWeights,
  ShootingProfile,
  UiTheme,
  ViewMode,
} from "../types/gallery";

export type SettingsFieldKey =
  | "rapidrawCommand"
  | "defaultViewMode"
  | "syncJpgSidecar"
  | "enableXmpSync"
  | "autoAdvance"
  | "confirmDelete"
  | "includeSubfolders"
  | "language"
  | "theme"
  | "seriesEnabled"
  | "shootingProfile"
  | "seriesOverrides"
  | "immichUrl"
  | "immichAllowInvalidCerts";

export interface SettingsFormDraft {
  rapidrawCmd: string;
  defaultViewMode: ViewMode;
  syncJpgSidecar: boolean;
  enableXmpSync: boolean;
  autoAdvance: boolean;
  confirmDelete: boolean;
  includeSubfolders: boolean;
  language: string;
  theme: UiTheme;
  seriesEnabled: boolean;
  shootingProfile: ShootingProfile;
  seriesOverrides: SeriesOverrides;
  immichUrl: string;
  immichAllowInvalidCerts: boolean;
}

export function buildSettingsDraft(
  settings: AppSettings,
  immichStatus: ImmichConfigStatus | null,
): SettingsFormDraft {
  return {
    rapidrawCmd: settings.rapidrawCommand ?? "",
    defaultViewMode: settings.defaultViewMode,
    syncJpgSidecar: settings.syncJpgSidecar,
    enableXmpSync: settings.enableXmpSync,
    autoAdvance: settings.autoAdvance,
    confirmDelete: settings.confirmDelete,
    includeSubfolders: settings.includeSubfolders,
    language: settings.language || "auto",
    theme: settings.theme === "light" ? "light" : "dark",
    seriesEnabled: settings.seriesEnabled ?? true,
    shootingProfile: settings.shootingProfile ?? "general",
    seriesOverrides: settings.seriesOverrides ?? {},
    immichUrl: immichStatus?.serverUrl ?? settings.immichUrl ?? "",
    immichAllowInvalidCerts:
      immichStatus?.allowInvalidCerts ?? settings.immichAllowInvalidCerts ?? false,
  };
}

export function hydrateSettingsDraftPreservingDirty(
  current: SettingsFormDraft,
  hydrated: SettingsFormDraft,
  dirtyFields: ReadonlySet<SettingsFieldKey>,
): SettingsFormDraft {
  return {
    rapidrawCmd: dirtyFields.has("rapidrawCommand") ? current.rapidrawCmd : hydrated.rapidrawCmd,
    defaultViewMode: dirtyFields.has("defaultViewMode")
      ? current.defaultViewMode
      : hydrated.defaultViewMode,
    syncJpgSidecar: dirtyFields.has("syncJpgSidecar")
      ? current.syncJpgSidecar
      : hydrated.syncJpgSidecar,
    enableXmpSync: dirtyFields.has("enableXmpSync")
      ? current.enableXmpSync
      : hydrated.enableXmpSync,
    autoAdvance: dirtyFields.has("autoAdvance") ? current.autoAdvance : hydrated.autoAdvance,
    confirmDelete: dirtyFields.has("confirmDelete")
      ? current.confirmDelete
      : hydrated.confirmDelete,
    includeSubfolders: dirtyFields.has("includeSubfolders")
      ? current.includeSubfolders
      : hydrated.includeSubfolders,
    language: dirtyFields.has("language") ? current.language : hydrated.language,
    theme: dirtyFields.has("theme") ? current.theme : hydrated.theme,
    seriesEnabled: dirtyFields.has("seriesEnabled")
      ? current.seriesEnabled
      : hydrated.seriesEnabled,
    shootingProfile: dirtyFields.has("shootingProfile")
      ? current.shootingProfile
      : hydrated.shootingProfile,
    seriesOverrides: dirtyFields.has("seriesOverrides")
      ? current.seriesOverrides
      : hydrated.seriesOverrides,
    immichUrl: dirtyFields.has("immichUrl") ? current.immichUrl : hydrated.immichUrl,
    immichAllowInvalidCerts: dirtyFields.has("immichAllowInvalidCerts")
      ? current.immichAllowInvalidCerts
      : hydrated.immichAllowInvalidCerts,
  };
}

/** Builds the general settings patch without Immich fields (which are mutated exclusively via `save_immich_config`, RS-049). */
export function buildGeneralSettingsPatch(draft: SettingsFormDraft): Partial<AppSettings> {
  return {
    rapidrawCommand: draft.rapidrawCmd.trim() || null,
    defaultViewMode: draft.defaultViewMode,
    syncJpgSidecar: draft.syncJpgSidecar,
    enableXmpSync: draft.enableXmpSync,
    autoAdvance: draft.autoAdvance,
    confirmDelete: draft.confirmDelete,
    includeSubfolders: draft.includeSubfolders,
    language: draft.language,
    theme: draft.theme,
    seriesEnabled: draft.seriesEnabled,
    shootingProfile: draft.shootingProfile,
    seriesOverrides: draft.seriesOverrides,
  };
}

/** Clamps numeric series override inputs strictly within [min, max], falling back when non-finite (RS-071). */
export function clampSeriesNumber(raw: string | number, min: number, max: number, fallback: number): number {
  const parsed = typeof raw === "number" ? raw : Number(raw);
  const candidate = Number.isFinite(parsed) && parsed !== 0 ? parsed : fallback;
  return Math.min(max, Math.max(min, candidate));
}

/** Returns true when the entered Immich URL uses plaintext `http://` on a non-loopback host (RS-081). */
export function isInsecureHttpUrl(rawUrl: string): boolean {
  const trimmed = rawUrl.trim();
  if (!trimmed.toLowerCase().startsWith("http://")) return false;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "http:") return false;
    const host = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, "");
    if (
      host === "localhost" ||
      host.endsWith(".localhost") ||
      host === "::1" ||
      host === "127.0.0.1" ||
      /^127\.\d+\.\d+\.\d+$/.test(host)
    ) {
      return false;
    }
    return true;
  } catch {
    return true;
  }
}

export function SettingsModal() {
  const t = useT();
  const idPrefix = useId();
  const headingId = `${idPrefix}-title`;
  const rrCmdId = `${idPrefix}-rr-cmd`;
  const immichUrlId = `${idPrefix}-immich-url`;
  const immichKeyId = `${idPrefix}-immich-key`;
  const seriesEnabledId = `${idPrefix}-series-enabled`;
  const seriesCutId = `${idPrefix}-series-cut`;
  const viewModeId = `${idPrefix}-view-mode`;
  const languageId = `${idPrefix}-language`;
  const initialized = useGalleryStore((s) => s.initialized);
  const settings = useGalleryStore((s) => s.settings);
  const rapidrawInfo = useGalleryStore((s) => s.rapidrawInfo);
  const immichStatus = useGalleryStore((s) => s.immichStatus);
  const setShowSettings = useGalleryStore((s) => s.setShowSettings);
  const saveSettings = useGalleryStore((s) => s.saveSettings);
  const refreshRapidRawDetection = useGalleryStore((s) => s.refreshRapidRawDetection);
  const refreshImmichStatus = useGalleryStore((s) => s.refreshImmichStatus);

  const presets = useSeriesStore((s) => s.presets);
  const loadPresets = useSeriesStore((s) => s.loadPresets);
  const clearSessionConfig = useSeriesStore((s) => s.clearSessionConfig);
  const startSeriesAnalysis = useSeriesStore((s) => s.startAnalysis);
  const resetSeries = useSeriesStore((s) => s.reset);

  const [draft, setDraft] = useState<SettingsFormDraft>(() =>
    buildSettingsDraft(settings, immichStatus),
  );
  const {
    rapidrawCmd,
    defaultViewMode,
    syncJpgSidecar,
    enableXmpSync,
    autoAdvance,
    confirmDelete,
    includeSubfolders,
    language,
    theme,
    seriesEnabled,
    shootingProfile,
    seriesOverrides,
    immichUrl,
    immichAllowInvalidCerts,
  } = draft;

  const [showSeriesAdvanced, setShowSeriesAdvanced] = useState(false);
  const [immichApiKey, setImmichApiKey] = useState("");
  const [immichTesting, setImmichTesting] = useState(false);
  const [immichTestOk, setImmichTestOk] = useState<ImmichConnectionInfo | null>(null);
  const [immichTestErr, setImmichTestErr] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const mountedRef = useRef(true);
  const dirtyRef = useRef<Set<SettingsFieldKey>>(new Set());
  const wasInitializedRef = useRef(initialized);
  const testConnSeqRef = useRef(0);
  const clearKeySeqRef = useRef(0);
  const saveSeqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    void refreshRapidRawDetection();
    void refreshImmichStatus();
    if (presets.length === 0) {
      void loadPresets();
    }
  }, [loadPresets, presets.length, refreshImmichStatus, refreshRapidRawDetection]);

  // Re-sync untouched fields once init() finishes loading persisted settings (RS-022)
  useEffect(() => {
    if (!wasInitializedRef.current && initialized) {
      wasInitializedRef.current = true;
      setDraft((prev) =>
        hydrateSettingsDraftPreservingDirty(
          prev,
          buildSettingsDraft(settings, immichStatus),
          dirtyRef.current,
        ),
      );
    } else if (initialized) {
      wasInitializedRef.current = true;
    }
  }, [initialized, settings, immichStatus]);

  useEffect(() => {
    if (!immichStatus) return;
    setDraft((prev) => ({
      ...prev,
      immichUrl: dirtyRef.current.has("immichUrl") ? prev.immichUrl : immichStatus.serverUrl,
      immichAllowInvalidCerts: dirtyRef.current.has("immichAllowInvalidCerts")
        ? prev.immichAllowInvalidCerts
        : immichStatus.allowInvalidCerts,
    }));
  }, [immichStatus]);

  const updateField = <K extends keyof SettingsFormDraft>(
    dirtyKey: SettingsFieldKey,
    draftKey: K,
    value: SettingsFormDraft[K],
  ) => {
    dirtyRef.current.add(dirtyKey);
    setDraft((prev) => ({ ...prev, [draftKey]: value }));
  };

  const updateSeriesOverrides = (updater: (prev: SeriesOverrides) => SeriesOverrides) => {
    dirtyRef.current.add("seriesOverrides");
    setDraft((prev) => ({ ...prev, seriesOverrides: updater(prev.seriesOverrides) }));
  };

  const invalidateImmichTest = () => {
    testConnSeqRef.current += 1;
    setImmichTesting(false);
    setImmichTestOk(null);
    setImmichTestErr(null);
  };

  const browseBinary = async () => {
    const picked = await open({
      directory: false,
      multiple: false,
      title: t("settingsRapidRawBrowseTitle"),
    });
    if (!mountedRef.current) return;
    if (typeof picked === "string") {
      updateField("rapidrawCommand", "rapidrawCmd", picked);
    }
  };

  const handleTestImmich = async () => {
    const seq = ++testConnSeqRef.current;
    setImmichTesting(true);
    setImmichTestOk(null);
    setImmichTestErr(null);
    try {
      const info = await invoke<ImmichConnectionInfo>("test_immich_connection", {
        serverUrl: immichUrl,
        apiKey: immichApiKey.trim() || null,
        allowInvalidCerts: immichAllowInvalidCerts,
      });
      if (!mountedRef.current || seq !== testConnSeqRef.current) return;
      setImmichTestOk(info);
    } catch (err) {
      if (!mountedRef.current || seq !== testConnSeqRef.current) return;
      setImmichTestErr(String(err));
    } finally {
      if (mountedRef.current && seq === testConnSeqRef.current) {
        setImmichTesting(false);
      }
    }
  };

  const handleClearImmichKey = async () => {
    invalidateImmichTest();
    const seq = ++clearKeySeqRef.current;
    try {
      await invoke<ImmichConfigStatus>("clear_immich_api_key");
      useGalleryStore.getState().cancelPendingImmichSession();
      void refreshImmichStatus();
      if (!mountedRef.current || seq !== clearKeySeqRef.current) return;
      setImmichApiKey("");
    } catch (err) {
      if (!mountedRef.current || seq !== clearKeySeqRef.current) return;
      setImmichTestErr(String(err));
    }
  };

  const handleSave = async () => {
    if (!initialized || saving) return;
    const seq = ++saveSeqRef.current;
    testConnSeqRef.current += 1;
    setSaving(true);
    setImmichTesting(false);
    setImmichTestErr(null);
    setSaveError(null);
    try {
      const savedImmich = await invoke<SaveImmichConfigResponse>("save_immich_config", {
        serverUrl: immichUrl,
        apiKey: immichApiKey.trim() || null,
        allowInvalidCerts: immichAllowInvalidCerts,
      });
      if (savedImmich.sessionReset) {
        useGalleryStore.getState().cancelPendingImmichSession();
      }
      await refreshImmichStatus();
      if (!mountedRef.current || seq !== saveSeqRef.current) return;

      const prevSeriesEnabled = useGalleryStore.getState().settings.seriesEnabled ?? true;
      const savedOk = await saveSettings(buildGeneralSettingsPatch(draft));
      if (!mountedRef.current || seq !== saveSeqRef.current) return;
      if (!savedOk) {
        const storeErr = useGalleryStore.getState().error;
        setSaveError(storeErr || "Failed to save settings.");
        return;
      }

      const latestState = useGalleryStore.getState();
      if (seriesEnabled) {
        clearSessionConfig(latestState.settings);
      }
      if (seriesEnabled && !prevSeriesEnabled && latestState.shots.length > 0) {
        const activeShot = latestState.shots.find((s) => s.id === latestState.activeId);
        void startSeriesAnalysis(activeShot?.primaryPath ?? null, latestState.viewMode, true);
      } else if (!seriesEnabled && prevSeriesEnabled) {
        resetSeries();
      }
      setShowSettings(false);
    } catch (err) {
      if (!mountedRef.current || seq !== saveSeqRef.current) return;
      const msg = String(err);
      setImmichTestErr(msg);
      setSaveError(msg);
    } finally {
      if (mountedRef.current && seq === saveSeqRef.current) {
        setSaving(false);
      }
    }
  };

  return (
    <ModalFrame
      labelledBy={headingId}
      onClose={saving ? undefined : () => setShowSettings(false)}
      disableEscape={saving}
      disableBackdropClose={saving}
      backdropClassName="fixed inset-0 z-50 bg-black/65 backdrop-blur-xs flex items-center justify-center p-4"
      className="w-full max-w-lg max-h-[90vh] flex flex-col rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
    >
      <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between shrink-0">
        <h2 id={headingId} className="font-semibold text-[var(--ui-text)]">{t("settings")}</h2>
        <button
          type="button"
          disabled={saving}
          aria-label={t("close")}
          title={t("close")}
          onClick={() => setShowSettings(false)}
          className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] disabled:opacity-40 cursor-pointer"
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
                onClick={() => updateField("theme", "theme", "dark")}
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
                onClick={() => updateField("theme", "theme", "light")}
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
            <label
              htmlFor={rrCmdId}
              className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]"
            >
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
                id={rrCmdId}
                type="text"
                value={rapidrawCmd}
                onChange={(e) => updateField("rapidrawCommand", "rapidrawCmd", e.target.value)}
                placeholder={t("settingsRapidRawPlaceholder")}
                className="flex-1 px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] placeholder:text-[var(--ui-text-subtle)] focus:outline-none focus:border-emerald-500 font-mono"
              />
              <button
                type="button"
                onClick={browseBinary}
                aria-label={t("settingsRapidRawBrowseTooltip")}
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
              <div className="flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
                <Cloud className="w-3.5 h-3.5 text-sky-400" />
                <span>{t("immichSectionTitle")}</span>
              </div>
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
              <label
                htmlFor={immichUrlId}
                className="block text-[11px] font-medium text-[var(--ui-text-muted)]"
              >
                {t("immichServerUrlLabel")}
              </label>
              <input
                id={immichUrlId}
                type="url"
                value={immichUrl}
                onChange={(e) => {
                  updateField("immichUrl", "immichUrl", e.target.value);
                  invalidateImmichTest();
                }}
                placeholder={t("immichServerUrlPlaceholder")}
                className="w-full px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] placeholder:text-[var(--ui-text-subtle)] focus:outline-none focus:border-emerald-500 font-mono"
              />
              {isInsecureHttpUrl(immichUrl) && (
                <div
                  role="alert"
                  className="flex items-start gap-2 px-3 py-2 rounded-lg text-xs border bg-amber-500/10 border-amber-500/40 text-amber-500"
                >
                  <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
                  <span className="leading-relaxed">{t("immichInsecureHttpWarning")}</span>
                </div>
              )}
            </div>

            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <label
                  htmlFor={immichKeyId}
                  className="block text-[11px] font-medium text-[var(--ui-text-muted)]"
                >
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
                  id={immichKeyId}
                  type="password"
                  value={immichApiKey}
                  onChange={(e) => {
                    setImmichApiKey(e.target.value);
                    invalidateImmichTest();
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
                    aria-label={t("immichClearKeyTooltip")}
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
                  updateField(
                    "immichAllowInvalidCerts",
                    "immichAllowInvalidCerts",
                    e.target.checked,
                  );
                  invalidateImmichTest();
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
              <div
                role="status"
                className="flex items-center gap-2 px-3 py-2 rounded-lg text-xs border bg-emerald-500/10 border-emerald-500/40 text-emerald-500"
              >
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
              <div
                role="alert"
                className="flex items-start gap-2 px-3 py-2 rounded-lg text-xs border bg-rose-500/10 border-rose-500/40 text-rose-400"
              >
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
              updateSeriesOverrides((o) => ({ ...o, weights: norm }));
            };

            return (
              <div className="space-y-3 p-3.5 rounded-xl bg-[var(--ui-input)]/50 border border-[var(--ui-border)]">
                <div className="flex items-center justify-between gap-2">
                  <label
                    htmlFor={seriesEnabledId}
                    className="flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)] cursor-pointer"
                  >
                    <Layers className="w-3.5 h-3.5 text-teal-400" />
                    <span>{t("seriesMenuTitle")}</span>
                    {hasOverrides && (
                      <span className="px-1.5 py-0.2 rounded-full bg-teal-500/15 text-teal-400 text-[10px] font-medium normal-case">
                        {t("seriesCustomizedBadge")}
                      </span>
                    )}
                  </label>
                  <input
                    id={seriesEnabledId}
                    type="checkbox"
                    aria-label={t("seriesToggleEnabled")}
                    checked={seriesEnabled}
                    onChange={(e) => updateField("seriesEnabled", "seriesEnabled", e.target.checked)}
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
                              updateField("shootingProfile", "shootingProfile", p.id);
                              updateField("seriesOverrides", "seriesOverrides", {});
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
                        <label htmlFor={seriesCutId} className="text-[var(--ui-text-muted)]">
                          {t("seriesSensitivity")}
                        </label>
                        <span className="font-mono tabular-nums text-[var(--ui-text)]">
                          {effCut.toFixed(2)}
                        </span>
                      </div>
                      <input
                        id={seriesCutId}
                        type="range"
                        min={0.05}
                        max={0.85}
                        step={0.01}
                        value={effCut}
                        onChange={(e) =>
                          updateSeriesOverrides((o) => ({ ...o, cut: Number(e.target.value) }))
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
                            updateSeriesOverrides((o) => ({ ...o, detectHdr: e.target.checked }))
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
                            updateSeriesOverrides((o) => ({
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
                          aria-expanded={showSeriesAdvanced}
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
                            onClick={() => updateField("seriesOverrides", "seriesOverrides", {})}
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
                                  updateSeriesOverrides((o) => ({
                                    ...o,
                                    maxGapS: clampSeriesNumber(e.target.value, 1, 3600, 10),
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
                                  updateSeriesOverrides((o) => ({
                                    ...o,
                                    patience: clampSeriesNumber(e.target.value, 1, 10, 2),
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
                                  updateSeriesOverrides((o) => ({
                                    ...o,
                                    maxShift: clampSeriesNumber(e.target.value, 2, 50, 25) / 100,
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
            <label
              htmlFor={viewModeId}
              className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]"
            >
              {t("settingsDefaultViewMode")}
            </label>
            <Dropdown<ViewMode>
              id={viewModeId}
              value={defaultViewMode}
              onChange={(val) => updateField("defaultViewMode", "defaultViewMode", val)}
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
              onChange={(e) =>
                updateField("includeSubfolders", "includeSubfolders", e.target.checked)
              }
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
              onChange={(e) => updateField("syncJpgSidecar", "syncJpgSidecar", e.target.checked)}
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
              onChange={(e) => updateField("enableXmpSync", "enableXmpSync", e.target.checked)}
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
              onChange={(e) => updateField("autoAdvance", "autoAdvance", e.target.checked)}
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
              onChange={(e) => updateField("confirmDelete", "confirmDelete", e.target.checked)}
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
            <label
              htmlFor={languageId}
              className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]"
            >
              {t("languageLabel")}
            </label>
            <Dropdown<string>
              id={languageId}
              value={language}
              onChange={(val) => updateField("language", "language", val)}
              options={[
                { value: "auto", label: t("languageAuto") },
                { value: "de", label: "Deutsch" },
                { value: "en", label: "English" },
              ]}
            />
          </div>

          {saveError && (
            <div
              role="alert"
              className="flex items-start gap-2 px-3 py-2 rounded-lg text-xs border bg-rose-500/10 border-rose-500/40 text-rose-400"
            >
              <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
              <span className="break-words">{saveError}</span>
            </div>
          )}
        </div>

        <div className="px-5 py-3.5 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex justify-end gap-2 shrink-0">
          <button
            type="button"
            disabled={saving}
            onClick={() => setShowSettings(false)}
            className="px-3.5 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] disabled:opacity-40 cursor-pointer"
          >
            {t("cancel")}
          </button>
          <button
            type="button"
            disabled={!initialized || saving}
            onClick={() => void handleSave()}
            className="px-4 py-1.5 rounded-lg text-xs font-medium bg-emerald-600 hover:bg-emerald-500 disabled:opacity-60 text-white cursor-pointer disabled:cursor-default"
          >
            {t("save")}
          </button>
        </div>
    </ModalFrame>
  );
}
