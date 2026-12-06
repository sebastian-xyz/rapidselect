import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import type {
  AppSettings,
  FilmstripStackMode,
  SeriesClustersEvent,
  SeriesConfig,
  SeriesDto,
  SeriesKind,
  SeriesOverrides,
  SeriesUpdatedEvent,
  ShootingProfile,
  Shot,
  SortBy,
} from "../types/gallery";

export interface PathSeriesRef {
  seriesId: string;
  index: number;
  isOutlier: boolean;
}

export interface PendingSetReject {
  series: SeriesDto;
  shotId: string;
}

export type FilmstripEntry =
  | {
      kind: "single";
      shot: Shot;
      series?: SeriesDto;
      memberIdx?: number;
      isOutlier?: boolean;
      isSeriesStart?: boolean;
      isSeriesEnd?: boolean;
    }
  | {
      kind: "stack";
      series: SeriesDto;
      shots: Shot[];
      cover: Shot;
      pickedCount: number;
      rejectedCount: number;
      openCount: number;
    };

export interface SeriesStoreState {
  presets: SeriesConfig[];
  generation: number;
  blockedGeneration: number;
  acceptingEvents: boolean;
  analyzing: boolean;
  byId: Record<string, SeriesDto>;
  byPath: Record<string, PathSeriesRef>;
  pendingClusterSizes: Record<string, number>;
  dismissedIds: Record<string, true>;
  sessionProfile: ShootingProfile | null;
  sessionOverrides: SeriesOverrides | null;
  pendingSetReject: PendingSetReject | null;

  loadPresets: () => Promise<void>;
  startAnalysis: (
    focusPath: string | null,
    viewMode: string,
    resetSession?: boolean,
  ) => Promise<void>;
  applyClustersEvent: (ev: SeriesClustersEvent) => void;
  applyUpdatedEvent: (ev: SeriesUpdatedEvent) => void;
  reset: () => void;
  setSessionConfig: (profile: ShootingProfile, overrides: SeriesOverrides) => void;
  clearSessionConfig: (settings: AppSettings) => void;
  dismissSuggestion: (seriesId: string) => void;
  confirmSeries: (kind: SeriesKind, paths: string[]) => Promise<string | null>;
  dissolveSeries: (tag: string) => Promise<void>;
  splitSeriesAt: (leftPath: string, rightPath: string) => Promise<boolean>;
  mergeSeriesPair: (leftPath: string, rightPath: string) => Promise<boolean>;
  refreshConfirmed: () => Promise<void>;
  setPendingSetReject: (req: PendingSetReject | null) => void;
}

function indexSeriesList(byId: Record<string, SeriesDto>): Record<string, PathSeriesRef> {
  const byPath: Record<string, PathSeriesRef> = {};
  // Index auto series first, then confirmed HDR/Stack sets so confirmed sets win primary lookup
  const all = Object.values(byId).sort((a, b) => Number(a.confirmed) - Number(b.confirmed));
  for (const dto of all) {
    dto.members.forEach((p, index) => {
      byPath[p] = { seriesId: dto.id, index, isOutlier: false };
    });
    for (const o of dto.outliers) {
      if (!byPath[o]) {
        byPath[o] = { seriesId: dto.id, index: -1, isOutlier: true };
      }
    }
  }
  return byPath;
}

/**
 * Picks the best representative cover shot for a collapsed stack card:
 * picked -> highest stars -> sharpest detected member -> first shot.
 */
export function pickSeriesCoverShot(shots: Shot[], series?: SeriesDto | null): Shot {
  let best = shots[0];
  let bestScore = -1000;
  const sharpestPath = series?.sharpestMember ?? null;
  for (const s of shots) {
    const sharpestBonus = sharpestPath && s.primaryPath === sharpestPath ? 0.5 : 0;
    const score =
      (s.flag === "pick" ? 100 : s.flag === "reject" ? -10 : 0) + s.rating + sharpestBonus;
    if (score > bestScore) {
      bestScore = score;
      best = s;
    }
  }
  return best;
}

/** Returns the effective `SeriesDto` for a shot, respecting session-dismissed suggestions. */
export function resolveSeriesForShot(
  shot: Shot | null | undefined,
  byId: Record<string, SeriesDto>,
  byPath: Record<string, PathSeriesRef>,
  dismissedIds: Record<string, true>,
): { series: SeriesDto; ref: PathSeriesRef } | null {
  if (!shot) return null;
  const ref = byPath[shot.primaryPath];
  if (!ref) return null;
  const raw = byId[ref.seriesId];
  if (!raw) return null;
  if (!raw.confirmed && dismissedIds[raw.id] && raw.kind !== "similar") {
    return { series: { ...raw, kind: "similar" }, ref };
  }
  return { series: raw, ref };
}

/**
 * Projects `visible` shots into Filmstrip items (single cards + collapsed stacks).
 *
 * Only collapses contiguous visible runs belonging to the same series (never breaks `sizeDesc` sorting),
 * and automatically expands the series containing `activeId` in place!
 */
