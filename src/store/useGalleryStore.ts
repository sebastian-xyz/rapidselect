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
import { createCullingActions, flushSidecarQueue, resetSidecarQueue } from "./cullingActions";
import {
  applyDomTheme,
  getVisibleFromState,
  mergePairSummaries,
  pickCompareSecond,
  reconcileSelectionToVisible,
  reconcileShotsAfterAlbumRemoval,
  schedulePositionSave,
  schedulePrefetch,
} from "./galleryHelpers";
import { findNextSeriesUnitShotId, useSeriesStore } from "./useSeriesStore";
import type {
  GalleryState,
  ImmichMetadataBatchEvent,
  OpenImmichResponse,
  ScanFolderResponse,
} from "./types";

export { applyDomTheme, filterShots, getVisibleFromState } from "./galleryHelpers";

/** Resolves the shot to resume in a reopened folder, preferring exact `lastShotId` over `lastStem` (RS-071). */
export function resolveResumedShot(
  shots: Shot[],
  entry: Pick<RecentFolder, "lastStem" | "lastShotId"> | undefined,
): Shot | undefined {
  if (!entry) return undefined;
  if (entry.lastShotId) {
    const byId = shots.find((s) => s.id === entry.lastShotId);
    if (byId) return byId;
  }
  if (entry.lastStem) {
    const target = entry.lastStem.toLowerCase();
    return shots.find((s) => s.stem.toLowerCase() === target);
  }
  return undefined;
}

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
let silentRefreshSeq = 0;
let projectionSeq = 0;
let projectionInFlight = 0;
let committedViewMode: ViewMode = "smartPair";
let committedSortBy: SortBy = "nameAsc";
let immichStatusSeq = 0;
let rapidrawDetectSeq = 0;
let initPromise: Promise<void> | null = null;
let immichMutatedPaths = new Set<string>();
const pendingImmichMetadataBatches = new Map<number, ImmichMetadataBatchEvent[]>();
let lastClosedImmichGeneration = 0;
let settingsSaveChain: Promise<unknown> = Promise.resolve();

function enqueueSettingsSave<T>(task: () => Promise<T>): Promise<T> {
  const next = settingsSaveChain.then(task, task);
  settingsSaveChain = next.catch(() => {});
  return next;
}

/** Maintains the RS-026 compare invariant: null when <=1 visible shots, otherwise a distinct visible shot. */
function normalizeCompareSecondId(
  visible: Shot[],
  activeId: string | null,
  currentCompareSecondId: string | null,
): string | null {
  if (visible.length <= 1 || !activeId) return null;
  if (
    currentCompareSecondId !== null &&
    currentCompareSecondId !== activeId &&
    visible.some((s) => s.id === currentCompareSecondId)
  ) {
    return currentCompareSecondId;
  }
  return pickCompareSecond(visible, activeId);
}

function isSameProjectionSource(
  cur: GalleryState,
  startSourceMode: "local" | "immich",
  startFolder: string | null,
  startImmichGen: number,
  startSourceGen: number | null,
): boolean {
  if (cur.sourceMode !== startSourceMode || cur.sourceGeneration !== startSourceGen) {
    return false;
  }
  if (startSourceMode === "local") {
    return Boolean(startFolder && cur.folderPath && pathsEqual(cur.folderPath, startFolder));
  }
  return cur.immichGeneration === startImmichGen;
}

export function mergeRecentFoldersLastShotIds(
  incoming: RecentFolder[],
  previous: RecentFolder[],
  fallbackPath?: string,
  fallbackShotId?: string | null,
): RecentFolder[] {
  return incoming.map((rf) => {
    if (rf.lastShotId) return rf;
    if (fallbackPath && pathsEqual(rf.path, fallbackPath) && fallbackShotId) {
      return { ...rf, lastShotId: fallbackShotId };
    }
    const prev = previous.find((p) => pathsEqual(p.path, rf.path));
    return prev?.lastShotId ? { ...rf, lastShotId: prev.lastShotId } : rf;
  });
}

