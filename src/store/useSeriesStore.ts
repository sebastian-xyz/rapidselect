import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import { enqueueSidecarWrite } from "./galleryHelpers";
import { useGalleryStore } from "./useGalleryStore";
import type {
  AppSettings,
  FilmstripStackMode,
  SeriesClustersEvent,
  SeriesConfig,
  SeriesDto,
  SeriesKind,
  SeriesOverrides,
  SeriesTagMutationResult,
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
  membershipsByPath: Record<string, PathSeriesRef[]>;
  warnings: string[];
  pendingClusterSizes: Record<string, number>;
  dismissedIds: Record<string, true>;
  sessionProfile: ShootingProfile | null;
  sessionOverrides: SeriesOverrides | null;
  pendingSetReject: PendingSetReject | null;
  lastError: string | null;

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
  dissolveSeries: (tag: string) => Promise<boolean>;
  splitSeriesAt: (leftPath: string, rightPath: string) => Promise<boolean>;
  mergeSeriesPair: (leftPath: string, rightPath: string) => Promise<boolean>;
  refreshConfirmed: () => Promise<void>;
  setPendingSetReject: (req: PendingSetReject | null) => void;
}

function originRank(dto: SeriesDto): number {
  if (dto.confirmed || dto.origin === "confirmed") return 0;
  if (dto.origin === "manualOverride") return 1;
  return 2;
}

function kindRank(kind: SeriesKind): number {
  switch (kind) {
    case "hdr":
      return 0;
    case "focusStack":
      return 1;
    case "panorama":
      return 2;
    default:
      return 3;
  }
}

function compareSeriesPriority(
  aDto: SeriesDto,
  aRef: PathSeriesRef,
  bDto: SeriesDto,
  bRef: PathSeriesRef,
): number {
  return (
    originRank(aDto) - originRank(bDto) ||
    kindRank(aDto.kind) - kindRank(bDto.kind) ||
    Number(aRef.isOutlier) - Number(bRef.isOutlier) ||
    bDto.members.length - aDto.members.length ||
    aDto.id.localeCompare(bDto.id)
  );
}

function indexSeriesList(byId: Record<string, SeriesDto>): {
  byPath: Record<string, PathSeriesRef>;
  membershipsByPath: Record<string, PathSeriesRef[]>;
} {
  const membershipsByPath: Record<string, PathSeriesRef[]> = {};
  for (const dto of Object.values(byId)) {
    dto.members.forEach((p, index) => {
      const list = (membershipsByPath[p] ??= []);
      list.push({ seriesId: dto.id, index, isOutlier: false });
    });
    for (const o of dto.outliers) {
      const list = (membershipsByPath[o] ??= []);
      if (!list.some((r) => r.seriesId === dto.id)) {
        list.push({ seriesId: dto.id, index: -1, isOutlier: true });
      }
    }
  }

  const byPath: Record<string, PathSeriesRef> = {};
  for (const [path, refs] of Object.entries(membershipsByPath)) {
    refs.sort((a, b) => compareSeriesPriority(byId[a.seriesId], a, byId[b.seriesId], b));
    byPath[path] = refs[0];
  }

  return { byPath, membershipsByPath };
}

function isTagMutationResult(value: unknown): value is SeriesTagMutationResult {
  return (
    typeof value === "object" &&
    value !== null &&
    "tag" in value &&
    "succeededPaths" in value &&
    "failedPaths" in value
  );
}

