import { invoke } from "@tauri-apps/api/core";
import {
  isImmichPath,
  type RecentFolder,
  type SeriesDto,
  type SeriesFilter,
  type Shot,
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

export function resolveActiveTargetIds(state: GalleryState): string[] {
  if (state.layout === "grid" && state.selectedIds.length > 1) {
    return state.selectedIds;
  }
  return state.activeId ? [state.activeId] : [];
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