export const useGalleryStore = create<GalleryState>((set, get) => {
  const persistPosition = (folderPath: string | null, shots: Shot[], activeId: string | null) => {
    if (get().sourceMode !== "local") return;
    if (folderPath && activeId) {
      const activeStem = shots.find((sh) => sh.id === activeId)?.stem ?? null;
      set((s) => ({
        settings: {
          ...s.settings,
          recentFolders: s.settings.recentFolders.map((rf) =>
            pathsEqual(rf.path, folderPath)
              ? { ...rf, lastShotId: activeId, lastStem: activeStem ?? rf.lastStem }
              : rf,
          ),
        },
      }));
    }
    schedulePositionSave(folderPath, shots, activeId, (recentFolders) => {
      set((s) => ({
        settings: {
          ...s.settings,
          recentFolders: mergeRecentFoldersLastShotIds(recentFolders, s.settings.recentFolders),
        },
      }));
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
    const nextCompare = normalizeCompareSecondId(visible, nextActive, state.compareSecondId);
    set({
      activeId: nextActive,
      selectedIds: nextActive ? [nextActive] : [],
      compareSecondId: nextCompare,
    });
    if (prefetch) {
      schedulePrefetch(visible, nextActive);
    }
  };

  return {
    initialized: false,
    sourceMode: "local",
    folderPath: null,
    immichSource: null,
    immichSourceLabel: null,
    immichAlbumId: null,
    immichGeneration: 0,
    sourceGeneration: null,
    immichSyncingMetadata: false,
    shots: [],
    loading: false,
    deleting: false,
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
    pendingDeleteExtraMembers: [],
    pendingDeleteResolvedPaths: [],
    pendingDeleteGeneration: null,
    pendingDeleteOpId: null,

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
      const run = (async () => {
        const rrSeq = ++rapidrawDetectSeq;
        const imSeq = ++immichStatusSeq;
        try {
          const [settings, rapidrawInfo, immichStatus, initialFolder] = await Promise.all([
            invoke<AppSettings>("get_settings"),
            invoke<RapidRawDetection>("check_rapidraw"),
            invoke<ImmichConfigStatus>("get_immich_status"),
            invoke<string | null>("get_initial_folder"),
          ]);
          applyDomTheme(settings.theme);
          applyDomLanguage(settings.language);
          committedViewMode = settings.defaultViewMode;
          committedSortBy = get().sortBy;
          set((s) => ({
            initialized: true,
            settings,
            viewMode: settings.defaultViewMode,
            rapidrawInfo: rrSeq === rapidrawDetectSeq ? rapidrawInfo : s.rapidrawInfo,
            immichStatus: imSeq === immichStatusSeq ? immichStatus : s.immichStatus,
          }));
          void useSeriesStore.getState().loadPresets();
          if (initialFolder) {
            await get().openFolder(initialFolder);
          }
        } catch (err) {
          set({ initialized: true, error: String(err) });
        } finally {
          if (!get().initialized) {
            set({ initialized: true });
          }
        }
      })();
      initPromise = run;
      try {
        await run;
      } finally {
        if (initPromise === run) {
          initPromise = null;
        }
      }
    },

    openFolder: async (folderPath: string) => {
      const seq = ++openFolderSeq;
      ++silentRefreshSeq;
      ++projectionSeq;
      const start = get();
      if (!start.loading && projectionInFlight === 0) {
        committedViewMode = start.viewMode;
        committedSortBy = start.sortBy;
      }
      const { viewMode: reqViewMode, sortBy: reqSortBy, settings } = start;
      useSeriesStore.getState().setPendingSetReject(null);
      set({
        loading: true,
        error: null,
        zoomed: false,
        pendingDeleteShots: [],
        pendingDeleteExtraMembers: [],
        pendingDeleteResolvedPaths: [],
        pendingDeleteGeneration: null,
        pendingDeleteOpId: null,
      });
      try {
        const {
          folderPath: canonPath,
          shots,
          sourceGeneration,
          warnings,
        } = await invoke<ScanFolderResponse>("scan_folder", {
          folderPath,
          viewMode: reqViewMode,
          sortBy: reqSortBy,
          recursive: settings.includeSubfolders,
          clearCache: true,
        });
        if (seq !== openFolderSeq) return;

        // RS-020: Re-project BEFORE committing `shots` or clearing `loading: false` if the user
        // changed `viewMode` or `sortBy` while `scan_folder` was in flight, so stale-mode shots
        // are never unlocked for culling/delete and series analysis is never skipped.
        let finalShots = shots;
        let finalViewMode = reqViewMode;
        let finalSortBy = reqSortBy;
        let projError: string | null = null;
        while (get().viewMode !== finalViewMode || get().sortBy !== finalSortBy) {
          const targetViewMode = get().viewMode;
          const targetSortBy = get().sortBy;
          try {
            const projArgs: Record<string, unknown> = {
              viewMode: targetViewMode,
              sortBy: targetSortBy,
            };
            if (sourceGeneration !== undefined && sourceGeneration !== null) {
              projArgs.expectedSourceGeneration = sourceGeneration;
            }
            const projected = await invoke<Shot[]>("project_shots", projArgs);
            if (seq !== openFolderSeq) return;
            finalShots = projected;
            finalViewMode = targetViewMode;
            finalSortBy = targetSortBy;
            projError = null;
          } catch (err) {
            if (seq !== openFolderSeq) return;
            projError = String(err);
            break;
          }
        }

        const liveSettings = get().settings;
        const prevEntry = liveSettings.recentFolders.find(
          (r) => pathsEqual(r.path, canonPath) || pathsEqual(r.path, folderPath),
        );
        const resumed = resolveResumedShot(finalShots, prevEntry);

        const activeShot = resumed ?? finalShots[0] ?? null;
        const activeId = activeShot?.id ?? null;

        committedViewMode = finalViewMode;
        committedSortBy = finalSortBy;
        pendingImmichMetadataBatches.clear();
        resetSidecarQueue();
        set({
          sourceMode: "local",
          folderPath: canonPath,
          sourceGeneration: sourceGeneration ?? null,
          immichSource: null,
          immichSourceLabel: null,
          immichAlbumId: null,
          immichSyncingMetadata: false,
          shots: finalShots,
          viewMode: finalViewMode,
          sortBy: finalSortBy,
          activeId,
          selectedIds: activeId ? [activeId] : [],
          compareSecondId: pickCompareSecond(finalShots, activeId),
          statusFilter: "all",
          minRating: 0,
          colorFilter: null,
          editedOnly: false,
          seriesFilter: "all",
          loading: false,
          error: projError,
          undoStack: [],
          redoStack: [],
        });

        if (warnings && warnings.length > 0) {
          const warningSummary =
            warnings.length === 1
              ? warnings[0]
              : `${warnings[0]} (+${warnings.length - 1} more)`;
          get().showToast(warningSummary);
        }

        schedulePrefetch(finalShots, activeId);
        if (get().settings.seriesEnabled ?? true) {
          void useSeriesStore
            .getState()
            .startAnalysis(activeShot?.primaryPath ?? null, finalViewMode, true);
        } else {
          useSeriesStore.getState().reset();
        }

        void invoke<RecentFolder[]>("record_folder_position", {
          folderPath: canonPath,
          lastStem: activeShot?.stem ?? null,
        })
          .then((recentFolders) => {
            set((s) => ({
              settings: {
                ...s.settings,
                recentFolders: mergeRecentFoldersLastShotIds(
                  recentFolders,
                  s.settings.recentFolders,
                  canonPath,
                  activeShot?.id ?? null,
                ),
              },
            }));
          })
          .catch(() => {});
      } catch (err) {
        if (seq !== openFolderSeq) return;
        set({
          loading: false,
          viewMode: committedViewMode,
          sortBy: committedSortBy,
          error: String(err),
        });
      }
    },

    openImmichSource: async (filter: ImmichSourceFilter, clearCache = true) => {
      const seq = ++openFolderSeq;
      ++silentRefreshSeq;
      ++projectionSeq;
      const start = get();
      if (!start.loading && projectionInFlight === 0) {
        committedViewMode = start.viewMode;
        committedSortBy = start.sortBy;
      }
      const { viewMode: reqViewMode, sortBy: reqSortBy } = start;
      useSeriesStore.getState().setPendingSetReject(null);
      // Keep the current local folder or Immich view intact until the new source loads cleanly
      set({
        loading: true,
        error: null,
        zoomed: false,
        pendingDeleteShots: [],
        pendingDeleteExtraMembers: [],
        pendingDeleteResolvedPaths: [],
        pendingDeleteGeneration: null,
        pendingDeleteOpId: null,
      });
      try {
        const res = await invoke<OpenImmichResponse>("open_immich_source", {
          filter,
          viewMode: reqViewMode,
          sortBy: reqSortBy,
          clearCache,
        });
        if (seq !== openFolderSeq) return;

        // RS-020: Re-project while still `loading: true` if user switched viewMode/sortBy mid-open
        let finalShots = res.shots;
        let finalViewMode = reqViewMode;
        let finalSortBy = reqSortBy;
        let projError: string | null = null;
        while (get().viewMode !== finalViewMode || get().sortBy !== finalSortBy) {
          const targetViewMode = get().viewMode;
          const targetSortBy = get().sortBy;
          try {
            const projArgs: Record<string, unknown> = {
              viewMode: targetViewMode,
              sortBy: targetSortBy,
            };
            if (res.sourceGeneration !== undefined && res.sourceGeneration !== null) {
              projArgs.expectedSourceGeneration = res.sourceGeneration;
            }
            const projected = await invoke<Shot[]>("project_shots", projArgs);
            if (seq !== openFolderSeq) return;
            finalShots = projected;
            finalViewMode = targetViewMode;
            finalSortBy = targetSortBy;
            projError = null;
          } catch (err) {
            if (seq !== openFolderSeq) return;
            projError = String(err);
            break;
          }
        }

        immichMutatedPaths = new Set<string>();
        resetSidecarQueue();
        const activeId = finalShots[0]?.id ?? null;
        committedViewMode = finalViewMode;
        committedSortBy = finalSortBy;
        set({
          sourceMode: "immich",
          folderPath: null,
          sourceGeneration: res.sourceGeneration ?? null,
          immichSource: filter,
          immichSourceLabel: res.sourceLabel,
          immichAlbumId: res.albumId,
          immichGeneration: res.generation,
          immichSyncingMetadata: res.totalMetadataTargets > 0,
          shots: finalShots,
          viewMode: finalViewMode,
          sortBy: finalSortBy,
          activeId,
          selectedIds: activeId ? [activeId] : [],
          compareSecondId: pickCompareSecond(finalShots, activeId),
          statusFilter: "all",
          minRating: 0,
          colorFilter: null,
          editedOnly: false,
          seriesFilter: "all",
          loading: false,
          error: projError,
          undoStack: [],
          redoStack: [],
        });

        // RS-029: Prune obsolete generations and replay any early metadata batches buffered
        // while `open_immich_source` was awaiting its IPC response.
        for (const gen of pendingImmichMetadataBatches.keys()) {
          if (gen < res.generation) {
            pendingImmichMetadataBatches.delete(gen);
          }
        }
        const bufferedBatches = pendingImmichMetadataBatches.get(res.generation);
        if (bufferedBatches) {
          pendingImmichMetadataBatches.delete(res.generation);
          for (const batch of bufferedBatches) {
            get().applyImmichMetadataBatch(
              batch.generation,
              batch.updates,
              batch.done,
              batch.failedCount,
            );
          }
        }

        schedulePrefetch(finalShots, activeId);
        if (get().settings.seriesEnabled ?? true) {
          const activePrimary =
            finalShots.find((s) => s.id === activeId)?.primaryPath ?? null;
          void useSeriesStore.getState().startAnalysis(activePrimary, finalViewMode, true);
        } else {
          useSeriesStore.getState().reset();
        }
      } catch (err) {
        if (seq !== openFolderSeq) return;
        set({
          loading: false,
          viewMode: committedViewMode,
          sortBy: committedSortBy,
          error: String(err),
        });
      }
    },

    refreshImmichSource: async () => {
      const { sourceMode, immichSource } = get();
      if (sourceMode !== "immich" || !immichSource) return;
      await get().openImmichSource(immichSource, true);
    },

    closeImmichSession: () => {
      ++openFolderSeq;
      ++silentRefreshSeq;
      ++projectionSeq;
      lastClosedImmichGeneration = Math.max(lastClosedImmichGeneration, get().immichGeneration);
      immichMutatedPaths = new Set<string>();
      pendingImmichMetadataBatches.clear();
      resetSidecarQueue();
      useSeriesStore.getState().setPendingSetReject(null);
      useSeriesStore.getState().reset();
      set({
        loading: false,
        deleting: false,
        sourceMode: "local",
        folderPath: null,
        sourceGeneration: null,
        immichSource: null,
        immichSourceLabel: null,
        immichAlbumId: null,
        immichGeneration: 0,
        immichSyncingMetadata: false,
        shots: [],
        activeId: null,
        selectedIds: [],
        compareSecondId: null,
        seriesFilter: "all",
        pendingDeleteShots: [],
        pendingDeleteExtraMembers: [],
        pendingDeleteResolvedPaths: [],
        pendingDeleteGeneration: null,
        pendingDeleteOpId: null,
        undoStack: [],
        redoStack: [],
      });
    },

    cancelPendingImmichSession: () => {
      const cur = get();
      if (cur.sourceMode === "immich") {
        cur.closeImmichSession();
      } else {
        // Fence any in-flight `openImmichSource` started from a local view without clobbering the local folder (RS-002)
        ++openFolderSeq;
        ++silentRefreshSeq;
        pendingImmichMetadataBatches.clear();
        if (cur.loading) {
          set({ loading: false });
        }
      }
    },

    markImmichPathsMutated: (paths: string[]) => {
      return paths.map((p) => {
        const newlyAdded = !immichMutatedPaths.has(p);
        immichMutatedPaths.add(p);
        return newlyAdded;
      });
    },

    unmarkImmichPathsMutated: (paths: string[]) => {
      for (const p of paths) {
        immichMutatedPaths.delete(p);
      }
    },

    applyImmichMetadataBatch: (
      generation: number,
      updates: ImmichMetadataUpdate[],
      done: boolean,
      failedCount = 0,
    ) => {
      const cur = get();
      if (cur.sourceMode !== "immich" || cur.immichGeneration !== generation) {
        // RS-029: Buffer early metadata batches for an `openImmichSource` call still awaiting
        // its IPC response; discard stale events from older or closed generations.
        const minGeneration = Math.max(cur.immichGeneration, lastClosedImmichGeneration);
        if (generation > minGeneration) {
          for (const gen of pendingImmichMetadataBatches.keys()) {
            if (gen <= minGeneration) {
              pendingImmichMetadataBatches.delete(gen);
            }
          }
          const list = pendingImmichMetadataBatches.get(generation) ?? [];
          list.push({ generation, updates, done, failedCount });
          pendingImmichMetadataBatches.set(generation, list);
        }
        return;
      }

      const fresh = updates.filter((u) => !immichMutatedPaths.has(u.path));
      const failureError =
        done && failedCount > 0
          ? `Immich metadata sync incomplete: ${failedCount} asset(s) failed to load.`
          : null;

      if (fresh.length === 0) {
        if (done) {
          set((s) => ({
            immichSyncingMetadata: false,
            error: failureError ?? s.error,
          }));
          void useSeriesStore.getState().refreshConfirmed();
        }
        return;
      }
      const byPath = new Map(fresh.map((u) => [u.path, u.summary]));
      const visibleBefore = getVisibleFromState(cur);
      const activeIdxBefore = visibleBefore.findIndex((s) => s.id === cur.activeId);
      const nextShots = cur.shots.map((shot) => {
        const rawHit = byPath.get(shot.primaryPath);
        const jpgHit = shot.jpgFile ? byPath.get(shot.jpgFile.path) : undefined;
        if (!rawHit && !jpgHit) return shot;

        if (shot.isPair && shot.jpgFile) {
          const bothAbsent = shot.rawSummary == null && shot.jpgSummary == null;
          const fallbackRaw: SidecarSummary = {
            flag: shot.flag,
            rating: shot.rating,
            colorLabel: shot.colorLabel,
            hasEdits: shot.hasEdits,
          };
          const nextRaw = rawHit ?? (bothAbsent ? fallbackRaw : (shot.rawSummary ?? null));
          const nextJpg = jpgHit ?? (shot.jpgSummary ?? null);
          const merged = mergePairSummaries(nextRaw, nextJpg);
          return {
            ...shot,
            flag: merged.flag,
            rating: merged.rating,
            colorLabel: merged.colorLabel,
            hasEdits: merged.hasEdits,
            rawSummary: nextRaw,
            jpgSummary: nextJpg,
          };
        }

        const hit = rawHit ?? jpgHit!;
        return {
          ...shot,
          flag: hit.flag,
          rating: hit.rating,
          colorLabel: hit.colorLabel,
          hasEdits: hit.hasEdits,
          ...(shot.rawFile ? { rawSummary: hit } : {}),
          ...(shot.jpgFile ? { jpgSummary: hit } : {}),
        };
      });
      const visibleAfter = getVisibleFromState({ ...cur, shots: nextShots });
      const reconciled = reconcileSelectionToVisible(
        visibleAfter,
        cur.activeId,
        cur.selectedIds,
        Math.max(0, activeIdxBefore),
      );
      set((s) => ({
        immichSyncingMetadata: done ? false : s.immichSyncingMetadata,
        shots: nextShots,
        ...reconciled,
        ...(failureError ? { error: failureError } : {}),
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
      const remainingVisible = getVisibleFromState({ ...cur, shots: remainingShots });
      const remainingVisibleIds = new Set(remainingVisible.map((shot) => shot.id));
      const nextIdx =
        remainingVisible.length === 0
          ? -1
          : Math.min(Math.max(0, activeIdxBefore), remainingVisible.length - 1);
      const activeStillVisible =
        cur.activeId !== null && remainingVisibleIds.has(cur.activeId);
      const nextActive = activeStillVisible
        ? cur.activeId
        : nextIdx >= 0
          ? remainingVisible[nextIdx].id
          : null;
      const remainingSelection = cur.selectedIds.filter((id) =>
        remainingVisibleIds.has(id),
      );
      set({
        shots: remainingShots,
        activeId: nextActive,
        selectedIds:
          remainingSelection.length > 0
            ? remainingSelection
            : nextActive
              ? [nextActive]
              : [],
        compareSecondId: pickCompareSecond(remainingVisible, nextActive),
        zoomed: false,
      });
      schedulePrefetch(remainingVisible, nextActive);
    },

    applyImmichAlbumRemovals: (succeededPaths: string[]) => {
      if (succeededPaths.length === 0) return;
      const cur = get();
      const visibleBefore = getVisibleFromState(cur);
      const activeIdxBefore = visibleBefore.findIndex((s) => s.id === cur.activeId);
      const { shots: nextShots, idReplacements, removedIds } = reconcileShotsAfterAlbumRemoval(
        cur.shots,
        succeededPaths,
      );
      if (idReplacements.size === 0 && removedIds.size === 0) return;

      const remapId = (id: string | null): string | null =>
        id !== null ? (idReplacements.get(id) ?? id) : null;
      const mappedActiveId = remapId(cur.activeId);
      const mappedSelectedIds = Array.from(
        new Set(cur.selectedIds.map((id) => idReplacements.get(id) ?? id)),
      );
      const mappedCompareSecondId = remapId(cur.compareSecondId);

      const nextVisible = getVisibleFromState({ ...cur, shots: nextShots });
      const reconciled = reconcileSelectionToVisible(
        nextVisible,
        mappedActiveId,
        mappedSelectedIds,
        Math.max(0, activeIdxBefore),
      );
      const nextCompareSecondId = normalizeCompareSecondId(
        nextVisible,
        reconciled.activeId,
        mappedCompareSecondId,
      );
      set({
        shots: nextShots,
        activeId: reconciled.activeId,
        selectedIds: reconciled.selectedIds,
        compareSecondId: nextCompareSecondId,
        zoomed: false,
      });
      schedulePrefetch(nextVisible, reconciled.activeId);
    },

    refreshFolderSilently: async (folderPath: string) => {
      const start = get();
      if (
        start.loading ||
        start.sourceMode !== "local" ||
        !start.folderPath ||
        !pathsEqual(start.folderPath, folderPath)
      ) {
        return;
      }
      const seq = ++silentRefreshSeq;
      const expectedGen = start.sourceGeneration;
      const startFolder = start.folderPath;
      const startViewMode = start.viewMode;
      const startSortBy = start.sortBy;
      const startSettings = start.settings;
      try {
        const { shots, sourceGeneration } = await invoke<ScanFolderResponse>("scan_folder", {
          folderPath,
          viewMode: startViewMode,
          sortBy: startSortBy,
          recursive: startSettings.includeSubfolders,
          clearCache: false,
          isSilentRefresh: true,
        });
        const cur = get();
        if (
          seq !== silentRefreshSeq ||
          cur.loading ||
          cur.sourceMode !== "local" ||
          !cur.folderPath ||
          !pathsEqual(cur.folderPath, startFolder) ||
          cur.sourceGeneration !== expectedGen
        ) {
          return;
        }

        const nextGen = sourceGeneration ?? cur.sourceGeneration;
        let finalShots = shots;
        let finalViewMode = startViewMode;
        let finalSortBy = startSortBy;

        // RS-019/RS-020: If viewMode or sortBy changed while silent refresh was in flight,
        // re-project BEFORE touching `shots` so we never install wrong-mode shots or break live `activeId`.
        if (cur.viewMode !== startViewMode || cur.sortBy !== startSortBy) {
          const liveViewMode = cur.viewMode;
          const liveSortBy = cur.sortBy;
          const projArgs: Record<string, unknown> = {
            viewMode: liveViewMode,
            sortBy: liveSortBy,
          };
          if (nextGen !== null) projArgs.expectedSourceGeneration = nextGen;
          finalShots = await invoke<Shot[]>("project_shots", projArgs);
          finalViewMode = liveViewMode;
          finalSortBy = liveSortBy;
          const afterProj = get();
          if (
            seq !== silentRefreshSeq ||
            afterProj.loading ||
            afterProj.sourceMode !== "local" ||
            !afterProj.folderPath ||
            !pathsEqual(afterProj.folderPath, startFolder) ||
            afterProj.sourceGeneration !== expectedGen ||
            afterProj.viewMode !== liveViewMode ||
            afterProj.sortBy !== liveSortBy
          ) {
            return;
          }
        }

        const liveState = get();
        const visible = getVisibleFromState({ ...liveState, shots: finalShots });
        // Preserve LIVE activeId/selectedIds so navigation during silent refresh never jumps backwards (RS-019)
        const reconciled = reconcileSelectionToVisible(visible, liveState.activeId, liveState.selectedIds);
        const nextCompare = normalizeCompareSecondId(
          visible,
          reconciled.activeId,
          liveState.compareSecondId,
        );

        committedViewMode = finalViewMode;
        committedSortBy = finalSortBy;
        set({
          shots: finalShots,
          sourceGeneration: nextGen,
          activeId: reconciled.activeId,
          selectedIds: reconciled.selectedIds,
          compareSecondId: nextCompare,
        });

        const latest = get();
        if (
          seq === silentRefreshSeq &&
          !latest.loading &&
          latest.sourceMode === "local" &&
          latest.folderPath &&
          pathsEqual(latest.folderPath, startFolder) &&
          (latest.settings.seriesEnabled ?? true)
        ) {
          const activePrimary =
            latest.shots.find((s) => s.id === latest.activeId)?.primaryPath ?? null;
          void useSeriesStore.getState().startAnalysis(activePrimary, latest.viewMode);
        }
      } catch {
        // Ignore transient watcher refresh / projection errors without installing wrong-mode shots
      }
    },

    setViewMode: async (viewMode: ViewMode) => {
      const start = get();
      if (!start.loading && projectionInFlight === 0) {
        committedViewMode = start.viewMode;
        committedSortBy = start.sortBy;
      }
      const startSourceMode = start.sourceMode;
      const startFolder = start.folderPath;
      const startImmichGen = start.immichGeneration;
      const startSourceGen = start.sourceGeneration;
      const startLoading = start.loading;
      const reqSortBy = start.sortBy;
      const prevStem = start.shots.find((s) => s.id === start.activeId)?.stem.toLowerCase();

      const seq = ++projectionSeq;
      set({ viewMode, zoomed: false });
      if ((!startFolder && startSourceMode !== "immich") || startLoading) {
        if (!startFolder && startSourceMode !== "immich" && !startLoading) {
          committedViewMode = viewMode;
        }
        return;
      }

      projectionInFlight += 1;
      try {
        const args: Record<string, unknown> = { viewMode, sortBy: reqSortBy };
        if (startSourceGen !== null) args.expectedSourceGeneration = startSourceGen;
        const shots = await invoke<Shot[]>("project_shots", args);
        const state = get();
        if (
          seq !== projectionSeq ||
          !isSameProjectionSource(state, startSourceMode, startFolder, startImmichGen, startSourceGen)
        ) {
          return;
        }
        const liveStem =
          state.shots.find((s) => s.id === state.activeId)?.stem.toLowerCase() ?? prevStem;
        const visible = getVisibleFromState({ ...state, shots });
        const matched = liveStem
          ? visible.find((s) => s.stem.toLowerCase() === liveStem)
          : undefined;
        const nextActive = matched?.id ?? visible[0]?.id ?? null;

        committedViewMode = viewMode;
        committedSortBy = reqSortBy;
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
        const state = get();
        if (
          seq === projectionSeq &&
          isSameProjectionSource(state, startSourceMode, startFolder, startImmichGen, startSourceGen)
        ) {
          set({
            viewMode: committedViewMode,
            sortBy: committedSortBy,
            error: String(err),
          });
        }
      } finally {
        projectionInFlight = Math.max(0, projectionInFlight - 1);
      }
    },

    setSortBy: async (sortBy: SortBy) => {
      const start = get();
      if (!start.loading && projectionInFlight === 0) {
        committedViewMode = start.viewMode;
        committedSortBy = start.sortBy;
      }
      const startSourceMode = start.sourceMode;
      const startFolder = start.folderPath;
      const startImmichGen = start.immichGeneration;
      const startSourceGen = start.sourceGeneration;
      const startLoading = start.loading;
      const reqViewMode = start.viewMode;

      const seq = ++projectionSeq;
      set({ sortBy });
      if ((!startFolder && startSourceMode !== "immich") || startLoading) {
        if (!startFolder && startSourceMode !== "immich" && !startLoading) {
          committedSortBy = sortBy;
        }
        return;
      }

      projectionInFlight += 1;
      try {
        const args: Record<string, unknown> = { viewMode: reqViewMode, sortBy };
        if (startSourceGen !== null) args.expectedSourceGeneration = startSourceGen;
        const shots = await invoke<Shot[]>("project_shots", args);
        const state = get();
        if (
          seq !== projectionSeq ||
          !isSameProjectionSource(state, startSourceMode, startFolder, startImmichGen, startSourceGen)
        ) {
          return;
        }
        const visible = getVisibleFromState({ ...state, shots });
        const reconciled = reconcileSelectionToVisible(visible, state.activeId, state.selectedIds);
        const nextCompare = normalizeCompareSecondId(
          visible,
          reconciled.activeId,
          state.compareSecondId,
        );
        committedViewMode = reqViewMode;
        committedSortBy = sortBy;
        set({
          shots,
          activeId: reconciled.activeId,
          selectedIds: reconciled.selectedIds,
          compareSecondId: nextCompare,
        });
        schedulePrefetch(visible, reconciled.activeId);
      } catch (err) {
        const state = get();
        if (
          seq === projectionSeq &&
          isSameProjectionSource(state, startSourceMode, startFolder, startImmichGen, startSourceGen)
        ) {
          set({
            viewMode: committedViewMode,
            sortBy: committedSortBy,
            error: String(err),
          });
        }
      } finally {
        projectionInFlight = Math.max(0, projectionInFlight - 1);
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
      const compareSecondId = normalizeCompareSecondId(
        visible,
        state.activeId,
        state.compareSecondId,
      );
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
        set({ activeId: null, selectedIds: [], compareSecondId: null, zoomed: false });
        return;
      }

      const visibleIds = new Set(visible.map((s) => s.id));
      let selectedIds = [id];
      if (mode === "toggle") {
        const currentVisibleSelection = state.selectedIds.filter((x) => visibleIds.has(x));
        if (currentVisibleSelection.includes(id)) {
          selectedIds = currentVisibleSelection.filter((x) => x !== id);
          if (selectedIds.length === 0) selectedIds = [id];
        } else {
          selectedIds = [...currentVisibleSelection, id];
        }
      } else if (mode === "range" && state.activeId) {
        const a = visible.findIndex((s) => s.id === state.activeId);
        const b = visible.findIndex((s) => s.id === id);
        if (a >= 0 && b >= 0) {
          const [start, end] = a < b ? [a, b] : [b, a];
          selectedIds = visible.slice(start, end + 1).map((s) => s.id);
        }
      }

      const compareSecondId = normalizeCompareSecondId(visible, id, state.compareSecondId);
      set({ activeId: id, selectedIds, compareSecondId, zoomed: false });
      schedulePrefetch(visible, id);
      persistPosition(state.folderPath, state.shots, id);
    },

    setCompareSecondId: (id: string | null) => {
      const state = get();
      if (id === null) {
        set({ compareSecondId: null });
        return;
      }
      const visible = getVisibleFromState(state);
      if (visible.length <= 1 || id === state.activeId || !visible.some((s) => s.id === id)) {
        const keepCurrent =
          visible.length > 1 &&
          state.compareSecondId !== null &&
          state.compareSecondId !== state.activeId &&
          visible.some((s) => s.id === state.compareSecondId);
        if (!keepCurrent && state.compareSecondId !== null) {
          set({ compareSecondId: null });
        }
        return;
      }
      set({ compareSecondId: id });
    },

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
      const compareSecondId = normalizeCompareSecondId(visible, nextId, state.compareSecondId);

      set({ activeId: nextId, selectedIds: [nextId], compareSecondId, zoomed: false });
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
          const compareSecondId = normalizeCompareSecondId(visible, nextId, state.compareSecondId);
          set({ activeId: nextId, selectedIds: [nextId], compareSecondId, zoomed: false });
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
      const compareSecondId = normalizeCompareSecondId(visible, nextId, state.compareSecondId);
      set({ activeId: nextId, selectedIds: [nextId], compareSecondId, zoomed: false });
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
      const cur = get();
      const visibleBefore = getVisibleFromState(cur);
      const activeIdxBefore = visibleBefore.findIndex((s) => s.id === cur.activeId);
      const nextShots = cur.shots.map((shot) => {
        const rawMatched = pathsEqual(shot.primaryPath, imagePath);
        const jpgMatched = shot.jpgFile !== null && pathsEqual(shot.jpgFile.path, imagePath);
        if (!rawMatched && !jpgMatched) return shot;

        if (shot.isPair && shot.jpgFile) {
          const bothAbsent = shot.rawSummary == null && shot.jpgSummary == null;
          const fallbackRaw: SidecarSummary = {
            flag: shot.flag,
            rating: shot.rating,
            colorLabel: shot.colorLabel,
            hasEdits: shot.hasEdits,
          };
          const nextRaw = rawMatched
            ? summary
            : bothAbsent
              ? fallbackRaw
              : (shot.rawSummary ?? null);
          const nextJpg = jpgMatched ? summary : (shot.jpgSummary ?? null);
          const merged = mergePairSummaries(nextRaw, nextJpg);
          return {
            ...shot,
            flag: merged.flag,
            rating: merged.rating,
            colorLabel: merged.colorLabel,
            hasEdits: merged.hasEdits,
            rawSummary: nextRaw,
            jpgSummary: nextJpg,
          };
        }

        return {
          ...shot,
          flag: summary.flag,
          rating: summary.rating,
          colorLabel: summary.colorLabel,
          hasEdits: summary.hasEdits,
          ...(shot.rawFile ? { rawSummary: summary } : {}),
          ...(shot.jpgFile ? { jpgSummary: summary } : {}),
        };
      });
      const visibleAfter = getVisibleFromState({ ...cur, shots: nextShots });
      const reconciled = reconcileSelectionToVisible(
        visibleAfter,
        cur.activeId,
        cur.selectedIds,
        Math.max(0, activeIdxBefore),
      );
      set({ shots: nextShots, ...reconciled });
      if (summary.seriesTags) {
        void useSeriesStore.getState().refreshConfirmed();
      }
    },

    saveSettings: (patch: Partial<AppSettings>): Promise<boolean> => {
      return enqueueSettingsSave(async () => {
        // RS-022: Wait for in-flight init() so pre-init patches never merge into hardcoded defaults
        if (initPromise) {
          await initPromise;
        }
        if (!get().initialized) {
          return false;
        }
        const prevSettings = get().settings;
        const prevSubfolders = prevSettings.includeSubfolders;
        const merged: AppSettings = { ...prevSettings, ...patch };
        applyDomTheme(merged.theme);
        applyDomLanguage(merged.language);
        try {
          const saved = await invoke<AppSettings>("update_settings", { settings: merged });
          const rrSeq = ++rapidrawDetectSeq;
          let rapidrawInfo = get().rapidrawInfo;
          try {
            const detected = await invoke<RapidRawDetection>("check_rapidraw");
            if (detected !== undefined && rrSeq === rapidrawDetectSeq) {
              rapidrawInfo = detected;
            }
          } catch {
            // Keep existing RapidRAW detection if refresh check fails
          }
          applyDomTheme(saved.theme);
          applyDomLanguage(saved.language);
          const cur = get();
          if (saved.seriesEnabled === false) {
            const visible = getVisibleFromState({ ...cur, seriesFilter: "all" });
            const reconciled = reconcileSelectionToVisible(visible, cur.activeId, cur.selectedIds);
            const nextCompare = normalizeCompareSecondId(
              visible,
              reconciled.activeId,
              cur.compareSecondId,
            );
            set({
              settings: saved,
              rapidrawInfo,
              seriesFilter: "all",
              activeId: reconciled.activeId,
              selectedIds: reconciled.selectedIds,
              compareSecondId: nextCompare,
            });
          } else {
            set({ settings: saved, rapidrawInfo });
          }
          const { sourceMode, folderPath: curFolder } = get();
          if (sourceMode === "local" && curFolder && saved.includeSubfolders !== prevSubfolders) {
            await get().openFolder(curFolder);
          }
          return true;
        } catch (err) {
          // Roll back optimistic DOM theme/language to last persisted settings (RS-022)
          const persisted = get().settings;
          applyDomTheme(persisted.theme);
          applyDomLanguage(persisted.language);
          set({ error: String(err) });
          return false;
        }
      });
    },

    toggleSubfolders: async () => {
      const next = !get().settings.includeSubfolders;
      if (await get().saveSettings({ includeSubfolders: next })) {
        get().showToast(translate(next ? "toastSubfoldersOn" : "toastSubfoldersOff"));
      }
    },

    refreshRapidRawDetection: async () => {
      const seq = ++rapidrawDetectSeq;
      try {
        const rapidrawInfo = await invoke<RapidRawDetection>("check_rapidraw");
        if (seq !== rapidrawDetectSeq) return;
        set({ rapidrawInfo });
      } catch (err) {
        if (seq !== rapidrawDetectSeq) return;
        set({ error: String(err) });
      }
    },

    refreshImmichStatus: async () => {
      const seq = ++immichStatusSeq;
      try {
        const immichStatus = await invoke<ImmichConfigStatus>("get_immich_status");
        if (seq !== immichStatusSeq) return;
        set({ immichStatus });
      } catch (err) {
        if (seq !== immichStatusSeq) return;
        set({ error: String(err) });
      }
    },

    openInRapidRaw: async (mode: "current" | "folder") => {
      const snapshot = get();
      const snapshotGen = snapshot.sourceGeneration;
      const snapshotMode = snapshot.sourceMode;
      const snapshotFolder = snapshot.folderPath;
      const snapshotImmichGen = snapshot.immichGeneration;

      // Flush pending sidecar/Immich metadata writes before launching RapidRAW (RS-013, RS-047)
      const flushResult = await flushSidecarQueue();
      const cur = get();
      if (
        cur.sourceGeneration !== snapshotGen ||
        cur.sourceMode !== snapshotMode ||
        cur.folderPath !== snapshotFolder ||
        cur.immichGeneration !== snapshotImmichGen ||
        cur.loading
      ) {
        return;
      }
      if (flushResult.failed) {
        const prefix = translate("rapidrawFlushFailedPrefix");
        set({
          error: flushResult.lastError ? `${prefix}: ${flushResult.lastError}` : prefix,
        });
        return;
      }
      const { sourceMode, folderPath, shots, activeId } = cur;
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
