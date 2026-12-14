import { useCallback, useEffect, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { listen } from "@tauri-apps/api/event";
import { AlertCircle, Eye, Loader2, X } from "lucide-react";
import { useGalleryStore } from "./store/useGalleryStore";
import { useKeyboardNav } from "./hooks/useKeyboardNav";
import { useT } from "./i18n";
import {
  parentDir,
  pathsEqual,
  type SeriesClustersEvent,
  type SeriesUpdatedEvent,
  type SidecarChangedEvent,
} from "./types/gallery";
import type { ImmichMetadataBatchEvent } from "./store/types";
import { useSeriesStore } from "./store/useSeriesStore";
import { TopBar } from "./components/TopBar";
import { EmptyState } from "./components/EmptyState";
import { LoupeView } from "./components/LoupeView";
import { Filmstrip } from "./components/Filmstrip";
import { GridView } from "./components/GridView";
import { CompareView } from "./components/CompareView";
import { InfoOverlay } from "./components/InfoOverlay";
import { SettingsModal } from "./components/SettingsModal";
import { ShortcutHelp } from "./components/ShortcutHelp";
import { BatchExportModal } from "./components/BatchExportModal";
import { DeleteConfirmModal } from "./components/DeleteConfirmModal";
import { ImmichBrowserModal } from "./components/ImmichBrowserModal";
import { ImmichAlbumModal } from "./components/ImmichAlbumModal";
import { ShootingProfileModal } from "./components/ShootingProfileModal";
import { SetRejectConfirmModal } from "./components/SetRejectConfirmModal";

export default function App() {
  const t = useT();
  const sourceMode = useGalleryStore((s) => s.sourceMode);
  const folderPath = useGalleryStore((s) => s.folderPath);
  const loading = useGalleryStore((s) => s.loading);
  const error = useGalleryStore((s) => s.error);
  const toast = useGalleryStore((s) => s.toast);
  const layout = useGalleryStore((s) => s.layout);
  const lightsOut = useGalleryStore((s) => s.lightsOut);
  const showFilmstrip = useGalleryStore((s) => s.showFilmstrip);
  const showInfo = useGalleryStore((s) => s.showInfo);
  const showSettings = useGalleryStore((s) => s.showSettings);
  const showHelp = useGalleryStore((s) => s.showHelp);
  const showBatch = useGalleryStore((s) => s.showBatch);
  const showImmichBrowser = useGalleryStore((s) => s.showImmichBrowser);
  const pendingDeleteShots = useGalleryStore((s) => s.pendingDeleteShots);
  const pendingSetReject = useSeriesStore((s) => s.pendingSetReject);
  const initialized = useGalleryStore((s) => s.initialized);
  const shootingProfileAsked = useGalleryStore((s) => s.settings.shootingProfileAsked ?? true);

  const init = useGalleryStore((s) => s.init);
  const openFolder = useGalleryStore((s) => s.openFolder);
  const refreshFolderSilently = useGalleryStore((s) => s.refreshFolderSilently);
  const applyExternalSidecar = useGalleryStore((s) => s.applyExternalSidecar);
  const applyImmichMetadataBatch = useGalleryStore((s) => s.applyImmichMetadataBatch);
  const toggleLightsOut = useGalleryStore((s) => s.toggleLightsOut);
  const clearError = useGalleryStore((s) => s.clearError);
  const applySeriesClusters = useSeriesStore((s) => s.applyClustersEvent);
  const applySeriesUpdated = useSeriesStore((s) => s.applyUpdatedEvent);

  const hasSource = Boolean(folderPath || sourceMode === "immich");
  const hasOpenModal =
    showSettings ||
    showHelp ||
    showImmichBrowser ||
    showBatch ||
    (initialized && !shootingProfileAsked) ||
    pendingDeleteShots.length > 0 ||
    pendingSetReject !== null;

  const [isDragging, setIsDragging] = useState(false);

  useEffect(() => {
    void init();
  }, [init]);

  // Live sync when RapidRAW or external tools modify .rrdata or folder contents
  useEffect(() => {
    let disposed = false;
    let unlistenSidecar: (() => void) | null = null;
    let unlistenFolder: (() => void) | null = null;
    let unlistenImmichMeta: (() => void) | null = null;
    let unlistenSeriesClusters: (() => void) | null = null;
    let unlistenSeriesUpdated: (() => void) | null = null;
    let folderTimer: number | null = null;

    listen<SidecarChangedEvent>("sidecar-changed", (event) => {
      applyExternalSidecar(event.payload.imagePath, event.payload.summary);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlistenSidecar = fn;
      })
      .catch(() => {});

    listen<string>("folder-changed", (event) => {
      if (folderTimer !== null) window.clearTimeout(folderTimer);
      folderTimer = window.setTimeout(() => {
        const state = useGalleryStore.getState();
        const current = state.folderPath;
        if (
          !state.loading &&
          state.sourceMode === "local" &&
          current &&
          pathsEqual(current, event.payload)
        ) {
          void refreshFolderSilently(current);
        }
      }, 450);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlistenFolder = fn;
      })
      .catch(() => {});

    listen<ImmichMetadataBatchEvent>("immich-metadata-batch", (event) => {
      applyImmichMetadataBatch(
        event.payload.generation,
        event.payload.updates,
        event.payload.done,
        event.payload.failedCount,
      );
    })
      .then((fn) => {
        if (disposed) fn();
        else unlistenImmichMeta = fn;
      })
      .catch(() => {});

    listen<SeriesClustersEvent>("series-clusters", (event) => {
      applySeriesClusters(event.payload);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlistenSeriesClusters = fn;
      })
      .catch(() => {});

    listen<SeriesUpdatedEvent>("series-updated", (event) => {
      applySeriesUpdated(event.payload);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlistenSeriesUpdated = fn;
      })
      .catch(() => {});

    return () => {
      disposed = true;
      if (folderTimer !== null) window.clearTimeout(folderTimer);
      if (unlistenSidecar) unlistenSidecar();
      if (unlistenFolder) unlistenFolder();
      if (unlistenImmichMeta) unlistenImmichMeta();
      if (unlistenSeriesClusters) unlistenSeriesClusters();
      if (unlistenSeriesUpdated) unlistenSeriesUpdated();
    };
  }, [
    applyExternalSidecar,
    applyImmichMetadataBatch,
    applySeriesClusters,
    applySeriesUpdated,
    refreshFolderSilently,
  ]);

  // Native Tauri drag-and-drop for folders
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    getCurrentWebview()
      .onDragDropEvent((event) => {
        if (event.payload.type === "over") {
          setIsDragging(true);
        } else if (event.payload.type === "drop") {
          setIsDragging(false);
          const first = event.payload.paths[0];
          if (first) {
            void openFolder(first);
          }
        } else {
          setIsDragging(false);
        }
      })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {
        // Ignore outside Tauri runtime
      });

    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [openFolder]);

  const handleOpenFolder = useCallback(async () => {
    const state = useGalleryStore.getState();
    const lastFolder = state.folderPath ?? state.settings.recentFolders[0]?.path;
    const defaultPath = parentDir(lastFolder);
    const selected = await open({
      directory: true,
      multiple: false,
      defaultPath,
      title: t("openPhotoFolderDialog"),
    });
    if (typeof selected === "string") {
      await openFolder(selected);
    }
  }, [openFolder, t]);

  useKeyboardNav({ onOpenFolder: handleOpenFolder });

  return (
    <div className="h-screen w-screen flex flex-col bg-[#121214] text-[var(--ui-text)] overflow-hidden relative">
      <div
        className="flex-1 min-h-0 flex flex-col overflow-hidden"
        inert={hasOpenModal || undefined}
        aria-hidden={hasOpenModal || undefined}
      >
        {!lightsOut && <TopBar onOpenFolder={handleOpenFolder} />}

        {lightsOut && hasSource && (
          <button
            type="button"
            onClick={toggleLightsOut}
            title={t("showBarsTitle")}
            className="fixed top-3 left-1/2 -translate-x-1/2 z-40 flex items-center gap-1.5 px-3 py-1 rounded-full bg-zinc-900/75 hover:bg-zinc-800 border border-zinc-700/70 text-[11px] text-zinc-300 opacity-30 hover:opacity-100 transition-opacity cursor-pointer"
          >
            <Eye className="w-3.5 h-3.5" />
            <span>{t("showBars")}</span>
          </button>
        )}

        {error && (
          <div
            role="alert"
            aria-live="assertive"
            className="px-4 py-2 bg-rose-950/80 border-b border-rose-800/70 text-rose-200 text-xs flex items-center justify-between gap-2"
          >
            <div className="flex items-center gap-2 min-w-0">
              <AlertCircle className="w-4 h-4 shrink-0 text-rose-400" />
              <span className="truncate">{error}</span>
            </div>
            <button
              type="button"
              aria-label={t("close")}
              title={t("close")}
              onClick={clearError}
              className="p-0.5 hover:text-white cursor-pointer"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          </div>
        )}

        {loading ? (
          <div
            role="status"
            aria-live="polite"
            className="flex-1 flex flex-col items-center justify-center gap-3 text-zinc-400 text-sm"
          >
            <Loader2 className="w-6 h-6 animate-spin text-emerald-400" />
            <span>{sourceMode === "immich" ? t("immichLoading") : t("scanning")}</span>
          </div>
        ) : !hasSource ? (
          <EmptyState isDragging={isDragging} onOpenFolder={handleOpenFolder} />
        ) : (
          <div className="flex-1 min-h-0 flex overflow-hidden">
            <div className="flex-1 min-w-0 flex flex-col overflow-hidden">
              {layout === "loupe" && <LoupeView />}
              {layout === "grid" && <GridView />}
              {layout === "compare" && <CompareView />}

              {layout !== "grid" && showFilmstrip && !lightsOut && <Filmstrip />}
            </div>

            {showInfo && !lightsOut && <InfoOverlay />}
          </div>
        )}

        {/* Subtle status toast */}
        {toast && (
          <div
            role="status"
            aria-live="polite"
            className="fixed bottom-5 right-5 z-40 px-3.5 py-2 rounded-lg bg-zinc-900/95 border border-zinc-700 text-xs text-zinc-100 shadow-2xl pointer-events-none"
          >
            {toast}
          </div>
        )}
      </div>

      {showSettings && <SettingsModal />}
      {showHelp && <ShortcutHelp />}
      {showImmichBrowser && <ImmichBrowserModal />}
      {showBatch && (sourceMode === "immich" ? <ImmichAlbumModal /> : <BatchExportModal />)}
      {initialized && !shootingProfileAsked && <ShootingProfileModal />}
      <SetRejectConfirmModal />
      <DeleteConfirmModal />
    </div>
  );
}
