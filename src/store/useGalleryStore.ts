import { useMemo } from "react";
import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import { applyDomLanguage, translate } from "../i18n";
import {
  pathsEqual,
  type AppSettings,
  type ImmichConfigStatus,
  type ImmichMetadataUpdate,
  type ImmichSourceFilter,
  type LayoutMode,
  type RapidRawDetection,
  type RecentFolder,
  type Shot,
  type SidecarSummary,
  type SortBy,
  type StatusFilter,
  type ViewMode,
} from "../types/gallery";
import { createCullingActions } from "./cullingActions";
import {
  applyDomTheme,
  filterShots,
  getVisibleFromState,
  pickCompareSecond,
  schedulePositionSave,
  schedulePrefetch,
} from "./galleryHelpers";
import { findNextSeriesUnitShotId, useSeriesStore } from "./useSeriesStore";
import type { GalleryState, OpenImmichResponse, ScanFolderResponse } from "./types";

export { applyDomTheme, filterShots, getVisibleFromState } from "./galleryHelpers";

/** Shared memoized hook returning the currently visible (filtered) shots across all views. */
export function useVisibleShots(): Shot[] {
  const shots = useGalleryStore((s) => s.shots);
  const statusFilter = useGalleryStore((s) => s.statusFilter);
  const minRating = useGalleryStore((s) => s.minRating);
  const colorFilter = useGalleryStore((s) => s.colorFilter);
  const editedOnly = useGalleryStore((s) => s.editedOnly);
  const seriesFilter = useGalleryStore((s) => s.seriesFilter);
  const byId = useSeriesStore((s) => s.byId);
  const byPath = useSeriesStore((s) => s.byPath);
  const dismissedIds = useSeriesStore((s) => s.dismissedIds);
  return useMemo(
    () =>
      getVisibleFromState(
        { shots, statusFilter, minRating, colorFilter, editedOnly, seriesFilter },
        seriesFilter !== "all" ? { byId, byPath, dismissedIds } : undefined,
      ),
    [shots, statusFilter, minRating, colorFilter, editedOnly, seriesFilter, byId, byPath, dismissedIds],
  );
}

let toastTimer: ReturnType<typeof setTimeout> | null = null;
let openFolderSeq = 0;
let immichMutatedPaths = new Set<string>();

