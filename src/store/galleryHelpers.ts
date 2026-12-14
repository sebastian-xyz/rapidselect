import { invoke } from "@tauri-apps/api/core";
import {
  isImmichPath,
  pathsEqual,
  type ImageFlag,
  type RecentFolder,
  type SeriesDto,
  type SeriesFilter,
  type Shot,
  type SidecarSummary,
  type StatusFilter,
  type UiTheme,
} from "../types/gallery";
import type { GalleryState } from "./types";
import { resolveSeriesForShot, useSeriesStore, type PathSeriesRef } from "./useSeriesStore";

export function applyDomTheme(theme: UiTheme | string) {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.theme = theme === "light" ? "light" : "dark";
  }
}

export interface SeriesFilterContext {
  byId: Record<string, SeriesDto>;
  byPath: Record<string, PathSeriesRef>;
  dismissedIds: Record<string, true>;
}

export function filterShots(
  shots: Shot[],
  statusFilter: StatusFilter,
  minRating = 0,
  colorFilter: string | null = null,
  editedOnly = false,
  seriesFilter: SeriesFilter = "all",
  seriesCtx?: SeriesFilterContext,
): Shot[] {
  let pickedSeriesIds: Set<string> | null = null;
  if (seriesFilter === "unpickedSeries" && seriesCtx) {
    pickedSeriesIds = new Set<string>();
    for (const shot of shots) {
      if (shot.flag === "pick") {
        const hit = resolveSeriesForShot(
          shot,
          seriesCtx.byId,
          seriesCtx.byPath,
          seriesCtx.dismissedIds,
        );
        if (hit) pickedSeriesIds.add(hit.series.id);
      }
    }
  }

  return shots.filter((s) => {
    if (statusFilter === "picked" && s.flag !== "pick") return false;
    if (statusFilter === "rejected" && s.flag !== "reject") return false;
    if (statusFilter === "unflagged" && s.flag !== null) return false;
    if (minRating > 0 && s.rating < minRating) return false;
    if (colorFilter && s.colorLabel !== colorFilter) return false;
    if (editedOnly && !s.hasEdits) return false;
    if (seriesFilter !== "all" && seriesCtx) {
      const hit = resolveSeriesForShot(
        s,
        seriesCtx.byId,
        seriesCtx.byPath,
        seriesCtx.dismissedIds,
      );
      if (!hit || hit.series.members.length < 2) return false;
      if (seriesFilter === "hdr" && hit.series.kind !== "hdr") return false;
      if (seriesFilter === "focusStack" && hit.series.kind !== "focusStack") return false;
      if (seriesFilter === "panorama" && hit.series.kind !== "panorama") return false;
      if (seriesFilter === "unpickedSeries" && pickedSeriesIds?.has(hit.series.id)) {
        return false;
      }
    }
    return true;
  });
}

export function getVisibleFromState(
  s: {
    shots: Shot[];
    statusFilter: StatusFilter;
    minRating: number;
    colorFilter: string | null;
    editedOnly: boolean;
    seriesFilter?: SeriesFilter;
  },
  seriesCtx?: SeriesFilterContext,
): Shot[] {
  const sf = s.seriesFilter ?? "all";
  const ctx =
    sf !== "all"
      ? (seriesCtx ?? {
          byId: useSeriesStore.getState().byId,
          byPath: useSeriesStore.getState().byPath,
          dismissedIds: useSeriesStore.getState().dismissedIds,
        })
      : undefined;
  return filterShots(s.shots, s.statusFilter, s.minRating, s.colorFilter, s.editedOnly, sf, ctx);
}

export function mergePairSummaries(
  raw?: SidecarSummary | null,
  jpg?: SidecarSummary | null,
): SidecarSummary {
  return {
    flag: raw?.flag ?? jpg?.flag ?? null,
    rating: (raw?.rating ?? 0) > 0 ? (raw?.rating ?? 0) : (jpg?.rating ?? 0),
    colorLabel: raw?.colorLabel ?? jpg?.colorLabel ?? null,
    hasEdits: Boolean(raw?.hasEdits || jpg?.hasEdits),
  };
}

export function targetPathsForShot(shot: Shot, syncJpg: boolean): string[] {
  // RapidRAW reads/writes Immich "rapidraw" metadata strictly on the primary (RAW) asset
  if (isImmichPath(shot.primaryPath)) {
    return [shot.primaryPath];
  }
  if (syncJpg && shot.isPair && shot.jpgFile) {
    return [shot.primaryPath, shot.jpgFile.path];
  }
  return [shot.primaryPath];
}

