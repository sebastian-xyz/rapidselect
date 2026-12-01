import type { StoreApi } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import { translate } from "../i18n";
import type { ImageFlag, Shot } from "../types/gallery";
import {
  enqueueSidecarWrite,
  filterShots,
  getVisibleFromState,
  pickCompareSecond,
  resolveActiveTargetIds,
  schedulePrefetch,
  targetPathsForShot,
} from "./galleryHelpers";
import { resolveSeriesForShot, useSeriesStore } from "./useSeriesStore";
import type { CullingActions, GalleryState, UndoItem } from "./types";

export function createCullingActions(
  set: StoreApi<GalleryState>["setState"],
  get: StoreApi<GalleryState>["getState"],
): CullingActions {
  /**
   * Shared optimistic sidecar mutation pipeline with undo history, filter-disappearance fallback,
   * optional auto-advance, sequential IPC queueing, and per-shot rollback on failure.
   */
  const commitSidecarMutation = async (opts: {
    kind: "flag" | "rating" | "color";
    targets: Shot[];
    nextValues: { flag?: ImageFlag | null; rating?: number; colorLabel?: string | null };
    ipcInvoke: (allPaths: string[]) => Promise<unknown>;
    autoAdvance?: boolean;
    handleFilterFallback?: boolean;
  }) => {
    const {
      kind,
      targets,
      nextValues,
      ipcInvoke,
      autoAdvance = false,
      handleFilterFallback = false,
    } = opts;
    if (targets.length === 0) return;

    const state = get();
    const targetIdSet = new Set(targets.map((t) => t.id));
    const visibleBefore = handleFilterFallback ? getVisibleFromState(state) : [];
    const activeIdxBefore = handleFilterFallback
      ? visibleBefore.findIndex((s) => s.id === state.activeId)
      : -1;

    const items: UndoItem[] = targets.map((s) => ({
      shotId: s.id,
      paths: targetPathsForShot(s, state.settings.syncJpgSidecar),
      prevFlag: s.flag,
      nextFlag: kind === "flag" ? (nextValues.flag ?? null) : s.flag,
      prevRating: s.rating,
      nextRating: kind === "rating" ? (nextValues.rating ?? s.rating) : s.rating,
      prevColor: s.colorLabel,
      nextColor: kind === "color" ? (nextValues.colorLabel ?? null) : s.colorLabel,
    }));
    const allPaths = items.flatMap((i) => i.paths);
    if (state.sourceMode === "immich") {
      state.markImmichPathsMutated(allPaths);
    }

    set((s) => ({
      shots: s.shots.map((x) => {
        if (!targetIdSet.has(x.id)) return x;
        if (kind === "flag") return { ...x, flag: nextValues.flag ?? null };
        if (kind === "rating") return { ...x, rating: nextValues.rating ?? x.rating };
        return { ...x, colorLabel: nextValues.colorLabel ?? null };
      }),
      undoStack: [...s.undoStack.slice(-49), { kind, items }],
      redoStack: [],
    }));

    if (handleFilterFallback && state.layout !== "grid") {
      const afterVisible = getVisibleFromState(get());
      const stillVisible = afterVisible.some((s) => s.id === state.activeId);
      if (!stillVisible) {
        const fallback =
          afterVisible[Math.min(Math.max(0, activeIdxBefore), afterVisible.length - 1)]?.id ?? null;
        set({ activeId: fallback, selectedIds: fallback ? [fallback] : [] });
        schedulePrefetch(afterVisible, fallback);
      } else if (autoAdvance && state.settings.autoAdvance) {
        get().stepActive(1);
      }
    } else if (autoAdvance && state.layout !== "grid" && state.settings.autoAdvance) {
      get().stepActive(1);
    }

    try {
      await enqueueSidecarWrite(() => ipcInvoke(allPaths));
    } catch (err) {
      const rollbackMap = new Map(items.map((i) => [i.shotId, i]));
      set((s) => ({
        shots: s.shots.map((x) => {
          const prev = rollbackMap.get(x.id);
          if (!prev) return x;
          return {
            ...x,
            flag: prev.prevFlag,
            rating: prev.prevRating,
            colorLabel: prev.prevColor,
          };
        }),
        error: String(err),
      }));
    }
  };

  const applyHistoryStep = async (direction: "undo" | "redo") => {
    const state = get();
    const sourceStack = direction === "undo" ? state.undoStack : state.redoStack;
    if (sourceStack.length === 0) return;

    const entry = sourceStack[sourceStack.length - 1];
    const itemMap = new Map(entry.items.map((i) => [i.shotId, i]));

    set((s) => ({
      undoStack: direction === "undo" ? s.undoStack.slice(0, -1) : [...s.undoStack, entry],
      redoStack: direction === "redo" ? s.redoStack.slice(0, -1) : [...s.redoStack, entry],
      shots: s.shots.map((shot) => {
        const hit = itemMap.get(shot.id);
        if (!hit) return shot;
        return {
          ...shot,
          flag: direction === "undo" ? hit.prevFlag : hit.nextFlag,
          rating: direction === "undo" ? hit.prevRating : hit.nextRating,
          colorLabel: direction === "undo" ? hit.prevColor : hit.nextColor,
        };
      }),
    }));

    try {
      await enqueueSidecarWrite(async () => {
        // Group paths that share the exact same target value into a single batched IPC call
        if (entry.kind === "flag") {
          const groups = new Map<ImageFlag | null, string[]>();
          for (const item of entry.items) {
            const val = direction === "undo" ? item.prevFlag : item.nextFlag;
            const list = groups.get(val) ?? [];
            list.push(...item.paths);
            groups.set(val, list);
          }
          for (const [flag, paths] of groups) {
            await invoke("set_flag", { paths, flag });
          }
        } else if (entry.kind === "rating") {
          const groups = new Map<number, string[]>();
          for (const item of entry.items) {
            const val = direction === "undo" ? item.prevRating : item.nextRating;
            const list = groups.get(val) ?? [];
            list.push(...item.paths);
            groups.set(val, list);
          }
          for (const [rating, paths] of groups) {
            await invoke("set_rating", { paths, rating });
          }
        } else {
          const groups = new Map<string | null, string[]>();
          for (const item of entry.items) {
            const val = direction === "undo" ? item.prevColor : item.nextColor;
            const list = groups.get(val) ?? [];
            list.push(...item.paths);
            groups.set(val, list);
          }
          for (const [color, paths] of groups) {
            await invoke("set_color_label", { paths, color });
          }
        }
      });
      get().showToast(translate(direction === "undo" ? "toastUndo" : "toastRedo"));
    } catch (err) {
      set((s) => ({
        undoStack: direction === "undo" ? [...s.undoStack, entry] : s.undoStack.slice(0, -1),
        redoStack: direction === "redo" ? [...s.redoStack, entry] : s.redoStack.slice(0, -1),
        shots: s.shots.map((shot) => {
          const hit = itemMap.get(shot.id);
          if (!hit) return shot;
          return {
            ...shot,
            flag: direction === "undo" ? hit.nextFlag : hit.prevFlag,
            rating: direction === "undo" ? hit.nextRating : hit.prevRating,
            colorLabel: direction === "undo" ? hit.nextColor : hit.prevColor,
          };
        }),
        error: String(err),
      }));
    }
  };

  return {
    setFlagForShot: async (shotId: string, nextFlag: ImageFlag | null, opts) => {
      const state = get();
      const shot = state.shots.find((s) => s.id === shotId);
      if (!shot || shot.flag === nextFlag) return;

      let targets: Shot[] = [shot];
      if (opts?.respectConfirmedSet && (state.settings.seriesEnabled ?? true)) {
        const seriesState = useSeriesStore.getState();
        const hit = resolveSeriesForShot(
          shot,
          seriesState.byId,
          seriesState.byPath,
          seriesState.dismissedIds,
        );
        if (hit && hit.series.confirmed && hit.series.members.length >= 2) {
          if (nextFlag === "reject" && shot.flag !== "reject") {
            seriesState.setPendingSetReject({ series: hit.series, shotId: shot.id });
            return;
          }
          if (nextFlag === "pick") {
            const memberSet = new Set(hit.series.members);
            const setShots = state.shots.filter((s) => memberSet.has(s.primaryPath));
            if (setShots.length > 0) {
              targets = setShots;
            }
          }
        }
      }

      await commitSidecarMutation({
        kind: "flag",
        targets,
        nextValues: { flag: nextFlag },
        ipcInvoke: (paths) => invoke("set_flag", { paths, flag: nextFlag }),
        autoAdvance: opts?.autoAdvance ?? false,
        handleFilterFallback: opts?.handleFilterFallback ?? true,
      });
    },

    setRatingForShot: async (shotId: string, rating: number) => {
      const shot = get().shots.find((s) => s.id === shotId);
      if (!shot) return;
      const nextRating = shot.rating === rating ? 0 : Math.max(0, Math.min(5, rating));
      await commitSidecarMutation({
        kind: "rating",
        targets: [shot],
        nextValues: { rating: nextRating },
        ipcInvoke: (paths) => invoke("set_rating", { paths, rating: nextRating }),
      });
    },

    setFlagForPaths: async (primaryPaths: string[], nextFlag: ImageFlag | null, opts) => {
      const pathSet = new Set(primaryPaths);
      const targets = get().shots.filter((s) => pathSet.has(s.primaryPath));
      if (targets.length === 0) return;
      await commitSidecarMutation({
        kind: "flag",
        targets,
        nextValues: { flag: nextFlag },
        ipcInvoke: (paths) => invoke("set_flag", { paths, flag: nextFlag }),
        autoAdvance: opts?.autoAdvance ?? false,
        handleFilterFallback: true,
      });
    },

    rejectRestOfSeries: async (seriesId?: string) => {
      const state = get();
      if (!(state.settings.seriesEnabled ?? true)) return;
      const seriesState = useSeriesStore.getState();
      const activeShot = state.shots.find((s) => s.id === state.activeId);
      const series = seriesId
        ? seriesState.byId[seriesId]
        : resolveSeriesForShot(
            activeShot,
            seriesState.byId,
            seriesState.byPath,
            seriesState.dismissedIds,
          )?.series;
      if (!series || series.members.length < 2) return;

      const memberSet = new Set([...series.members, ...series.outliers]);
      const toReject = state.shots.filter(
        (s) => memberSet.has(s.primaryPath) && s.flag !== "pick" && s.flag !== "reject",
      );
      if (toReject.length === 0) {
        state.showToast(translate("seriesRejectRestNoneToast"));
        return;
      }

      await commitSidecarMutation({
        kind: "flag",
        targets: toReject,
        nextValues: { flag: "reject" },
        ipcInvoke: (paths) => invoke("set_flag", { paths, flag: "reject" }),
        handleFilterFallback: true,
      });
      get().showToast(`${toReject.length} ${translate("seriesRejectRestToastPrefix")}`);
    },

    toggleFlagForActive: async (target: ImageFlag) => {
      const state = get();
      const ids = new Set(resolveActiveTargetIds(state));
      let targets = state.shots.filter((s) => ids.has(s.id));
      if (targets.length === 0) return;

      // Confirmed HDR / Focus-Stack / Panorama set rules when culling a single active shot
      if (targets.length === 1 && (state.settings.seriesEnabled ?? true)) {
        const seriesState = useSeriesStore.getState();
        const hit = resolveSeriesForShot(
          targets[0],
          seriesState.byId,
          seriesState.byPath,
          seriesState.dismissedIds,
        );
        if (hit && hit.series.confirmed && hit.series.members.length >= 2) {
          if (target === "reject" && targets[0].flag !== "reject") {
            seriesState.setPendingSetReject({ series: hit.series, shotId: targets[0].id });
            return;
          }
          if (target === "pick") {
            const memberSet = new Set(hit.series.members);
            const setShots = state.shots.filter((s) => memberSet.has(s.primaryPath));
            if (setShots.length > 0) {
              targets = setShots;
            }
          }
        }
      }

      const nextFlag: ImageFlag | null = targets.every((s) => s.flag === target) ? null : target;
      await commitSidecarMutation({
        kind: "flag",
        targets,
        nextValues: { flag: nextFlag },
        ipcInvoke: (paths) => invoke("set_flag", { paths, flag: nextFlag }),
        autoAdvance: nextFlag !== null,
        handleFilterFallback: true,
      });
    },

    clearFlagForActive: async () => {
      const state = get();
      const ids = new Set(resolveActiveTargetIds(state));
      const targets = state.shots.filter((s) => ids.has(s.id) && s.flag !== null);
      if (targets.length === 0) return;

      await commitSidecarMutation({
        kind: "flag",
        targets,
        nextValues: { flag: null },
        ipcInvoke: (paths) => invoke("set_flag", { paths, flag: null }),
        handleFilterFallback: true,
      });
    },

    setRatingForActive: async (rating: number) => {
      const state = get();
      const ids = new Set(resolveActiveTargetIds(state));
      let targets = state.shots.filter((s) => ids.has(s.id));
      if (targets.length === 0) return;

      // Rating on a confirmed HDR / Focus-Stack / Panorama set applies to the entire set
      if (targets.length === 1 && (state.settings.seriesEnabled ?? true)) {
        const seriesState = useSeriesStore.getState();
        const hit = resolveSeriesForShot(
          targets[0],
          seriesState.byId,
          seriesState.byPath,
          seriesState.dismissedIds,
        );
        if (hit && hit.series.confirmed && hit.series.members.length >= 2) {
          const memberSet = new Set(hit.series.members);
          const setShots = state.shots.filter((s) => memberSet.has(s.primaryPath));
          if (setShots.length > 0) {
            targets = setShots;
          }
        }
      }

      const nextRating =
        targets.every((s) => s.rating === rating) && rating > 0
          ? 0
          : Math.max(0, Math.min(5, rating));
      await commitSidecarMutation({
        kind: "rating",
        targets,
        nextValues: { rating: nextRating },
        ipcInvoke: (paths) => invoke("set_rating", { paths, rating: nextRating }),
        autoAdvance: nextRating > 0,
        handleFilterFallback: true,
      });
    },

    toggleColorForActive: async (color: string) => {
      const state = get();
      const ids = new Set(resolveActiveTargetIds(state));
      const targets = state.shots.filter((s) => ids.has(s.id));
      if (targets.length === 0) return;

      const nextColor: string | null = targets.every((s) => s.colorLabel === color) ? null : color;
      await commitSidecarMutation({
        kind: "color",
        targets,
        nextValues: { colorLabel: nextColor },
        ipcInvoke: (paths) => invoke("set_color_label", { paths, color: nextColor }),
        handleFilterFallback: true,
      });
    },

    undo: () => applyHistoryStep("undo"),
    redo: () => applyHistoryStep("redo"),

    requestDeleteForActive: async () => {
      const state = get();
      const ids = new Set(resolveActiveTargetIds(state));
      const targets = state.shots.filter((s) => ids.has(s.id));
      if (targets.length === 0) return;

      if (state.settings.confirmDelete) {
        set({ pendingDeleteShots: targets });
      } else {
        set({ pendingDeleteShots: targets });
        await get().confirmPendingDelete();
      }
    },

    requestDeleteAllRejected: () => {
      const rejected = get().shots.filter((s) => s.flag === "reject");
      if (rejected.length === 0) {
        get().showToast(translate("toastNoRejected"));
        return;
      }
      set({ pendingDeleteShots: rejected });
    },

    cancelPendingDelete: () => set({ pendingDeleteShots: [] }),

    confirmPendingDelete: async () => {
      const state = get();
      const targets = state.pendingDeleteShots;
      if (targets.length === 0) return;

      const visibleBefore = getVisibleFromState(state);
      const activeIdxBefore = visibleBefore.findIndex((s) => s.id === state.activeId);

      const deleteIds = new Set(targets.map((t) => t.id));
      const pathsToTrash: string[] = [];
      for (const t of targets) {
        pathsToTrash.push(t.primaryPath);
        if (t.isPair && t.jpgFile) {
          pathsToTrash.push(t.jpgFile.path);
        }
      }

      set({ pendingDeleteShots: [] });

      try {
        await invoke<string[]>("trash_files", { paths: pathsToTrash });

        const remainingShots = get().shots.filter((s) => !deleteIds.has(s.id));
        const cur = get();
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
        const isImmich = cur.sourceMode === "immich";
        get().showToast(
          targets.length === 1
            ? `${targets[0].displayName} ${translate(isImmich ? "immichToastMovedSingleSuffix" : "toastMovedSingleSuffix")}`
            : `${targets.length} ${translate(isImmich ? "immichToastMovedMultiSuffix" : "toastMovedMultiSuffix")}`,
        );
      } catch (err) {
        set({ error: String(err) });
      }
    },
  };
}