export function buildFilmstripEntries(
  visible: Shot[],
  byId: Record<string, SeriesDto>,
  byPath: Record<string, PathSeriesRef>,
  dismissedIds: Record<string, true>,
  activeId: string | null,
  stackMode: FilmstripStackMode,
  sortBy: SortBy,
): FilmstripEntry[] {
  const canCollapse = stackMode === "collapsed" && sortBy !== "sizeDesc";
  const entries: FilmstripEntry[] = [];

  let i = 0;
  while (i < visible.length) {
    const first = visible[i];
    const resolved = resolveSeriesForShot(first, byId, byPath, dismissedIds);

    if (!resolved || (resolved.series.members.length < 2 && !resolved.series.orphaned)) {
      entries.push({ kind: "single", shot: first });
      i++;
      continue;
    }

    const seriesId = resolved.series.id;
    let j = i + 1;
    while (j < visible.length) {
      const nextRes = resolveSeriesForShot(visible[j], byId, byPath, dismissedIds);
      if (!nextRes || nextRes.series.id !== seriesId) break;
      j++;
    }

    const run = visible.slice(i, j);
    const containsActive = run.some((s) => s.id === activeId);

    if (canCollapse && run.length >= 2 && !containsActive) {
      let pickedCount = 0;
      let rejectedCount = 0;
      for (const s of run) {
        if (s.flag === "pick") pickedCount++;
        else if (s.flag === "reject") rejectedCount++;
      }
      entries.push({
        kind: "stack",
        series: resolved.series,
        shots: run,
        cover: pickSeriesCoverShot(run, resolved.series),
        pickedCount,
        rejectedCount,
        openCount: run.length - pickedCount - rejectedCount,
      });
    } else {
      run.forEach((shot, runIdx) => {
        const ref = byPath[shot.primaryPath];
        entries.push({
          kind: "single",
          shot,
          series: resolved.series,
          memberIdx: ref?.index ?? runIdx,
          isOutlier: ref?.isOutlier ?? false,
          isSeriesStart: runIdx === 0,
          isSeriesEnd: runIdx === run.length - 1,
        });
      });
    }

    i = j;
  }

  return entries;
}

/**
 * Computes the next/previous unit target shot ID for `Ctrl/Cmd + ←/→` navigation
 * (jumps from series to series / single shot, landing on each stack's cover shot).
 */
export function findNextSeriesUnitShotId(
  visible: Shot[],
  activeId: string | null,
  byId: Record<string, SeriesDto>,
  byPath: Record<string, PathSeriesRef>,
  dismissedIds: Record<string, true>,
  delta: -1 | 1,
): string | null {
  if (visible.length === 0) return null;

  // Group visible shots into contiguous series/single units
  const units: { shots: Shot[]; cover: Shot }[] = [];
  let i = 0;
  while (i < visible.length) {
    const res = resolveSeriesForShot(visible[i], byId, byPath, dismissedIds);
    if (!res || res.series.members.length < 2) {
      units.push({ shots: [visible[i]], cover: visible[i] });
      i++;
      continue;
    }
    const sid = res.series.id;
    let j = i + 1;
    while (j < visible.length) {
      const next = resolveSeriesForShot(visible[j], byId, byPath, dismissedIds);
      if (!next || next.series.id !== sid) break;
      j++;
    }
    const run = visible.slice(i, j);
    units.push({ shots: run, cover: pickSeriesCoverShot(run, res.series) });
    i = j;
  }

  if (units.length === 0) return null;
  const curUnitIdx = units.findIndex((u) => u.shots.some((s) => s.id === activeId));
  const nextUnitIdx =
    curUnitIdx < 0
      ? 0
      : Math.max(0, Math.min(units.length - 1, curUnitIdx + delta));
  return units[nextUnitIdx]?.cover.id ?? null;
}

let configThrottleTimer: ReturnType<typeof setTimeout> | null = null;
let pendingConfigCall: { profile: ShootingProfile; overrides: SeriesOverrides } | null = null;
let analysisStartSeq = 0;

function cancelPendingConfigInvoke() {
  if (configThrottleTimer !== null) {
    globalThis.clearTimeout(configThrottleTimer);
    configThrottleTimer = null;
    pendingConfigCall = null;
  }
}

function flushConfigInvoke(profile: ShootingProfile, overrides: SeriesOverrides) {
  void invoke<SeriesConfig>("set_series_config", {
    profile,
    overrides,
    persist: false,
  }).catch(() => {});
}