function mergeWarnings(existing: string[], incoming: string[]): string[] {
  if (incoming.length === 0) return existing;
  const seen = new Set(existing);
  const next = [...existing];
  for (const w of incoming) {
    if (w && !seen.has(w)) {
      seen.add(w);
      next.push(w);
    }
  }
  return next;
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
 * Returns all effective `SeriesDto` memberships for a shot in deterministic priority order,
 * respecting session-dismissed suggestions for unconfirmed non-`similar` series.
 */
export function resolveAllSeriesForShot(
  shot: Shot | null | undefined,
  byId: Record<string, SeriesDto>,
  membershipsByPath: Record<string, PathSeriesRef[]>,
  dismissedIds: Record<string, true>,
): { series: SeriesDto; ref: PathSeriesRef }[] {
  if (!shot) return [];
  const refs = membershipsByPath[shot.primaryPath];
  if (!refs || refs.length === 0) return [];
  const out: { series: SeriesDto; ref: PathSeriesRef }[] = [];
  for (const ref of refs) {
    const raw = byId[ref.seriesId];
    if (!raw) continue;
    if (!raw.confirmed && dismissedIds[raw.id] && raw.kind !== "similar") {
      out.push({ series: { ...raw, kind: "similar" }, ref });
    } else {
      out.push({ series: raw, ref });
    }
  }
  return out;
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
let configInvokeInFlight = false;
let queuedConfigInvoke: { profile: ShootingProfile; overrides: SeriesOverrides } | null = null;
let configInvokeSeq = 0;
let analysisStartSeq = 0;

function cancelPendingConfigFlush() {
  if (configThrottleTimer !== null) {
    globalThis.clearTimeout(configThrottleTimer);
    configThrottleTimer = null;
  }
  pendingConfigCall = null;
  queuedConfigInvoke = null;
  configInvokeInFlight = false;
  ++configInvokeSeq;
}

function flushConfigInvoke(profile: ShootingProfile, overrides: SeriesOverrides) {
  if (configInvokeInFlight) {
    queuedConfigInvoke = { profile, overrides };
    return;
  }
  configInvokeInFlight = true;
  const seq = ++configInvokeSeq;
  void Promise.resolve(
    invoke<SeriesConfig>("set_series_config", {
      profile,
      overrides,
      persist: false,
    }),
  )
    .catch(() => {})
    .finally(() => {
      if (seq !== configInvokeSeq) {
        return;
      }
      configInvokeInFlight = false;
      if (queuedConfigInvoke) {
        const next = queuedConfigInvoke;
        queuedConfigInvoke = null;
        flushConfigInvoke(next.profile, next.overrides);
      }
    });
}

export const useSeriesStore = create<SeriesStoreState>((set, get) => ({
  presets: [],
  generation: 0,
  blockedGeneration: 0,
  acceptingEvents: true,
  analyzing: false,
  byId: {},
  byPath: {},
  membershipsByPath: {},
  warnings: [],
  pendingClusterSizes: {},
  dismissedIds: {},
  sessionProfile: null,
  sessionOverrides: null,
  pendingSetReject: null,
  lastError: null,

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
      cancelPendingConfigFlush();
    }
    set((s) => ({
      blockedGeneration: Math.max(s.blockedGeneration, s.generation),
      acceptingEvents: true,
      byId: {},
      byPath: {},
      membershipsByPath: {},
      warnings: [],
      pendingClusterSizes: {},
      dismissedIds: {},
      analyzing: true,
      ...(resetSession
        ? { sessionProfile: null, sessionOverrides: null, pendingSetReject: null }
        : {}),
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
      const { byPath, membershipsByPath } = indexSeriesList(byId);
      set({
        generation: ev.generation,
        byId,
        byPath,
        membershipsByPath,
        warnings: ev.warnings ?? [],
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

    const { byPath, membershipsByPath } = indexSeriesList(byId);
    set({
      generation: ev.generation,
      byId,
      byPath,
      membershipsByPath,
      warnings:
        ev.warnings && ev.warnings.length > 0
          ? mergeWarnings(cur.warnings, ev.warnings)
          : cur.warnings,
      pendingClusterSizes: ev.done ? {} : pending,
      analyzing: ev.done ? false : cur.analyzing,
    });
  },

  reset: () => {
    ++analysisStartSeq;
    cancelPendingConfigFlush();
    set((s) => ({
      blockedGeneration: Math.max(s.blockedGeneration, s.generation),
      acceptingEvents: false,
      analyzing: false,
      byId: {},
      byPath: {},
      membershipsByPath: {},
      warnings: [],
      pendingClusterSizes: {},
      dismissedIds: {},
      sessionProfile: null,
      sessionOverrides: null,
      pendingSetReject: null,
      lastError: null,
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
    cancelPendingConfigFlush();
    set({ sessionProfile: null, sessionOverrides: null });
    flushConfigInvoke(settings.shootingProfile ?? "general", settings.seriesOverrides ?? {});
  },

  dismissSuggestion: (seriesId) => {
    set((s) => ({ dismissedIds: { ...s.dismissedIds, [seriesId]: true } }));
  },

  confirmSeries: async (kind, paths) => {
    try {
      const gen = useGalleryStore.getState().sourceGeneration;
      const args: Record<string, unknown> = { kind, paths };
      if (gen !== null) args.expectedSourceGeneration = gen;
      const res = await enqueueSidecarWrite(() =>
        invoke<SeriesTagMutationResult | string>("confirm_series", args),
      );
      if (typeof res === "string") {
        if (get().lastError !== null) {
          set({ lastError: null });
        }
        return res;
      }
      if (isTagMutationResult(res)) {
        const failedCount = res.failedPaths?.length ?? 0;
        const errors = res.errors ?? [];
        const hasFailure = failedCount > 0 || errors.length > 0;
        const errorMsg = hasFailure
          ? errors.length > 0
            ? errors.join("; ")
            : `${failedCount} path(s) failed`
          : null;
        const partialNote =
          failedCount > 0 && res.succeededPaths.length > 0
            ? [`${res.succeededPaths.length} saved, ${failedCount} failed: ${errorMsg}`]
            : [];
        set({
          warnings: mergeWarnings(get().warnings, [...(res.warnings ?? []), ...partialNote]),
          lastError: errorMsg,
        });
        return res.succeededPaths.length > 0 ? res.tag : null;
      }
      return null;
    } catch (err) {
      set({ lastError: err instanceof Error ? err.message : String(err) });
      return null;
    }
  },

  dissolveSeries: async (tag) => {
    try {
      const gen = useGalleryStore.getState().sourceGeneration;
      const args: Record<string, unknown> = { tag };
      if (gen !== null) args.expectedSourceGeneration = gen;
      const res = await enqueueSidecarWrite(() =>
        invoke<SeriesTagMutationResult | undefined>("dissolve_series", args),
      );
      if (isTagMutationResult(res)) {
        const failedCount = res.failedPaths?.length ?? 0;
        const errors = res.errors ?? [];
        const hasFailure = failedCount > 0 || errors.length > 0;
        const errorMsg = hasFailure
          ? errors.length > 0
            ? errors.join("; ")
            : `${failedCount} path(s) failed`
          : null;
        const partialNote =
          failedCount > 0 && res.succeededPaths.length > 0
            ? [`${res.succeededPaths.length} updated, ${failedCount} failed: ${errorMsg}`]
            : [];
        set({
          warnings: mergeWarnings(get().warnings, [...(res.warnings ?? []), ...partialNote]),
          lastError: errorMsg,
        });
        return !hasFailure || res.succeededPaths.length > 0;
      }
      if (get().lastError !== null) {
        set({ lastError: null });
      }
      return true;
    } catch (err) {
      set({ lastError: err instanceof Error ? err.message : String(err) });
      return false;
    }
  },

  splitSeriesAt: async (leftPath, rightPath) => {
    try {
      await invoke("split_series_at", {
        leftPath,
        rightPath,
        expectedGeneration: get().generation,
      });
      if (get().lastError !== null) {
        set({ lastError: null });
      }
      return true;
    } catch (err) {
      set({ lastError: err instanceof Error ? err.message : String(err) });
      return false;
    }
  },

  mergeSeriesPair: async (leftPath, rightPath) => {
    try {
      await invoke("merge_series_pair", {
        leftPath,
        rightPath,
        expectedGeneration: get().generation,
      });
      if (get().lastError !== null) {
        set({ lastError: null });
      }
      return true;
    } catch (err) {
      set({ lastError: err instanceof Error ? err.message : String(err) });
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
