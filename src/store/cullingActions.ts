import type { StoreApi } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import { translate } from "../i18n";
import {
  pathsEqual,
  type ImageFlag,
  type ResolvedTrashTargets,
  type Shot,
  type SidecarMutationBatchResult,
  type SidecarSummary,
  type TrashResult,
  type TrashTargetMember,
} from "../types/gallery";
import {
  enqueueSidecarWrite,
  flushSidecarQueue as flushRawSidecarQueue,
  getVisibleFromState,
  mergePairSummaries,
  reconcileSelectionToVisible,
  resolveActiveTargetIds,
  schedulePrefetch,
  targetPathsForMutation,
} from "./galleryHelpers";
import { resolveSeriesForShot, useSeriesStore } from "./useSeriesStore";
import type { CullingActions, GalleryState, UndoItem, UndoPathSnapshot } from "./types";

export interface SidecarFlushResult {
  failed: boolean;
  lastError: string | null;
}

let queueEpoch = 0;
const unresolvedQueueFailures = new Map<string, string>();

function deleteUnresolvedFailureKey(path: string): void {
  if (unresolvedQueueFailures.delete(path)) return;
  for (const key of unresolvedQueueFailures.keys()) {
    if (key !== "*" && pathsEqual(key, path)) {
      unresolvedQueueFailures.delete(key);
      return;
    }
  }
}

function recordSidecarWriteFailures(paths: string[], errorMsg: string, epoch: number): void {
  if (epoch !== queueEpoch) return;
  if (paths.length === 0) {
    unresolvedQueueFailures.delete("*");
    unresolvedQueueFailures.set("*", errorMsg);
    return;
  }
  for (const path of paths) {
    deleteUnresolvedFailureKey(path);
    unresolvedQueueFailures.set(path, errorMsg);
  }
}

function clearSidecarWriteFailures(paths: string[], epoch: number): void {
  if (epoch !== queueEpoch || paths.length === 0) return;
  unresolvedQueueFailures.delete("*");
  for (const path of paths) {
    deleteUnresolvedFailureKey(path);
  }
}

/** Resets queued sidecar failure tracking when switching or closing a source (RS-047). */
export function resetSidecarQueue(): void {
  queueEpoch += 1;
  unresolvedQueueFailures.clear();
}

/**
 * Waits for all queued sidecar/Immich metadata writes (including any enqueued during flush)
 * to settle and reports whether any unresolved failures remain in the current source epoch (RS-047).
 */
export async function flushSidecarQueue(): Promise<SidecarFlushResult> {
  const startEpoch = queueEpoch;
  await flushRawSidecarQueue();
  if (queueEpoch !== startEpoch) {
    return { failed: false, lastError: null };
  }
  if (unresolvedQueueFailures.size === 0) {
    return { failed: false, lastError: null };
  }
  let lastError: string | null = null;
  for (const err of unresolvedQueueFailures.values()) {
    lastError = err;
  }
  return { failed: true, lastError };
}

type MutationKind = "flag" | "rating" | "color";
type FieldValuePatch = { flag?: ImageFlag | null; rating?: number; colorLabel?: string | null };

interface FieldTrack {
  seq: number;
  inFlight: number;
  confirmedFlag: ImageFlag | null;
  confirmedRating: number;
  confirmedColor: string | null;
  confirmedRaw: SidecarSummary | null;
  confirmedJpg: SidecarSummary | null;
}

const EMPTY_SUMMARY: SidecarSummary = {
  flag: null,
  rating: 0,
  colorLabel: null,
  hasEdits: false,
};

function getBasePairSummaries(shot: Shot): { raw: SidecarSummary; jpg: SidecarSummary } {
  const bothAbsent = shot.rawSummary == null && shot.jpgSummary == null;
  const raw: SidecarSummary = shot.rawSummary
    ? { ...shot.rawSummary }
    : bothAbsent
      ? {
          flag: shot.flag,
          rating: shot.rating,
          colorLabel: shot.colorLabel,
          hasEdits: shot.hasEdits,
        }
      : { ...EMPTY_SUMMARY };
  const jpg: SidecarSummary = shot.jpgSummary ? { ...shot.jpgSummary } : { ...EMPTY_SUMMARY };
  return { raw, jpg };
}

function seedSideSummaries(shot: Shot): { raw: SidecarSummary | null; jpg: SidecarSummary | null } {
  if (shot.isPair && shot.jpgFile) {
    return getBasePairSummaries(shot);
  }
  const single: SidecarSummary = {
    flag: shot.flag,
    rating: shot.rating,
    colorLabel: shot.colorLabel,
    hasEdits: shot.hasEdits,
  };
  return {
    raw: shot.rawFile ? { ...(shot.rawSummary ?? single) } : null,
    jpg: shot.jpgFile ? { ...(shot.jpgSummary ?? single) } : null,
  };
}

function hasPathInSet(set: Set<string>, target: string): boolean {
  if (set.has(target)) return true;
  for (const p of set) {
    if (pathsEqual(p, target)) return true;
  }
  return false;
}

function isBatchResult(val: unknown): val is SidecarMutationBatchResult {
  return (
    typeof val === "object" &&
    val !== null &&
    Array.isArray((val as SidecarMutationBatchResult).succeeded) &&
    Array.isArray((val as SidecarMutationBatchResult).failed)
  );
}

function isTrashResult(val: unknown): val is TrashResult {
  return (
    typeof val === "object" &&
    val !== null &&
    Array.isArray((val as TrashResult).trashed) &&
    Array.isArray((val as TrashResult).failed)
  );
}

function buildIpcPayload<T extends Record<string, unknown>>(
  base: T,
  sourceGeneration: number | null,
): T & { expectedSourceGeneration?: number } {
  if (sourceGeneration !== null) {
    return { ...base, expectedSourceGeneration: sourceGeneration };
  }
  return base;
}