export function targetPathsForMutation(
  shot: Shot,
  syncJpg: boolean,
  kind: "flag" | "rating" | "color",
  nextValues: { flag?: ImageFlag | null; rating?: number; colorLabel?: string | null },
): string[] {
  const paths = targetPathsForShot(shot, syncJpg);
  const isClearing =
    (kind === "flag" && (nextValues.flag ?? null) === null) ||
    (kind === "rating" && (nextValues.rating ?? 0) === 0) ||
    (kind === "color" && (nextValues.colorLabel ?? null) === null);

  if (isClearing && shot.isPair && shot.jpgFile) {
    const jpgPath = shot.jpgFile.path;
    const alreadyIncluded = paths.some((p) => pathsEqual(p, jpgPath));
    if (!alreadyIncluded) {
      const jpgSummary = shot.jpgSummary;
      const jpgHasField =
        kind === "flag"
          ? jpgSummary
            ? jpgSummary.flag !== null
            : !isImmichPath(shot.primaryPath)
          : kind === "rating"
            ? jpgSummary
              ? jpgSummary.rating > 0
              : !isImmichPath(shot.primaryPath)
            : jpgSummary
              ? jpgSummary.colorLabel !== null
              : !isImmichPath(shot.primaryPath);
      if (jpgHasField) {
        return [...paths, jpgPath];
      }
    }
  }

  return paths;
}

export function resolveActiveTargetIds(state: GalleryState): string[] {
  const visible = getVisibleFromState(state);
  const visibleIds = new Set(visible.map((s) => s.id));
  if (state.layout === "grid" && state.selectedIds.length > 1) {
    const filtered = state.selectedIds.filter((id) => visibleIds.has(id));
    if (filtered.length > 0) return filtered;
  }
  return state.activeId && visibleIds.has(state.activeId) ? [state.activeId] : [];
}

export interface ReconcileAlbumRemovalResult {
  shots: Shot[];
  idReplacements: Map<string, string>;
  removedIds: Set<string>;
}

/**
 * Reconciles shots after an Immich album removal where paired RAW+JPG assets may have been
 * partially removed (e.g., RAW succeeded while JPG failed with no_permission, or vice versa) (RS-039, RS-040).
 */
export function reconcileShotsAfterAlbumRemoval(
  shots: Shot[],
  succeededPaths: string[],
): ReconcileAlbumRemovalResult {
  const idReplacements = new Map<string, string>();
  const removedIds = new Set<string>();
  if (succeededPaths.length === 0) {
    return { shots, idReplacements, removedIds };
  }

  const succeededSet = new Set(succeededPaths);
  const isSucceeded = (path: string) =>
    succeededSet.has(path) || succeededPaths.some((sp) => pathsEqual(sp, path));
  const emptySummary: SidecarSummary = {
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
  };

  const nextShots: Shot[] = [];
  for (const shot of shots) {
    if (shot.isPair && shot.rawFile && shot.jpgFile) {
      const rawRemoved = isSucceeded(shot.rawFile.path);
      const jpgRemoved = isSucceeded(shot.jpgFile.path);
      if (rawRemoved && jpgRemoved) {
        removedIds.add(shot.id);
      } else if (jpgRemoved && !rawRemoved) {
        const rawSum = shot.rawSummary ?? emptySummary;
        nextShots.push({
          ...shot,
          id: shot.rawFile.path,
          displayName: shot.rawFile.fileName,
          stem: shot.rawFile.stem,
          primaryPath: shot.rawFile.path,
          previewPath: shot.rawFile.path,
          jpgFile: null,
          isPair: false,
          sizeBytes: shot.rawFile.sizeBytes,
          modifiedMs: shot.rawFile.modifiedMs,
          jpgSummary: null,
          flag: rawSum.flag,
          rating: rawSum.rating,
          colorLabel: rawSum.colorLabel,
          hasEdits: rawSum.hasEdits,
        });
        idReplacements.set(shot.id, shot.rawFile.path);
      } else if (rawRemoved && !jpgRemoved) {
        const jpgSum = shot.jpgSummary ?? emptySummary;
        nextShots.push({
          ...shot,
          id: shot.jpgFile.path,
          displayName: shot.jpgFile.fileName,
          stem: shot.jpgFile.stem,
          primaryPath: shot.jpgFile.path,
          previewPath: shot.jpgFile.path,
          rawFile: null,
          isPair: false,
          sizeBytes: shot.jpgFile.sizeBytes,
          modifiedMs: shot.jpgFile.modifiedMs,
          rawSummary: null,
          flag: jpgSum.flag,
          rating: jpgSum.rating,
          colorLabel: jpgSum.colorLabel,
          hasEdits: jpgSum.hasEdits,
        });
        idReplacements.set(shot.id, shot.jpgFile.path);
      } else {
        nextShots.push(shot);
      }
    } else if (isSucceeded(shot.primaryPath)) {
      removedIds.add(shot.id);
    } else {
      nextShots.push(shot);
    }
  }

  return { shots: nextShots, idReplacements, removedIds };
}