export const useSeriesStore = create<SeriesStoreState>((set, get) => ({
  presets: [],
  generation: 0,
  blockedGeneration: 0,
  acceptingEvents: true,
  analyzing: false,
  byId: {},
  byPath: {},
  pendingClusterSizes: {},
  dismissedIds: {},
  sessionProfile: null,
  sessionOverrides: null,
  pendingSetReject: null,

  loadPresets: async () => {
    try {
      const presets = await invoke<SeriesConfig[]>("get_series_presets");
      set({ presets });
    } catch {
      // Ignore outside Tauri
    }
  },

  startAnalysis: async (focusPath, viewMode, resetSession = false) => {
    const seq = ++analysisStartSeq;
    if (resetSession) {
      cancelPendingConfigInvoke();
    }
    set((s) => ({
      blockedGeneration: Math.max(s.blockedGeneration, s.generation),
      acceptingEvents: true,
      byId: {},
      byPath: {},
      pendingClusterSizes: {},
      dismissedIds: {},
      analyzing: true,
      ...(resetSession ? { sessionProfile: null, sessionOverrides: null } : {}),
    }));
    try {
      const generation = await invoke<number>("analyze_series", {
        focusPath,
        viewMode,
        resetConfig: resetSession,
      });
      if (seq !== analysisStartSeq) {
        // Cancelled by a later `reset()` or `startAnalysis()` while invoke was in-flight
        set((s) => ({
          generation: Math.max(s.generation, generation),
          blockedGeneration: Math.max(s.blockedGeneration, generation),
        }));
        return;
      }
      set((s) => ({ generation: Math.max(s.generation, generation) }));
    } catch {
      if (seq === analysisStartSeq) {
        set({ analyzing: false });
      }
    }
  },

  applyClustersEvent: (ev) => {
    const cur = get();
    if (!cur.acceptingEvents || ev.generation <= cur.blockedGeneration || ev.generation < cur.generation) {
      return;
    }
    set({
      generation: ev.generation,
      pendingClusterSizes: ev.clusterSizes,
      analyzing: ev.totalClusters > 0,
    });
  },

  applyUpdatedEvent: (ev) => {
    const cur = get();
    if (!cur.acceptingEvents || ev.generation <= cur.blockedGeneration || ev.generation < cur.generation) {
      return;
    }

    if (ev.replaceAll) {
      const byId: Record<string, SeriesDto> = {};
      for (const dto of ev.series) {
        byId[dto.id] = dto;
      }
      set({
        generation: ev.generation,
        byId,
        byPath: indexSeriesList(byId),
        pendingClusterSizes: ev.done ? {} : cur.pendingClusterSizes,
        analyzing: !ev.done,
      });
      return;
    }

    const clusterSet = new Set(ev.clusterPaths);
    const byId: Record<string, SeriesDto> = {};

    // Keep entries outside the updated cluster (and always preserve confirmed sets unless replaced)
    for (const [id, existing] of Object.entries(cur.byId)) {
      if (existing.confirmed) {
        byId[id] = existing;
        continue;
      }
      const touchesCluster = existing.members.some((p) => clusterSet.has(p));
      if (!touchesCluster) {
        byId[id] = existing;
      }
    }
    for (const dto of ev.series) {
      byId[dto.id] = dto;
    }

    const pending = { ...cur.pendingClusterSizes };
    for (const p of ev.clusterPaths) {
      delete pending[p];
    }

    set({
      generation: ev.generation,
      byId,
      byPath: indexSeriesList(byId),
      pendingClusterSizes: ev.done ? {} : pending,
      analyzing: ev.done ? false : cur.analyzing,
    });
  },

  reset: () => {
    ++analysisStartSeq;
    cancelPendingConfigInvoke();
    set((s) => ({
      blockedGeneration: Math.max(s.blockedGeneration, s.generation),
      acceptingEvents: false,
      analyzing: false,
      byId: {},
      byPath: {},
      pendingClusterSizes: {},
      dismissedIds: {},
      sessionProfile: null,
      sessionOverrides: null,
      pendingSetReject: null,
    }));
  },

  setSessionConfig: (profile, overrides) => {
    set({ sessionProfile: profile, sessionOverrides: overrides });
    pendingConfigCall = { profile, overrides };
    if (configThrottleTimer === null) {
      flushConfigInvoke(profile, overrides);
      pendingConfigCall = null;
      configThrottleTimer = globalThis.setTimeout(() => {
        configThrottleTimer = null;
        if (pendingConfigCall) {
          const next = pendingConfigCall;
          pendingConfigCall = null;
          flushConfigInvoke(next.profile, next.overrides);
        }
      }, 50);
    }
  },

  clearSessionConfig: (settings) => {
    set({ sessionProfile: null, sessionOverrides: null });
    flushConfigInvoke(settings.shootingProfile ?? "general", settings.seriesOverrides ?? {});
  },

  dismissSuggestion: (seriesId) => {
    set((s) => ({ dismissedIds: { ...s.dismissedIds, [seriesId]: true } }));
  },

  confirmSeries: async (kind, paths) => {
    try {
      return await invoke<string>("confirm_series", { kind, paths });
    } catch {
      return null;
    }
  },

  dissolveSeries: async (tag) => {
    await invoke("dissolve_series", { tag });
  },

  splitSeriesAt: async (leftPath, rightPath) => {
    try {
      await invoke("split_series_at", { leftPath, rightPath });
      return true;
    } catch {
      return false;
    }
  },

  mergeSeriesPair: async (leftPath, rightPath) => {
    try {
      await invoke("merge_series_pair", { leftPath, rightPath });
      return true;
    } catch {
      return false;
    }
  },

  refreshConfirmed: async () => {
    try {
      await invoke("refresh_confirmed_series");
    } catch {
      // Ignore outside Tauri
    }
  },

  setPendingSetReject: (pendingSetReject) => set({ pendingSetReject }),
}));