export function createCullingActions(
  set: StoreApi<GalleryState>["setState"],
  get: StoreApi<GalleryState>["getState"],
): CullingActions {
  // Per-(path, field) monotonic version & last-confirmed value tracker so:
  // 1) an older failed write NEVER overwrites a newer optimistic or committed edit;
  // 2) two consecutive failures on the same field roll back to the LAST CONFIRMED value,
  //    never to the first failed optimistic intermediate (RS-014).
  const fieldTracks = new Map<string, Record<MutationKind, FieldTrack>>();
  let globalOpCounter = 0;
  let deleteOpCounter = 0;
  let resolvingDelete = false;

  const getTrack = (primaryPath: string, kind: MutationKind, seedShot?: Shot): FieldTrack => {
    let rec = fieldTracks.get(primaryPath);
    if (!rec) {
      const seeded = seedShot ? seedSideSummaries(seedShot) : { raw: null, jpg: null };
      const makeDefault = (): FieldTrack => ({
        seq: 0,
        inFlight: 0,
        confirmedFlag: seedShot?.flag ?? null,
        confirmedRating: seedShot?.rating ?? 0,
        confirmedColor: seedShot?.colorLabel ?? null,
        confirmedRaw: seeded.raw ? { ...seeded.raw } : null,
        confirmedJpg: seeded.jpg ? { ...seeded.jpg } : null,
      });
      rec = {
        flag: makeDefault(),
        rating: makeDefault(),
        color: makeDefault(),
      };
      fieldTracks.set(primaryPath, rec);
    }
    const track = rec[kind];
    // Whenever no mutation is in flight on this field, keep confirmed baseline synced with current shot
    if (track.inFlight === 0 && seedShot) {
      const seeded = seedSideSummaries(seedShot);
      track.confirmedFlag = seedShot.flag;
      track.confirmedRating = seedShot.rating;
      track.confirmedColor = seedShot.colorLabel;
      track.confirmedRaw = seeded.raw;
      track.confirmedJpg = seeded.jpg;
    }
    return track;
  };

  const beginFieldOp = (shot: Shot, kind: MutationKind): number => {
    const track = getTrack(shot.primaryPath, kind, shot);
    const seq = ++globalOpCounter;
    track.seq = seq;
    track.inFlight += 1;
    return seq;
  };

  const finishFieldOp = (
    primaryPath: string,
    kind: MutationKind,
    committed?: {
      raw?: FieldValuePatch;
      jpg?: FieldValuePatch;
      single?: FieldValuePatch;
    },
  ) => {
    const track = fieldTracks.get(primaryPath)?.[kind];
    if (!track) return;
    track.inFlight = Math.max(0, track.inFlight - 1);
    if (!committed) return;

    if (committed.raw && track.confirmedRaw) {
      track.confirmedRaw = patchSummaryField(track.confirmedRaw, kind, committed.raw);
    }
    if (committed.jpg && track.confirmedJpg) {
      track.confirmedJpg = patchSummaryField(track.confirmedJpg, kind, committed.jpg);
    }

    if (track.confirmedRaw && track.confirmedJpg) {
      const merged = mergePairSummaries(track.confirmedRaw, track.confirmedJpg);
      if (kind === "flag") track.confirmedFlag = merged.flag;
      else if (kind === "rating") track.confirmedRating = merged.rating;
      else track.confirmedColor = merged.colorLabel;
    } else {
      const val = committed.single ?? committed.raw ?? committed.jpg;
      if (val) {
        if (kind === "flag") track.confirmedFlag = val.flag ?? null;
        else if (kind === "rating") track.confirmedRating = val.rating ?? track.confirmedRating;
        else track.confirmedColor = val.colorLabel ?? null;
      }
    }
  };

  const currentFieldTrack = (primaryPath: string, kind: MutationKind): FieldTrack | undefined =>
    fieldTracks.get(primaryPath)?.[kind];

  const patchSummaryField = (
    summary: SidecarSummary,
    kind: MutationKind,
    val: FieldValuePatch,
  ): SidecarSummary => {
    if (kind === "flag") return { ...summary, flag: val.flag ?? null };
    if (kind === "rating") return { ...summary, rating: val.rating ?? summary.rating };
    return { ...summary, colorLabel: val.colorLabel ?? null };
  };

  const restoreShotFromTrack = (
    shot: Shot,
    kind: MutationKind,
    track: FieldTrack,
    restorePrimary: boolean,
    restoreJpg: boolean,
  ): Shot => {
    if (shot.isPair && shot.jpgFile) {
      const { raw: baseRaw, jpg: baseJpg } = getBasePairSummaries(shot);
      const nextRaw =
        restorePrimary && track.confirmedRaw
          ? patchSummaryField(baseRaw, kind, track.confirmedRaw)
          : baseRaw;
      const nextJpg =
        restoreJpg && track.confirmedJpg
          ? patchSummaryField(baseJpg, kind, track.confirmedJpg)
          : baseJpg;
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

    if (!restorePrimary && !restoreJpg) return shot;
    const confirmedVal: FieldValuePatch = {
      flag: track.confirmedFlag,
      rating: track.confirmedRating,
      colorLabel: track.confirmedColor,
    };
    const next: Shot =
      kind === "flag"
        ? { ...shot, flag: confirmedVal.flag ?? null }
        : kind === "rating"
          ? { ...shot, rating: confirmedVal.rating ?? shot.rating }
          : { ...shot, colorLabel: confirmedVal.colorLabel ?? null };
    if (restorePrimary && shot.rawFile && shot.rawSummary) {
      next.rawSummary = patchSummaryField(shot.rawSummary, kind, track.confirmedRaw ?? confirmedVal);
    }
    const jpgIsPrimary =
      !shot.isPair && shot.jpgFile !== null && pathsEqual(shot.primaryPath, shot.jpgFile.path);
    if ((restoreJpg || (restorePrimary && jpgIsPrimary)) && shot.jpgFile && shot.jpgSummary) {
      next.jpgSummary = patchSummaryField(shot.jpgSummary, kind, track.confirmedJpg ?? confirmedVal);
    }
    return next;
  };

  const applySingleField = (
    shot: Shot,
    kind: MutationKind,
    val: FieldValuePatch,
    mutatedPaths?: string[],
  ): Shot => {
    const primaryMutated =
      !mutatedPaths || mutatedPaths.some((p) => pathsEqual(p, shot.primaryPath));
    const jpgMutated =
      shot.jpgFile !== null &&
      (mutatedPaths
        ? mutatedPaths.some((p) => pathsEqual(p, shot.jpgFile!.path))
        : !shot.isPair && pathsEqual(shot.primaryPath, shot.jpgFile.path));

    if (shot.isPair && shot.jpgFile) {
      const { raw: baseRaw, jpg: baseJpg } = getBasePairSummaries(shot);
      const nextRaw = primaryMutated ? patchSummaryField(baseRaw, kind, val) : baseRaw;
      const nextJpg = jpgMutated ? patchSummaryField(baseJpg, kind, val) : baseJpg;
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

    const next: Shot =
      kind === "flag"
        ? { ...shot, flag: val.flag ?? null }
        : kind === "rating"
          ? { ...shot, rating: val.rating ?? shot.rating }
          : { ...shot, colorLabel: val.colorLabel ?? null };

    if (primaryMutated && shot.rawFile && shot.rawSummary) {
      next.rawSummary = patchSummaryField(shot.rawSummary, kind, val);
    }
    if (jpgMutated && shot.jpgFile && shot.jpgSummary) {
      next.jpgSummary = patchSummaryField(shot.jpgSummary, kind, val);
    }
    return next;
  };

  /**
   * Shared optimistic sidecar mutation pipeline with:
   * - sourceGeneration fencing (RS-001)
   * - per-shot, per-field versioned rollback to LAST CONFIRMED state (RS-014)
   * - post-confirm Undo/Redo stack commits so failed writes never corrupt history (RS-014)
   * - partial-commit handling for local & Immich batches (RS-011, RS-012)
   * - per-physical-file previous snapshots for accurate pair & view-mode undo (RS-015)
   * - grid & loupe selection reconciliation when mutations hide filtered shots (RS-017)
   */
  const commitSidecarMutation = async (opts: {
    kind: MutationKind;
    targets: Shot[];
    nextValues: FieldValuePatch;
    ipcInvoke: (allPaths: string[], sourceGeneration: number | null) => Promise<unknown>;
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
    if (state.loading || state.deleting) return;

    const expectedGen = state.sourceGeneration;
    const targetIdSet = new Set(targets.map((t) => t.id));
    const visibleBefore = handleFilterFallback ? getVisibleFromState(state) : [];
    const activeIdxBefore = handleFilterFallback
      ? visibleBefore.findIndex((s) => s.id === state.activeId)
      : -1;

    const metaByPrimary = new Map<
      string,
      {
        isPair: boolean;
        jpgPath: string | null;
        mutatedPrimary: boolean;
        mutatedJpg: boolean;
        confirmedRawBefore: SidecarSummary | null;
        confirmedJpgBefore: SidecarSummary | null;
      }
    >();

    const items: UndoItem[] = targets.map((s) => {
      const track = getTrack(s.primaryPath, kind, s);
      const paths = targetPathsForMutation(s, state.settings.syncJpgSidecar, kind, nextValues);
      const jpgPath = s.jpgFile?.path ?? null;
      metaByPrimary.set(s.primaryPath, {
        isPair: Boolean(s.isPair && s.jpgFile),
        jpgPath,
        mutatedPrimary: paths.some((p) => pathsEqual(p, s.primaryPath)),
        mutatedJpg: Boolean(jpgPath && paths.some((p) => pathsEqual(p, jpgPath))),
        confirmedRawBefore: track.confirmedRaw ? { ...track.confirmedRaw } : null,
        confirmedJpgBefore: track.confirmedJpg ? { ...track.confirmedJpg } : null,
      });
      return {
        shotId: s.id,
        primaryPath: s.primaryPath,
        paths,
        prevFlag: track.confirmedFlag,
        nextFlag: kind === "flag" ? (nextValues.flag ?? null) : track.confirmedFlag,
        prevRating: track.confirmedRating,
        nextRating:
          kind === "rating" ? (nextValues.rating ?? track.confirmedRating) : track.confirmedRating,
        prevColor: track.confirmedColor,
        nextColor: kind === "color" ? (nextValues.colorLabel ?? null) : track.confirmedColor,
      };
    });
    const mutatedPathsById = new Map(items.map((i) => [i.shotId, i.paths]));

    const opSeqByPrimary = new Map<string, number>();
    for (const s of targets) {
      opSeqByPrimary.set(s.primaryPath, beginFieldOp(s, kind));
    }

    const allPaths = items.flatMap((i) => i.paths);
    let newlyMarkedPaths: string[] = [];
    if (state.sourceMode === "immich") {
      const newlyFlags = state.markImmichPathsMutated(allPaths);
      newlyMarkedPaths = allPaths.filter((_, idx) => newlyFlags[idx]);
    }

    // Apply optimistic state ONLY to shots — undo/redo history is updated strictly after IPC confirms (RS-014)
    set((s) => ({
      shots: s.shots.map((x) => {
        if (!targetIdSet.has(x.id)) return x;
        return applySingleField(x, kind, nextValues, mutatedPathsById.get(x.id));
      }),
    }));

    if (handleFilterFallback) {
      const curAfter = get();
      const afterVisible = getVisibleFromState(curAfter);
      if (state.layout === "grid") {
        // RS-017: Always reconcile grid `selectedIds`/`activeId` when mutations hide shots under active filters
        const reconciled = reconcileSelectionToVisible(
          afterVisible,
          curAfter.activeId,
          curAfter.selectedIds,
          Math.max(0, activeIdxBefore),
        );
        set(reconciled);
      } else {
        const stillVisible = afterVisible.some((s) => s.id === state.activeId);
        if (!stillVisible) {
          const reconciled = reconcileSelectionToVisible(
            afterVisible,
            null,
            [],
            Math.max(0, activeIdxBefore),
          );
          set(reconciled);
          schedulePrefetch(afterVisible, reconciled.activeId);
        } else if (autoAdvance && state.settings.autoAdvance) {
          get().stepActive(1);
        }
      }
    } else if (autoAdvance && state.layout !== "grid" && state.settings.autoAdvance) {
      get().stepActive(1);
    }

    const applyFailedRollbacks = (
      entries: Array<{ primaryPath: string; restorePrimary: boolean; restoreJpg: boolean }>,
      errorMsg: string,
    ) => {
      // Fence rollback if the user switched folders/sources while this write was in flight (RS-014)
      if (get().sourceGeneration !== expectedGen) return;

      const rollbackByPrimary = new Map<
        string,
        { track: FieldTrack; restorePrimary: boolean; restoreJpg: boolean }
      >();
      for (const entry of entries) {
        const assignedSeq = opSeqByPrimary.get(entry.primaryPath);
        const track = currentFieldTrack(entry.primaryPath, kind);
        if (assignedSeq !== undefined && track && track.seq === assignedSeq) {
          rollbackByPrimary.set(entry.primaryPath, {
            track,
            restorePrimary: entry.restorePrimary,
            restoreJpg: entry.restoreJpg,
          });
        }
      }
      if (rollbackByPrimary.size === 0) {
        set({ error: errorMsg });
        return;
      }
      set((s) => ({
        shots: s.shots.map((x) => {
          const rb = rollbackByPrimary.get(x.primaryPath);
          if (!rb) return x;
          return restoreShotFromTrack(x, kind, rb.track, rb.restorePrimary, rb.restoreJpg);
        }),
        error: errorMsg,
      }));
    };

    let rawResult: unknown;
    const opQueueEpoch = queueEpoch;
    try {
      rawResult = await enqueueSidecarWrite(async () => {
        try {
          const res = await ipcInvoke(allPaths, expectedGen);
          if (isBatchResult(res)) {
            const succeededPaths = res.succeeded.map(([p]) => p);
            if (succeededPaths.length > 0) {
              clearSidecarWriteFailures(succeededPaths, opQueueEpoch);
            }
            if (res.failed.length > 0 || (res.errors && res.errors.length > 0)) {
              const errMsg = res.errors?.join("; ") || "Some metadata changes could not be saved.";
              recordSidecarWriteFailures(res.failed, errMsg, opQueueEpoch);
            }
          } else {
            clearSidecarWriteFailures(allPaths, opQueueEpoch);
          }
          return res;
        } catch (err) {
          recordSidecarWriteFailures(allPaths, String(err), opQueueEpoch);
          throw err;
        }
      });
    } catch (err) {
      if (
        state.sourceMode === "immich" &&
        newlyMarkedPaths.length > 0 &&
        get().sourceGeneration === expectedGen
      ) {
        get().unmarkImmichPathsMutated(newlyMarkedPaths);
      }
      const failedRollbacks = items.map((item) => {
        finishFieldOp(item.primaryPath, kind);
        const meta = metaByPrimary.get(item.primaryPath);
        return {
          primaryPath: item.primaryPath,
          restorePrimary: meta?.mutatedPrimary ?? true,
          restoreJpg: meta?.mutatedJpg ?? false,
        };
      });
      applyFailedRollbacks(failedRollbacks, String(err));
      return;
    }

    let succeededPathSet: Set<string> | null = null;
    let failedPathSet = new Set<string>();
    const previousByPath = new Map<string, SidecarSummary>();
    let batchErrors: string[] = [];

    if (isBatchResult(rawResult)) {
      succeededPathSet = new Set(rawResult.succeeded.map(([p]) => p));
      failedPathSet = new Set(rawResult.failed);
      for (const [p, prevSummary] of rawResult.previous ?? []) {
        previousByPath.set(p, prevSummary);
      }
      batchErrors = rawResult.errors ?? [];
    }

    if (
      state.sourceMode === "immich" &&
      failedPathSet.size > 0 &&
      newlyMarkedPaths.length > 0 &&
      get().sourceGeneration === expectedGen
    ) {
      const failedNewlyMarked = newlyMarkedPaths.filter((p) => hasPathInSet(failedPathSet, p));
      if (failedNewlyMarked.length > 0) {
        get().unmarkImmichPathsMutated(failedNewlyMarked);
      }
    }

    const confirmedItems: UndoItem[] = [];
    const failedRollbacks: Array<{
      primaryPath: string;
      restorePrimary: boolean;
      restoreJpg: boolean;
    }> = [];
    const confirmedImmichPaths: string[] = [];

    for (const item of items) {
      const meta = metaByPrimary.get(item.primaryPath)!;
      const okPaths =
        succeededPathSet === null
          ? item.paths
          : item.paths.filter((p) => hasPathInSet(succeededPathSet!, p));
      const primaryFailed = meta.mutatedPrimary && hasPathInSet(failedPathSet, item.primaryPath);
      const jpgFailed = Boolean(
        meta.isPair &&
          meta.jpgPath &&
          meta.mutatedJpg &&
          hasPathInSet(failedPathSet, meta.jpgPath),
      );
      const primarySucceeded = meta.mutatedPrimary && !primaryFailed;
      const jpgSucceeded = meta.mutatedJpg && !jpgFailed;

      if (meta.isPair) {
        if (primarySucceeded || jpgSucceeded) {
          finishFieldOp(item.primaryPath, kind, {
            raw: primarySucceeded ? nextValues : undefined,
            jpg: jpgSucceeded ? nextValues : undefined,
          });
        } else {
          finishFieldOp(item.primaryPath, kind);
        }
      } else if (!primaryFailed) {
        finishFieldOp(item.primaryPath, kind, {
          raw: meta.confirmedRawBefore ? nextValues : undefined,
          jpg: meta.confirmedJpgBefore ? nextValues : undefined,
          single: nextValues,
        });
      } else {
        finishFieldOp(item.primaryPath, kind);
      }

      if (primaryFailed || jpgFailed) {
        failedRollbacks.push({
          primaryPath: item.primaryPath,
          restorePrimary: primaryFailed,
          restoreJpg: jpgFailed,
        });
      }

      if (okPaths.length > 0) {
        confirmedImmichPaths.push(...okPaths);
        const perPath: UndoPathSnapshot[] = okPaths.map((p) => {
          const prev = previousByPath.get(p);
          const fallbackSummary = meta.isPair
            ? meta.jpgPath && pathsEqual(p, meta.jpgPath)
              ? meta.confirmedJpgBefore
              : pathsEqual(p, item.primaryPath)
                ? meta.confirmedRawBefore
                : null
            : null;
          const prevFlag = prev
            ? prev.flag
            : fallbackSummary
              ? fallbackSummary.flag
              : item.prevFlag;
          const prevRating = prev
            ? prev.rating
            : fallbackSummary
              ? fallbackSummary.rating
              : item.prevRating;
          const prevColor = prev
            ? prev.colorLabel
            : fallbackSummary
              ? fallbackSummary.colorLabel
              : item.prevColor;
          return {
            path: p,
            prevFlag,
            nextFlag: kind === "flag" ? (nextValues.flag ?? null) : prevFlag,
            prevRating,
            nextRating: kind === "rating" ? (nextValues.rating ?? prevRating) : prevRating,
            prevColor,
            nextColor: kind === "color" ? (nextValues.colorLabel ?? null) : prevColor,
          };
        });
        confirmedItems.push({
          ...item,
          paths: okPaths,
          perPath,
        });
      }
    }

    // Re-mark confirmed Immich paths so an overlapping earlier failure's unmark cannot expose them (RS-012)
    if (
      state.sourceMode === "immich" &&
      confirmedImmichPaths.length > 0 &&
      get().sourceGeneration === expectedGen
    ) {
      get().markImmichPathsMutated(confirmedImmichPaths);
    }

    if (failedRollbacks.length > 0) {
      applyFailedRollbacks(
        failedRollbacks,
        batchErrors.join("; ") || "Some metadata changes could not be saved.",
      );
    } else if (batchErrors.length > 0 && get().sourceGeneration === expectedGen) {
      set({ error: batchErrors.join("; ") });
    }

    if (confirmedItems.length > 0 && get().sourceGeneration === expectedGen) {
      set((s) => ({
        undoStack: [...s.undoStack.slice(-49), { kind, items: confirmedItems }],
        redoStack: [],
      }));
    }
  };

  const applyHistoryStep = async (direction: "undo" | "redo") => {
    const initial = get();
    if (initial.loading || initial.deleting) return;

    await enqueueSidecarWrite(async () => {
      const state = get();
      if (state.loading || state.deleting) return;

      const sourceStack = direction === "undo" ? state.undoStack : state.redoStack;
      if (sourceStack.length === 0) return;

      const entry = sourceStack[sourceStack.length - 1];
      const expectedGen = state.sourceGeneration;

      // Expand to per-physical-file snapshots so paired RAW+JPG with distinct prior values
      // and ViewMode switches (SmartPair <-> RawOnly <-> AllSeparate) stay exact (RS-015).
      const snapshots: UndoPathSnapshot[] = [];
      for (const item of entry.items) {
        if (item.perPath && item.perPath.length > 0) {
          snapshots.push(...item.perPath);
        } else {
          for (const p of item.paths) {
            snapshots.push({
              path: p,
              prevFlag: item.prevFlag,
              nextFlag: item.nextFlag,
              prevRating: item.prevRating,
              nextRating: item.nextRating,
              prevColor: item.prevColor,
              nextColor: item.nextColor,
            });
          }
        }
      }

      // RS-015: Never execute silent disk writes when ZERO shots in the active ViewMode
      // reference any file in this history entry (e.g. RAW edited in SmartPair, then switched to JpgOnly).
      const matchesAnyLoadedShot = state.shots.some((shot) =>
        snapshots.some(
          (snap) =>
            pathsEqual(shot.primaryPath, snap.path) ||
            (shot.jpgFile !== null && pathsEqual(shot.jpgFile.path, snap.path)),
        ),
      );
      if (!matchesAnyLoadedShot) {
        return;
      }

      const findPrimarySnapshotForShot = (shot: Shot): UndoPathSnapshot | undefined =>
        snapshots.find((snap) => pathsEqual(shot.primaryPath, snap.path));
      const findJpgSnapshotForShot = (shot: Shot): UndoPathSnapshot | undefined =>
        shot.isPair && shot.jpgFile
          ? snapshots.find((snap) => pathsEqual(shot.jpgFile!.path, snap.path))
          : undefined;

      const snapshotValues = (snap: UndoPathSnapshot, dir: "undo" | "redo") => ({
        flag: dir === "undo" ? snap.prevFlag : snap.nextFlag,
        rating: dir === "undo" ? snap.prevRating : snap.nextRating,
        colorLabel: dir === "undo" ? snap.prevColor : snap.nextColor,
      });

      const applyDirectionToShot = (shot: Shot, dir: "undo" | "redo"): Shot => {
        const rawSnap = findPrimarySnapshotForShot(shot);
        const jpgSnap = findJpgSnapshotForShot(shot);
        if (!rawSnap && !jpgSnap) return shot;

        if (shot.isPair && shot.jpgFile) {
          const { raw: baseRaw, jpg: baseJpg } = getBasePairSummaries(shot);
          const nextRaw = rawSnap
            ? patchSummaryField(baseRaw, entry.kind, snapshotValues(rawSnap, dir))
            : baseRaw;
          const nextJpg = jpgSnap
            ? patchSummaryField(baseJpg, entry.kind, snapshotValues(jpgSnap, dir))
            : baseJpg;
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

        if (!rawSnap) return shot;
        return applySingleField(shot, entry.kind, snapshotValues(rawSnap, dir), [rawSnap.path]);
      };

      const opSeqByPath = new Map<string, number>();
      for (const shot of state.shots) {
        const hit = findPrimarySnapshotForShot(shot) ?? findJpgSnapshotForShot(shot);
        if (hit) {
          opSeqByPath.set(shot.primaryPath, beginFieldOp(shot, entry.kind));
        }
      }

      const opQueueEpoch = queueEpoch;
      const snapshotPaths = Array.from(new Set(snapshots.map((snap) => snap.path)));
      let newlyMarkedPaths: string[] = [];
      if (state.sourceMode === "immich" && snapshotPaths.length > 0) {
        const newlyFlags = get().markImmichPathsMutated(snapshotPaths);
        newlyMarkedPaths = snapshotPaths.filter((_, idx) => newlyFlags[idx]);
      }

      // Apply optimistic UI update to shots; move undo/redo stacks strictly after IPC confirms (RS-014)
      set((s) => ({
        shots: s.shots.map((shot) => applyDirectionToShot(shot, direction)),
      }));

      const failedPaths = new Set<string>();
      const succeededPaths = new Set<string>();
      const batchErrors: string[] = [];

      const recordResult = (paths: string[], raw: unknown) => {
        if (isBatchResult(raw)) {
          for (const [p] of raw.succeeded) succeededPaths.add(p);
          for (const p of raw.failed) failedPaths.add(p);
          batchErrors.push(...(raw.errors ?? []));
        } else {
          for (const p of paths) succeededPaths.add(p);
        }
      };

      const finishAndRollbackHistory = (errorMsg: string, treatUnconfirmedAsFailed: boolean) => {
        for (const shot of state.shots) {
          if (!opSeqByPath.has(shot.primaryPath)) continue;
          const rawSnap = findPrimarySnapshotForShot(shot);
          const jpgSnap = findJpgSnapshotForShot(shot);
          const rawSucceeded =
            rawSnap !== undefined &&
            (treatUnconfirmedAsFailed
              ? hasPathInSet(succeededPaths, rawSnap.path)
              : !hasPathInSet(failedPaths, rawSnap.path));
          const jpgSucceeded =
            jpgSnap !== undefined &&
            (treatUnconfirmedAsFailed
              ? hasPathInSet(succeededPaths, jpgSnap.path)
              : !hasPathInSet(failedPaths, jpgSnap.path));

          if (shot.isPair && shot.jpgFile) {
            if (rawSucceeded || jpgSucceeded) {
              finishFieldOp(shot.primaryPath, entry.kind, {
                raw: rawSucceeded ? snapshotValues(rawSnap!, direction) : undefined,
                jpg: jpgSucceeded ? snapshotValues(jpgSnap!, direction) : undefined,
              });
            } else {
              finishFieldOp(shot.primaryPath, entry.kind);
            }
          } else if (rawSucceeded) {
            const vals = snapshotValues(rawSnap!, direction);
            finishFieldOp(shot.primaryPath, entry.kind, {
              raw: shot.rawFile ? vals : undefined,
              jpg: shot.jpgFile ? vals : undefined,
              single: vals,
            });
          } else {
            finishFieldOp(shot.primaryPath, entry.kind);
          }
        }

        // RS-014: Fence post-IPC history & shot updates against source switch
        if (get().sourceGeneration !== expectedGen) return;

        if (state.sourceMode === "immich") {
          if (newlyMarkedPaths.length > 0) {
            const failedNewlyMarked = newlyMarkedPaths.filter((p) =>
              treatUnconfirmedAsFailed
                ? !hasPathInSet(succeededPaths, p)
                : hasPathInSet(failedPaths, p),
            );
            if (failedNewlyMarked.length > 0) {
              get().unmarkImmichPathsMutated(failedNewlyMarked);
            }
          }
          if (succeededPaths.size > 0) {
            get().markImmichPathsMutated(Array.from(succeededPaths));
          }
        }

        set((s) => ({
          shots: s.shots.map((shot) => {
            const rawSnap = findPrimarySnapshotForShot(shot);
            const jpgSnap = findJpgSnapshotForShot(shot);
            const rawFailed =
              rawSnap !== undefined &&
              (treatUnconfirmedAsFailed
                ? !hasPathInSet(succeededPaths, rawSnap.path)
                : hasPathInSet(failedPaths, rawSnap.path));
            const jpgFailed =
              jpgSnap !== undefined &&
              (treatUnconfirmedAsFailed
                ? !hasPathInSet(succeededPaths, jpgSnap.path)
                : hasPathInSet(failedPaths, jpgSnap.path));
            if (!rawFailed && !jpgFailed) return shot;
            const assignedSeq = opSeqByPath.get(shot.primaryPath);
            const track = currentFieldTrack(shot.primaryPath, entry.kind);
            if (assignedSeq === undefined || !track || track.seq !== assignedSeq) {
              return shot;
            }
            return restoreShotFromTrack(shot, entry.kind, track, rawFailed, jpgFailed);
          }),
          error: errorMsg,
        }));
      };

      try {
        // Group physical paths that share the exact same target value into batched IPC calls
        if (entry.kind === "flag") {
          const groups = new Map<ImageFlag | null, string[]>();
          for (const snap of snapshots) {
            const val = direction === "undo" ? snap.prevFlag : snap.nextFlag;
            const list = groups.get(val) ?? [];
            list.push(snap.path);
            groups.set(val, list);
          }
          for (const [flag, paths] of groups) {
            const res = await invoke("set_flag", buildIpcPayload({ paths, flag }, expectedGen));
            recordResult(paths, res);
          }
        } else if (entry.kind === "rating") {
          const groups = new Map<number, string[]>();
          for (const snap of snapshots) {
            const val = direction === "undo" ? snap.prevRating : snap.nextRating;
            const list = groups.get(val) ?? [];
            list.push(snap.path);
            groups.set(val, list);
          }
          for (const [rating, paths] of groups) {
            const res = await invoke("set_rating", buildIpcPayload({ paths, rating }, expectedGen));
            recordResult(paths, res);
          }
        } else {
          const groups = new Map<string | null, string[]>();
          for (const snap of snapshots) {
            const val = direction === "undo" ? snap.prevColor : snap.nextColor;
            const list = groups.get(val) ?? [];
            list.push(snap.path);
            groups.set(val, list);
          }
          for (const [color, paths] of groups) {
            const res = await invoke(
              "set_color_label",
              buildIpcPayload({ paths, color }, expectedGen),
            );
            recordResult(paths, res);
          }
        }
      } catch (err) {
        const errMsg = String(err);
        if (succeededPaths.size > 0) {
          clearSidecarWriteFailures(Array.from(succeededPaths), opQueueEpoch);
        }
        const failedList = snapshotPaths.filter((p) => !hasPathInSet(succeededPaths, p));
        recordSidecarWriteFailures(
          failedList.length > 0 ? failedList : Array.from(failedPaths),
          errMsg,
          opQueueEpoch,
        );
        finishAndRollbackHistory(errMsg, true);
        return;
      }

      if (failedPaths.size > 0 || batchErrors.length > 0) {
        const errMsg = batchErrors.join("; ") || "Partial undo/redo failure.";
        if (succeededPaths.size > 0) {
          clearSidecarWriteFailures(Array.from(succeededPaths), opQueueEpoch);
        }
        recordSidecarWriteFailures(Array.from(failedPaths), errMsg, opQueueEpoch);
        finishAndRollbackHistory(errMsg, false);
        return;
      }

      if (succeededPaths.size > 0) {
        clearSidecarWriteFailures(Array.from(succeededPaths), opQueueEpoch);
      }

      for (const shot of state.shots) {
        if (!opSeqByPath.has(shot.primaryPath)) continue;
        const rawSnap = findPrimarySnapshotForShot(shot);
        const jpgSnap = findJpgSnapshotForShot(shot);
        if (shot.isPair && shot.jpgFile) {
          finishFieldOp(shot.primaryPath, entry.kind, {
            raw: rawSnap ? snapshotValues(rawSnap, direction) : undefined,
            jpg: jpgSnap ? snapshotValues(jpgSnap, direction) : undefined,
          });
        } else if (rawSnap) {
          const vals = snapshotValues(rawSnap, direction);
          finishFieldOp(shot.primaryPath, entry.kind, {
            raw: shot.rawFile ? vals : undefined,
            jpg: shot.jpgFile ? vals : undefined,
            single: vals,
          });
        } else {
          finishFieldOp(shot.primaryPath, entry.kind);
        }
      }

      // RS-014: Fence post-IPC history & shot updates against source switch
      if (get().sourceGeneration !== expectedGen) return;

      if (state.sourceMode === "immich" && succeededPaths.size > 0) {
        get().markImmichPathsMutated(Array.from(succeededPaths));
      }

      if (succeededPaths.size > 0) {
        set((s) => ({
          undoStack: direction === "undo" ? s.undoStack.slice(0, -1) : [...s.undoStack, entry],
          redoStack: direction === "redo" ? s.redoStack.slice(0, -1) : [...s.redoStack, entry],
        }));
        get().showToast(translate(direction === "undo" ? "toastUndo" : "toastRedo"));
      }
    });
  };

  const prepareDeleteRequest = async (targets: Shot[], autoConfirmIfDisabled: boolean) => {
    const state = get();
    if (resolvingDelete || state.loading || state.deleting || targets.length === 0) return;

    resolvingDelete = true;
    try {
      const snapshotGen = state.sourceGeneration;
      const rawPaths: string[] = [];
      for (const t of targets) {
        rawPaths.push(t.primaryPath);
        if (t.isPair && t.jpgFile) {
          rawPaths.push(t.jpgFile.path);
        }
      }

      let resolvedPaths = rawPaths;
      let extraStackMembers: TrashTargetMember[] = [];

      // RS-003: Resolve & validate Immich stack expansion BEFORE confirmation so hidden stack
      // members are always surfaced to the user and never silently trashed.
      if (state.sourceMode === "immich") {
        try {
          const resolved = await invoke<ResolvedTrashTargets | undefined>(
            "resolve_trash_targets",
            buildIpcPayload({ paths: rawPaths }, snapshotGen),
          );
          if (get().sourceGeneration !== snapshotGen || get().deleting || get().loading) return;
          if (resolved && Array.isArray(resolved.paths)) {
            resolvedPaths = resolved.paths;
            extraStackMembers = resolved.extraStackMembers ?? [];
          }
        } catch (err) {
          set({ error: String(err) });
          return;
        }
      }

      const opId = ++deleteOpCounter;
      set({
        pendingDeleteShots: targets,
        pendingDeleteExtraMembers: extraStackMembers,
        pendingDeleteResolvedPaths: resolvedPaths,
        pendingDeleteGeneration: snapshotGen,
        pendingDeleteOpId: opId,
      });

      // Always force explicit confirmation if hidden Immich stack members would be deleted (RS-003)
      const freshConfirmDelete = get().settings.confirmDelete;
      if (autoConfirmIfDisabled && !freshConfirmDelete && extraStackMembers.length === 0) {
        await get().confirmPendingDelete(opId);
      }
    } finally {
      resolvingDelete = false;
    }
  };

  return {
    setFlagForShot: async (shotId: string, nextFlag: ImageFlag | null, opts) => {
      const state = get();
      if (state.loading || state.deleting) return;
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
        ipcInvoke: (paths, gen) => invoke("set_flag", buildIpcPayload({ paths, flag: nextFlag }, gen)),
        autoAdvance: opts?.autoAdvance ?? false,
        handleFilterFallback: opts?.handleFilterFallback ?? true,
      });
    },

    setRatingForShot: async (shotId: string, rating: number) => {
      const state = get();
      if (state.loading || state.deleting) return;
      const shot = state.shots.find((s) => s.id === shotId);
      if (!shot) return;
      const nextRating = shot.rating === rating ? 0 : Math.max(0, Math.min(5, rating));
      await commitSidecarMutation({
        kind: "rating",
        targets: [shot],
        nextValues: { rating: nextRating },
        ipcInvoke: (paths, gen) =>
          invoke("set_rating", buildIpcPayload({ paths, rating: nextRating }, gen)),
      });
    },

    setFlagForPaths: async (primaryPaths: string[], nextFlag: ImageFlag | null, opts) => {
      const state = get();
      if (state.loading || state.deleting) return;
      const pathSet = new Set(primaryPaths);
      const targets = state.shots.filter((s) => pathSet.has(s.primaryPath));
      if (targets.length === 0) return;
      await commitSidecarMutation({
        kind: "flag",
        targets,
        nextValues: { flag: nextFlag },
        ipcInvoke: (paths, gen) => invoke("set_flag", buildIpcPayload({ paths, flag: nextFlag }, gen)),
        autoAdvance: opts?.autoAdvance ?? false,
        handleFilterFallback: true,
      });
    },

    rejectRestOfSeries: async (seriesId?: string) => {
      const state = get();
      if (state.loading || state.deleting) return;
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
        ipcInvoke: (paths, gen) => invoke("set_flag", buildIpcPayload({ paths, flag: "reject" }, gen)),
        handleFilterFallback: true,
      });
      get().showToast(`${toReject.length} ${translate("seriesRejectRestToastPrefix")}`);
    },

    toggleFlagForActive: async (target: ImageFlag) => {
      const state = get();
      if (state.loading || state.deleting) return;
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
        ipcInvoke: (paths, gen) => invoke("set_flag", buildIpcPayload({ paths, flag: nextFlag }, gen)),
        autoAdvance: nextFlag !== null,
        handleFilterFallback: true,
      });
    },

    clearFlagForActive: async () => {
      const state = get();
      if (state.loading || state.deleting) return;
      const ids = new Set(resolveActiveTargetIds(state));
      const targets = state.shots.filter((s) => ids.has(s.id) && s.flag !== null);
      if (targets.length === 0) return;

      await commitSidecarMutation({
        kind: "flag",
        targets,
        nextValues: { flag: null },
        ipcInvoke: (paths, gen) => invoke("set_flag", buildIpcPayload({ paths, flag: null }, gen)),
        handleFilterFallback: true,
      });
    },

    setRatingForActive: async (rating: number) => {
      const state = get();
      if (state.loading || state.deleting) return;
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
        ipcInvoke: (paths, gen) =>
          invoke("set_rating", buildIpcPayload({ paths, rating: nextRating }, gen)),
        autoAdvance: nextRating > 0,
        handleFilterFallback: true,
      });
    },

    toggleColorForActive: async (color: string) => {
      const state = get();
      if (state.loading || state.deleting) return;
      const ids = new Set(resolveActiveTargetIds(state));
      const targets = state.shots.filter((s) => ids.has(s.id));
      if (targets.length === 0) return;

      const nextColor: string | null = targets.every((s) => s.colorLabel === color) ? null : color;
      await commitSidecarMutation({
        kind: "color",
        targets,
        nextValues: { colorLabel: nextColor },
        ipcInvoke: (paths, gen) =>
          invoke("set_color_label", buildIpcPayload({ paths, color: nextColor }, gen)),
        handleFilterFallback: true,
      });
    },

    undo: () => applyHistoryStep("undo"),
    redo: () => applyHistoryStep("redo"),

    requestDeleteForActive: async () => {
      const state = get();
      if (state.loading || state.deleting) return;
      const ids = new Set(resolveActiveTargetIds(state));
      const targets = state.shots.filter((s) => ids.has(s.id));
      if (targets.length === 0) return;
      await prepareDeleteRequest(targets, true);
    },

    requestDeleteAllRejected: async () => {
      const state = get();
      if (state.loading || state.deleting) return;
      const rejected = state.shots.filter((s) => s.flag === "reject");
      if (rejected.length === 0) {
        state.showToast(translate("toastNoRejected"));
        return;
      }
      await prepareDeleteRequest(rejected, false);
    },

    cancelPendingDelete: () =>
      set({
        pendingDeleteShots: [],
        pendingDeleteExtraMembers: [],
        pendingDeleteResolvedPaths: [],
        pendingDeleteGeneration: null,
        pendingDeleteOpId: null,
      }),

    confirmPendingDelete: async (expectedOpId?: number | null) => {
      const state = get();
      const targets = state.pendingDeleteShots;
      if (targets.length === 0 || state.deleting || state.loading) return;

      // RS-016: Bind confirm callback strictly to its modal operation instance so cancelling
      // during `saveSettings` + opening a new Delete can NEVER delete the new target!
      if (
        expectedOpId !== undefined &&
        expectedOpId !== null &&
        state.pendingDeleteOpId !== expectedOpId
      ) {
        return;
      }

      // RS-001 & RS-016: Abort if active source changed since the delete modal opened
      if (
        state.pendingDeleteGeneration !== null &&
        state.pendingDeleteGeneration !== state.sourceGeneration
      ) {
        set({
          pendingDeleteShots: [],
          pendingDeleteExtraMembers: [],
          pendingDeleteResolvedPaths: [],
          pendingDeleteGeneration: null,
          pendingDeleteOpId: null,
          error: "Source changed before delete could be executed.",
        });
        return;
      }

      const expectedGen = state.sourceGeneration;
      const visibleBefore = getVisibleFromState(state);
      const activeIdxBefore = visibleBefore.findIndex((s) => s.id === state.activeId);

      const fallbackPaths: string[] = [];
      for (const t of targets) {
        fallbackPaths.push(t.primaryPath);
        if (t.isPair && t.jpgFile) {
          fallbackPaths.push(t.jpgFile.path);
        }
      }
      const pathsToTrash =
        state.pendingDeleteResolvedPaths.length > 0
          ? state.pendingDeleteResolvedPaths
          : fallbackPaths;

      set({
        deleting: true,
        pendingDeleteShots: [],
        pendingDeleteExtraMembers: [],
        pendingDeleteResolvedPaths: [],
        pendingDeleteGeneration: null,
        pendingDeleteOpId: null,
      });

      try {
        // RS-003: Pass the exact confirmed `pathsToTrash` (including any resolved stack members
        // shown in the confirmation modal); backend strictly rejects any unlisted stack member.
        const trashArgs = buildIpcPayload({ paths: pathsToTrash }, expectedGen);

        // RS-013: Serialize trash behind any pending sidecar writes so sidecars cannot race with delete
        const rawResult = await enqueueSidecarWrite(() =>
          invoke<TrashResult | string[] | undefined>("trash_files", trashArgs),
        );

        // If the user switched folders while trash was in flight, do not mutate the new folder's UI
        if (get().sourceGeneration !== expectedGen) return;

        let trashedPaths: string[] | null = null;
        let failedPaths: string[] = [];
        if (isTrashResult(rawResult)) {
          trashedPaths = rawResult.trashed;
          failedPaths = rawResult.failed;
        } else if (Array.isArray(rawResult)) {
          trashedPaths = rawResult;
        }

        const cur = get();
        const targetIdSet = new Set(targets.map((t) => t.id));
        const isPathTrashed = (p: string) =>
          trashedPaths !== null && trashedPaths.some((tp) => pathsEqual(tp, p));

        // RS-011: Remove strictly the shots whose primary path was actually trashed on disk/Immich,
        // and strip paired jpgFile if only the companion JPG was trashed while the primary remained.
        const remainingShots = cur.shots
          .filter((s) => {
            if (trashedPaths !== null) {
              return !isPathTrashed(s.primaryPath);
            }
            return !targetIdSet.has(s.id);
          })
          .map((s) => {
            if (trashedPaths !== null && s.isPair && s.jpgFile && isPathTrashed(s.jpgFile.path)) {
              return { ...s, isPair: false, jpgFile: null, previewPath: s.primaryPath };
            }
            return s;
          });
        const removedCount = cur.shots.length - remainingShots.length;

        const remainingVisible = getVisibleFromState({ ...cur, shots: remainingShots });
        const reconciled = reconcileSelectionToVisible(
          remainingVisible,
          cur.activeId,
          cur.selectedIds,
          Math.max(0, activeIdxBefore),
        );

        set({
          shots: remainingShots,
          ...reconciled,
          zoomed: false,
          ...(failedPaths.length > 0
            ? {
                error: `${translate("deletePartialFailurePrefix")} (${failedPaths.length}): ${failedPaths.join(", ")}`,
              }
            : {}),
        });
        schedulePrefetch(remainingVisible, reconciled.activeId);

        if (removedCount > 0) {
          const isImmich = cur.sourceMode === "immich";
          const singleRemoved =
            removedCount === 1
              ? (targets.find((t) => trashedPaths === null || isPathTrashed(t.primaryPath)) ??
                targets[0])
              : null;
          get().showToast(
            singleRemoved
              ? `${singleRemoved.displayName} ${translate(isImmich ? "immichToastMovedSingleSuffix" : "toastMovedSingleSuffix")}`
              : `${removedCount} ${translate(isImmich ? "immichToastMovedMultiSuffix" : "toastMovedMultiSuffix")}`,
          );
        }
      } catch (err) {
        if (get().sourceGeneration === expectedGen) {
          set({ error: String(err) });
        }
      } finally {
        set({ deleting: false });
      }
    },
  };
}