/** Keeps `activeId` and `selectedIds` strictly within the currently visible filtered shots (RS-017). */
export function reconcileSelectionToVisible(
  visible: Shot[],
  activeId: string | null,
  selectedIds: string[],
  fallbackIndex = 0,
): { activeId: string | null; selectedIds: string[]; compareSecondId: string | null } {
  const visibleIds = new Set(visible.map((s) => s.id));
  const activeStillVisible = activeId !== null && visibleIds.has(activeId);
  const nextActive = activeStillVisible
    ? activeId
    : visible.length > 0
      ? visible[Math.min(Math.max(0, fallbackIndex), visible.length - 1)].id
      : null;
  const survivingSelection = selectedIds.filter((id) => visibleIds.has(id));
  const nextSelected =
    survivingSelection.length > 0 ? survivingSelection : nextActive ? [nextActive] : [];
  return {
    activeId: nextActive,
    selectedIds: nextSelected,
    compareSecondId: pickCompareSecond(visible, nextActive),
  };
}

export function pickCompareSecond(visible: Shot[], activeId: string | null): string | null {
  if (visible.length <= 1 || !activeId) return null;
  const idx = visible.findIndex((s) => s.id === activeId);
  const candidate =
    idx >= 0 && idx + 1 < visible.length ? visible[idx + 1].id : (visible[0]?.id ?? null);
  return candidate !== activeId ? candidate : null;
}

// Serializes sidecar IPC writes in press order so rapid toggles never arrive out-of-order on disk
let sidecarWriteChain: Promise<unknown> = Promise.resolve();
export function enqueueSidecarWrite<T>(task: () => Promise<T>): Promise<T> {
  const next = sidecarWriteChain.then(task, task);
  sidecarWriteChain = next.catch(() => {});
  return next;
}

/** Resolves once all currently queued sidecar writes (including any enqueued during flush) have settled (RS-013, RS-047). */
export async function flushSidecarQueue(): Promise<void> {
  while (true) {
    const current = sidecarWriteChain;
    await current.catch(() => {});
    if (sidecarWriteChain === current) break;
  }
}

let prefetchTimer: ReturnType<typeof setTimeout> | null = null;
export function schedulePrefetch(shots: Shot[], activeId: string | null) {
  if (prefetchTimer !== null) globalThis.clearTimeout(prefetchTimer);
  if (!shots.length || !activeId) return;
  const idx = shots.findIndex((s) => s.id === activeId);
  if (idx < 0) return;

  const paths: string[] = [];
  for (let offset = 1; offset <= 5; offset++) {
    if (idx + offset < shots.length) paths.push(shots[idx + offset].previewPath);
  }
  for (let offset = 1; offset <= 2; offset++) {
    if (idx - offset >= 0) paths.push(shots[idx - offset].previewPath);
  }
  if (paths.length > 0) {
    prefetchTimer = globalThis.setTimeout(() => {
      void invoke("prefetch_previews", { paths });
      prefetchTimer = null;
    }, 150);
  }
}

let positionTimer: ReturnType<typeof setTimeout> | null = null;
export function schedulePositionSave(
  folderPath: string | null,
  shots: Shot[],
  activeId: string | null,
  onUpdated: (recentFolders: RecentFolder[]) => void,
) {
  if (!folderPath || !activeId) return;
  const stem = shots.find((s) => s.id === activeId)?.stem ?? null;
  if (!stem) return;
  if (positionTimer !== null) globalThis.clearTimeout(positionTimer);
  positionTimer = globalThis.setTimeout(() => {
    void invoke<RecentFolder[]>("record_folder_position", {
      folderPath,
      lastStem: stem,
    })
      .then(onUpdated)
      .catch(() => {});
    positionTimer = null;
  }, 600);
}