export const useGalleryStore = create<GalleryState>((set, get) => {
  const persistPosition = (folderPath: string | null, shots: Shot[], activeId: string | null) => {
    if (get().sourceMode !== "local") return;
    schedulePositionSave(folderPath, shots, activeId, (recentFolders) => {
      set((s) => ({ settings: { ...s.settings, recentFolders } }));
    });
  };

  const applyFilterPatch = (
    patch: Partial<
      Pick<GalleryState, "statusFilter" | "minRating" | "colorFilter" | "editedOnly" | "seriesFilter">
    >,
    prefetch = true,
  ) => {
    set({ ...patch, zoomed: false });
    const state = get();
    const visible = getVisibleFromState(state);
    const nextActive = visible.some((s) => s.id === state.activeId)
      ? state.activeId
      : (visible[0]?.id ?? null);
    set({ activeId: nextActive, selectedIds: nextActive ? [nextActive] : [] });
    if (prefetch) {
      schedulePrefetch(visible, nextActive);
    }
  };

  return {
    sourceMode: "local",
    folderPath: null,
    immichSource: null,
    immichSourceLabel: null,
    immichAlbumId: null,
    immichGeneration: 0,
    immichSyncingMetadata: false,
    shots: [],
    loading: false,
    error: null,
    toast: null,

    viewMode: "smartPair",
    sortBy: "nameAsc",
    statusFilter: "all",
    minRating: 0,
    colorFilter: null,
    editedOnly: false,
    seriesFilter: "all",
    layout: "loupe",
    zoomed: false,
    lightsOut: false,
    showClipping: false,
    showFocusPeaking: false,

    activeId: null,
    selectedIds: [],
    compareSecondId: null,

    showFilmstrip: true,
    showInfo: false,
    showSettings: false,
    showHelp: false,
    showBatch: false,
    showImmichBrowser: false,
    pendingDeleteShots: [],

    settings: {
      rapidrawCommand: null,
      defaultViewMode: "smartPair",
      syncJpgSidecar: false,
      enableXmpSync: false,
      autoAdvance: false,
      confirmDelete: true,
      includeSubfolders: false,
      language: "auto",
      theme: "dark",
      recentFolders: [],
      immichUrl: null,
      immichAllowInvalidCerts: false,
      seriesEnabled: true,
      shootingProfile: "general",
      seriesOverrides: {},
      filmstripStackMode: "collapsed",
      shootingProfileAsked: true,
    },
    rapidrawInfo: null,
    immichStatus: null,

    undoStack: [],
    redoStack: [],

    ...createCullingActions(set, get),

    init: async () => {
      try {
        const [settings, rapidrawInfo, immichStatus, initialFolder] = await Promise.all([
          invoke<AppSettings>("get_settings"),
          invoke<RapidRawDetection>("check_rapidraw"),
          invoke<ImmichConfigStatus>("get_immich_status"),
          invoke<string | null>("get_initial_folder"),
        ]);
        applyDomTheme(settings.theme);
        applyDomLanguage(settings.language);
        set({
          settings,
          viewMode: settings.defaultViewMode,
          rapidrawInfo,
          immichStatus,
        });
        void useSeriesStore.getState().loadPresets();
        if (initialFolder) {
          await get().openFolder(initialFolder);
        }
      } catch (err) {
        set({ error: String(err) });
      }
    },

    openFolder: async (folderPath: string) => {
      const seq = ++openFolderSeq;
      const { viewMode, sortBy, settings } = get();
      set({ loading: true, error: null, zoomed: false });
      try {
        const { folderPath: canonPath, shots } = await invoke<ScanFolderResponse>("scan_folder", {
          folderPath,
          viewMode,
          sortBy,
          recursive: settings.includeSubfolders,
          clearCache: true,
        });
        if (seq !== openFolderSeq) return;

        const prevEntry = settings.recentFolders.find(
          (r) => pathsEqual(r.path, canonPath) || pathsEqual(r.path, folderPath),
        );
        const resumed = prevEntry?.lastStem
          ? shots.find((s) => s.stem.toLowerCase() === prevEntry.lastStem!.toLowerCase())
          : undefined;

        const activeShot = resumed ?? shots[0] ?? null;
        const activeId = activeShot?.id ?? null;

        set({
          sourceMode: "local",
          folderPath: canonPath,
          immichSource: null,
          immichSourceLabel: null,
          immichAlbumId: null,
          immichSyncingMetadata: false,
          shots,
          activeId,
          selectedIds: activeId ? [activeId] : [],
          compareSecondId: pickCompareSecond(shots, activeId),
          statusFilter: "all",
          minRating: 0,
          colorFilter: null,
          editedOnly: false,
          loading: false,
          undoStack: [],
          redoStack: [],
        });
        schedulePrefetch(shots, activeId);
        if (settings.seriesEnabled ?? true) {
          void useSeriesStore
            .getState()
            .startAnalysis(activeShot?.primaryPath ?? null, viewMode, true);
        } else {
          useSeriesStore.getState().reset();
        }

        void invoke<RecentFolder[]>("record_folder_position", {
          folderPath: canonPath,
          lastStem: activeShot?.stem ?? null,
        })
          .then((recentFolders) => {
            set((s) => ({ settings: { ...s.settings, recentFolders } }));
          })
          .catch(() => {});
      } catch (err) {
        if (seq !== openFolderSeq) return;
        set({ loading: false, error: String(err) });
      }
    },

    openImmichSource: async (filter: ImmichSourceFilter, clearCache = true) => {
      const seq = ++openFolderSeq;
      const { viewMode, sortBy } = get();
      // Keep the current local folder or Immich view intact until the new source loads cleanly
      set({ loading: true, error: null, zoomed: false });
      try {
        const res = await invoke<OpenImmichResponse>("open_immich_source", {
          filter,
          viewMode,
          sortBy,
          clearCache,
        });
        if (seq !== openFolderSeq) return;

        immichMutatedPaths = new Set<string>();
        const activeId = res.shots[0]?.id ?? null;
        set({
          sourceMode: "immich",
          folderPath: null,
          immichSource: filter,
          immichSourceLabel: res.sourceLabel,
          immichAlbumId: res.albumId,
          immichGeneration: res.generation,
          immichSyncingMetadata: res.totalMetadataTargets > 0,
          shots: res.shots,
          activeId,
          selectedIds: activeId ? [activeId] : [],
          compareSecondId: pickCompareSecond(res.shots, activeId),
          statusFilter: "all",
          minRating: 0,
          colorFilter: null,
          editedOnly: false,
          loading: false,
          undoStack: [],
          redoStack: [],
        });
        schedulePrefetch(res.shots, activeId);
        if (get().settings.seriesEnabled ?? true) {
          const activePrimary = res.shots[0]?.primaryPath ?? null;
          void useSeriesStore.getState().startAnalysis(activePrimary, viewMode, true);
        } else {
          useSeriesStore.getState().reset();
        }
      } catch (err) {
        if (seq !== openFolderSeq) return;
        set({ loading: false, error: String(err) });
      }
    },

    refreshImmichSource: async () => {
      const { sourceMode, immichSource } = get();
      if (sourceMode !== "immich" || !immichSource) return;
      await get().openImmichSource(immichSource, false);
    },

    closeImmichSession: () => {
      immichMutatedPaths = new Set<string>();
      useSeriesStore.getState().reset();
      set({
        sourceMode: "local",
        folderPath: null,
        immichSource: null,
        immichSourceLabel: null,
        immichAlbumId: null,
        immichGeneration: 0,
        immichSyncingMetadata: false,
        shots: [],
        activeId: null,
        selectedIds: [],
        compareSecondId: null,
        undoStack: [],
        redoStack: [],
      });
    },

    markImmichPathsMutated: (paths: string[]) => {
      for (const p of paths) {
        immichMutatedPaths.add(p);
      }
    },

    applyImmichMetadataBatch: (
      generation: number,
      updates: ImmichMetadataUpdate[],
      done: boolean,
    ) => {
      const cur = get();
      if (cur.sourceMode !== "immich" || cur.immichGeneration !== generation) return;
      const fresh = updates.filter((u) => !immichMutatedPaths.has(u.path));
      if (fresh.length === 0) {
        if (done) {
          set({ immichSyncingMetadata: false });
          void useSeriesStore.getState().refreshConfirmed();
        }
        return;
      }
      const byPath = new Map(fresh.map((u) => [u.path, u.summary]));
      set((s) => ({
        immichSyncingMetadata: done ? false : s.immichSyncingMetadata,
        shots: s.shots.map((shot) => {
          const hit = byPath.get(shot.primaryPath);
          if (!hit) return shot;
          return {
            ...shot,
            flag: hit.flag,
            rating: hit.rating,
            colorLabel: hit.colorLabel,
            hasEdits: hit.hasEdits,
          };
        }),
      }));
      if (done) {
        void useSeriesStore.getState().refreshConfirmed();
      }
    },

    removeShotsLocally: (shotIds: string[]) => {
      const idSet = new Set(shotIds);
      const cur = get();
      const visibleBefore = getVisibleFromState(cur);
      const activeIdxBefore = visibleBefore.findIndex((s) => s.id === cur.activeId);
      const remainingShots = cur.shots.filter((s) => !idSet.has(s.id));
      const remainingVisible = filterShots(
        remainingShots,
        cur.statusFilter,
        cur.minRating,
        cur.colorFilter,
        cur.editedOnly,
      );
      const nextIdx =
        remainingVisible.length === 0
          ? -1
          : Math.min(Math.max(0, activeIdxBefore), remainingVisible.length - 1);
      const nextActive = nextIdx >= 0 ? remainingVisible[nextIdx].id : null;
      set({
        shots: remainingShots,
        activeId: nextActive,
        selectedIds: nextActive ? [nextActive] : [],
        compareSecondId: pickCompareSecond(remainingVisible, nextActive),
        zoomed: false,
      });
      schedulePrefetch(remainingVisible, nextActive);
    },

    refreshFolderSilently: async (folderPath: string) => {
      const seq = ++openFolderSeq;
      const { viewMode, sortBy, settings, activeId } = get();
      try {
        const { shots } = await invoke<ScanFolderResponse>("scan_folder", {
          folderPath,
          viewMode,
          sortBy,
          recursive: settings.includeSubfolders,
          clearCache: false,
        });
        if (seq !== openFolderSeq) return;

        const cur = get();
        const visible = filterShots(
          shots,
          cur.statusFilter,
          cur.minRating,
          cur.colorFilter,
          cur.editedOnly,
        );
        const keepActive = visible.some((s) => s.id === activeId)
          ? activeId
          : (visible[0]?.id ?? null);

        set({
          shots,
          activeId: keepActive,
          selectedIds: keepActive ? [keepActive] : [],
        });
        if (cur.settings.seriesEnabled ?? true) {
          const activePrimary = shots.find((s) => s.id === keepActive)?.primaryPath ?? null;
          void useSeriesStore.getState().startAnalysis(activePrimary, viewMode);
        }
      } catch {
        // Ignore transient watcher refresh errors
      }
    },

    setViewMode: async (viewMode: ViewMode) => {
      const { sourceMode, folderPath, sortBy, activeId, shots: prevShots } = get();
      set({ viewMode, zoomed: false });
      if (!folderPath && sourceMode !== "immich") return;

      const prevStem = prevShots.find((s) => s.id === activeId)?.stem.toLowerCase();
      try {
        const shots = await invoke<Shot[]>("project_shots", { viewMode, sortBy });
        const state = get();
        const visible = filterShots(
          shots,
          state.statusFilter,
          state.minRating,
          state.colorFilter,
          state.editedOnly,
        );
        const matched = prevStem ? visible.find((s) => s.stem.toLowerCase() === prevStem) : undefined;
        const nextActive = matched?.id ?? visible[0]?.id ?? null;

        set({
          shots,
          activeId: nextActive,
          selectedIds: nextActive ? [nextActive] : [],
          compareSecondId: pickCompareSecond(visible, nextActive),
        });
        schedulePrefetch(visible, nextActive);
        if (state.settings.seriesEnabled ?? true) {
          const activePrimary = shots.find((s) => s.id === nextActive)?.primaryPath ?? null;
          void useSeriesStore.getState().startAnalysis(activePrimary, viewMode);
        }
      } catch (err) {
        set({ error: String(err) });
      }
    },

    setSortBy: async (sortBy: SortBy) => {
      const { sourceMode, folderPath, viewMode, activeId } = get();
      set({ sortBy });
      if (!folderPath && sourceMode !== "immich") return;
      try {
        const shots = await invoke<Shot[]>("project_shots", { viewMode, sortBy });
        const state = get();
        const visible = filterShots(
          shots,
          state.statusFilter,
          state.minRating,
          state.colorFilter,
          state.editedOnly,
        );
        const keepActive = visible.some((s) => s.id === activeId)
          ? activeId
          : (visible[0]?.id ?? null);
        set({ shots, activeId: keepActive, selectedIds: keepActive ? [keepActive] : [] });
        schedulePrefetch(visible, keepActive);
      } catch (err) {
        set({ error: String(err) });
      }
    },

    setStatusFilter: (statusFilter) => applyFilterPatch({ statusFilter }),
    setMinRating: (minRating) => applyFilterPatch({ minRating }),
    setColorFilter: (colorFilter) => applyFilterPatch({ colorFilter }),
    setEditedOnly: (editedOnly) => applyFilterPatch({ editedOnly }),
    setSeriesFilter: (seriesFilter) => applyFilterPatch({ seriesFilter }),
    resetAdvancedFilters: () =>
      applyFilterPatch(
        {
          minRating: 0,
          colorFilter: null,
          editedOnly: false,
          seriesFilter: "all",
          statusFilter: "all",
        },
        false,
      ),

    togglePickFilter: () => {
      const next: StatusFilter = get().statusFilter === "picked" ? "all" : "picked";
      get().setStatusFilter(next);
      get().showToast(translate(next === "picked" ? "toastFilterPicked" : "toastFilterAll"));
    },

    setLayout: (layout: LayoutMode) => {
      const state = get();
      const visible = getVisibleFromState(state);
      let compareSecondId = state.compareSecondId;
      if (layout === "compare" && (!compareSecondId || compareSecondId === state.activeId)) {
        const idx = visible.findIndex((s) => s.id === state.activeId);
        const neighbor = visible[idx + 1] ?? visible[idx - 1] ?? null;
        compareSecondId = neighbor?.id ?? null;
      }
      set({ layout, zoomed: false, compareSecondId });
    },

    setZoomed: (zoomed: boolean) => set({ zoomed }),
    toggleZoom: () => set((s) => ({ zoomed: !s.zoomed })),
    toggleLightsOut: () => {
      const next = !get().lightsOut;
      set({ lightsOut: next });
      get().showToast(translate(next ? "toastLightsOutOn" : "toastLightsOutOff"));
    },
    toggleClipping: () => {
      const next = !get().showClipping;
      set({ showClipping: next });
      get().showToast(translate(next ? "toastClippingOn" : "toastClippingOff"));
    },
    toggleFocusPeaking: () => {
      const next = !get().showFocusPeaking;
      set({ showFocusPeaking: next });
      get().showToast(translate(next ? "toastPeakingOn" : "toastPeakingOff"));
    },
    toggleFullscreen: async () => {
      try {
        await invoke<boolean>("toggle_fullscreen");
      } catch {
        // Ignore outside Tauri
      }
    },

    setActiveId: (id: string | null, mode = "single") => {
      const state = get();
      const visible = getVisibleFromState(state);

      if (!id) {
        set({ activeId: null, selectedIds: [], zoomed: false });
        return;
      }

      let selectedIds = [id];
      if (mode === "toggle") {
        if (state.selectedIds.includes(id)) {
          selectedIds = state.selectedIds.filter((x) => x !== id);
          if (selectedIds.length === 0) selectedIds = [id];
        } else {
          selectedIds = [...state.selectedIds, id];
        }
      } else if (mode === "range" && state.activeId) {
        const a = visible.findIndex((s) => s.id === state.activeId);
        const b = visible.findIndex((s) => s.id === id);
        if (a >= 0 && b >= 0) {
          const [start, end] = a < b ? [a, b] : [b, a];
          selectedIds = visible.slice(start, end + 1).map((s) => s.id);
        }
      }

      set({ activeId: id, selectedIds, zoomed: false });
      schedulePrefetch(visible, id);
      persistPosition(state.folderPath, state.shots, id);
    },

    setCompareSecondId: (compareSecondId: string | null) => set({ compareSecondId }),

    stepActive: (delta: number) => {
      const state = get();
      const visible = getVisibleFromState(state);
      if (visible.length === 0) return;

      const currentIdx = visible.findIndex((s) => s.id === state.activeId);
      const nextIdx =
        currentIdx < 0
          ? 0
          : Math.max(0, Math.min(visible.length - 1, currentIdx + delta));
      const nextId = visible[nextIdx].id;

      set({ activeId: nextId, selectedIds: [nextId], zoomed: false });
      schedulePrefetch(visible, nextId);
      persistPosition(state.folderPath, state.shots, nextId);
    },

    stepPicked: (delta: number) => {
      const state = get();
      const visible = getVisibleFromState(state);
      if (visible.length === 0) return;

      const currentIdx = Math.max(0, visible.findIndex((s) => s.id === state.activeId));
      const step = delta >= 0 ? 1 : -1;
      for (let i = currentIdx + step; i >= 0 && i < visible.length; i += step) {
        if (visible[i].flag === "pick") {
          const nextId = visible[i].id;
          set({ activeId: nextId, selectedIds: [nextId], zoomed: false });
          schedulePrefetch(visible, nextId);
          persistPosition(state.folderPath, state.shots, nextId);
          return;
        }
      }
      get().showToast(translate(step > 0 ? "toastNoNextPicked" : "toastNoPrevPicked"));
    },

    stepSeriesUnit: (delta: -1 | 1) => {
      const state = get();
      if (!(state.settings.seriesEnabled ?? true)) return;
      const visible = getVisibleFromState(state);
      if (visible.length === 0) return;
      const ss = useSeriesStore.getState();
      const nextId = findNextSeriesUnitShotId(
        visible,
        state.activeId,
        ss.byId,
        ss.byPath,
        ss.dismissedIds,
        delta,
      );
      if (!nextId) return;
      set({ activeId: nextId, selectedIds: [nextId], zoomed: false });
      schedulePrefetch(visible, nextId);
      persistPosition(state.folderPath, state.shots, nextId);
    },

    toggleFilmstrip: () => set((s) => ({ showFilmstrip: !s.showFilmstrip })),
    toggleInfo: () => set((s) => ({ showInfo: !s.showInfo })),
    setShowSettings: (showSettings: boolean) => set({ showSettings }),
    setShowHelp: (showHelp: boolean) => set({ showHelp }),
    setShowBatch: (showBatch: boolean) => set({ showBatch }),
    setShowImmichBrowser: (showImmichBrowser: boolean) => set({ showImmichBrowser }),

    applyExternalSidecar: (imagePath: string, summary: SidecarSummary) => {
      set((s) => ({
        shots: s.shots.map((shot) => {
          if (!pathsEqual(shot.primaryPath, imagePath)) return shot;
          return {
            ...shot,
            flag: summary.flag,
            rating: summary.rating,
            colorLabel: summary.colorLabel,
            hasEdits: summary.hasEdits,
          };
        }),
      }));
      if (summary.seriesTags) {
        void useSeriesStore.getState().refreshConfirmed();
      }
    },

    saveSettings: async (patch: Partial<AppSettings>) => {
      const prevSubfolders = get().settings.includeSubfolders;
      const merged: AppSettings = { ...get().settings, ...patch };
      applyDomTheme(merged.theme);
      applyDomLanguage(merged.language);
      try {
        const saved = await invoke<AppSettings>("update_settings", { settings: merged });
        const rapidrawInfo = await invoke<RapidRawDetection>("check_rapidraw");
        applyDomTheme(saved.theme);
        applyDomLanguage(saved.language);
        set({ settings: saved, rapidrawInfo });
        const { sourceMode, folderPath: curFolder } = get();
        if (sourceMode === "local" && curFolder && saved.includeSubfolders !== prevSubfolders) {
          await get().openFolder(curFolder);
        }
      } catch (err) {
        set({ error: String(err) });
      }
    },

    toggleSubfolders: async () => {
      const next = !get().settings.includeSubfolders;
      await get().saveSettings({ includeSubfolders: next });
      get().showToast(translate(next ? "toastSubfoldersOn" : "toastSubfoldersOff"));
    },

    refreshRapidRawDetection: async () => {
      try {
        const rapidrawInfo = await invoke<RapidRawDetection>("check_rapidraw");
        set({ rapidrawInfo });
      } catch (err) {
        set({ error: String(err) });
      }
    },

    refreshImmichStatus: async () => {
      try {
        const immichStatus = await invoke<ImmichConfigStatus>("get_immich_status");
        set({ immichStatus });
      } catch (err) {
        set({ error: String(err) });
      }
    },

    openInRapidRaw: async (mode: "current" | "folder") => {
      const { sourceMode, folderPath, shots, activeId } = get();
      if (sourceMode === "immich") {
        try {
          await invoke("open_in_rapidraw", { targetPath: null });
          get().showToast(translate("immichToastOpenRapidRaw"));
        } catch (err) {
          set({ error: String(err) });
        }
        return;
      }
      const activeShot = shots.find((s) => s.id === activeId);
      const targetPath = mode === "current" && activeShot ? activeShot.primaryPath : folderPath;
      if (!targetPath) return;

      try {
        await invoke("open_in_rapidraw", { targetPath });
        get().showToast(
          mode === "current" && activeShot
            ? `${translate("toastOpenRapidRawPrefix")} ${activeShot.displayName} ${translate("toastOpenRapidRawSuffix")}`
            : translate("toastOpenFolderRapidRaw"),
        );
      } catch (err) {
        set({ error: String(err) });
      }
    },

    showToast: (msg: string) => {
      if (toastTimer !== null) globalThis.clearTimeout(toastTimer);
      set({ toast: msg });
      toastTimer = globalThis.setTimeout(() => {
        set({ toast: null });
        toastTimer = null;
      }, 2200);
    },

    clearError: () => set({ error: null }),
  };
});
