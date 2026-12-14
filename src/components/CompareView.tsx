import { useEffect, useMemo, useRef, useState } from "react";
import {
  Ban,
  ChevronLeft,
  ChevronRight,
  Columns2,
  Crosshair,
  Flag,
  LayoutGrid,
  Sparkles,
  Star,
  ZoomIn,
  ZoomOut,
} from "lucide-react";
import { useGalleryStore, useVisibleShots } from "../store/useGalleryStore";
import { resolveSeriesForShot, useSeriesStore } from "../store/useSeriesStore";
import {
  progressiveCacheKey,
  useProgressiveImage,
  type ProgressiveTargetKind,
} from "../hooks/useProgressiveImage";
import { useT } from "../i18n";
import { formatEvOffset, getSeriesStyle } from "../utils/seriesStyle";
import { mediaUrl, type Shot } from "../types/gallery";

const SERIES_PAGE_SIZE = 9;
const COMPARE_KEY_PAN_STEP = 80;
const compareImageCache = new Set<string>();

/**
 * Resolves the candidate right-pane list and the effective index of the currently
 * displayed right shot (falling back to the same neighbor rule as `resolveComparePair`
 * when `rightId` is stale or missing).
 */
export function resolveEffectiveRightIndex(
  visible: Shot[],
  leftId: string | null,
  rightId: string | null,
): { candidates: Shot[]; effectiveRightIdx: number } {
  const candidates = visible.filter((s) => s.id !== leftId);
  if (candidates.length === 0) {
    return { candidates, effectiveRightIdx: -1 };
  }

  const explicitIdx = rightId ? candidates.findIndex((s) => s.id === rightId) : -1;
  if (explicitIdx >= 0) {
    return { candidates, effectiveRightIdx: explicitIdx };
  }

  const foundLeftIdx = leftId ? visible.findIndex((s) => s.id === leftId) : -1;
  const leftIdx = foundLeftIdx >= 0 ? foundLeftIdx : 0;
  const fallbackShot = visible[leftIdx + 1] ?? visible[leftIdx - 1] ?? null;
  const fallbackIdx = fallbackShot ? candidates.findIndex((s) => s.id === fallbackShot.id) : 0;
  return { candidates, effectiveRightIdx: fallbackIdx >= 0 ? fallbackIdx : 0 };
}

/** Clamps keyboard pan offsets in Compare zoom (scale 2.4x) so all 4 edges stay reachable. */
function clampComparePan(
  x: number,
  y: number,
  containerWidth: number,
  containerHeight: number,
): { x: number; y: number } {
  const maxX = Math.max(80, Math.round(containerWidth * 0.7 + 80));
  const maxY = Math.max(80, Math.round(containerHeight * 0.7 + 80));
  return {
    x: Math.max(-maxX, Math.min(maxX, x)),
    y: Math.max(-maxY, Math.min(maxY, y)),
  };
}

/**
 * Resolves the two-pane compare pair while strictly enforcing `leftShot.id !== rightShot.id`:
 * - 0 visible shots -> `{ leftShot: null, rightShot: null }`
 * - 1 visible shot -> `{ leftShot: visible[0], rightShot: null }`
 * - >= 2 visible shots -> `rightShot` is guaranteed distinct from `leftShot`.
 */
export function resolveComparePair(
  visible: Shot[],
  activeId: string | null,
  compareSecondId: string | null,
): { leftShot: Shot | null; rightShot: Shot | null } {
  if (visible.length === 0) {
    return { leftShot: null, rightShot: null };
  }
  const foundLeftIdx = activeId ? visible.findIndex((s) => s.id === activeId) : -1;
  const leftIdx = foundLeftIdx >= 0 ? foundLeftIdx : 0;
  const leftShot = visible[leftIdx];

  if (visible.length === 1) {
    return { leftShot, rightShot: null };
  }

  const explicitRight = compareSecondId
    ? visible.find((s) => s.id === compareSecondId && s.id !== leftShot.id)
    : undefined;
  const fallbackRight = visible[leftIdx + 1] ?? visible[leftIdx - 1] ?? null;

  return { leftShot, rightShot: explicitRight ?? fallbackRight };
}

/**
 * Steps the right compare pane forward/backward through visible shots while skipping `leftId`,
 * so stepping can never land on the same photo shown in the left pane.
 */
export function stepCompareRightId(
  visible: Shot[],
  leftId: string | null,
  currentRightId: string | null,
  delta: number,
): string | null {
  const candidates = visible.filter((s) => s.id !== leftId);
  if (candidates.length === 0) return null;

  const curIdx = currentRightId ? candidates.findIndex((s) => s.id === currentRightId) : -1;
  if (curIdx >= 0) {
    const nextIdx = Math.max(0, Math.min(candidates.length - 1, curIdx + delta));
    return candidates[nextIdx].id;
  }

  const rawIdx = currentRightId ? visible.findIndex((s) => s.id === currentRightId) : -1;
  if (rawIdx >= 0) {
    let beforeCount = 0;
    for (let i = 0; i < rawIdx; i++) {
      if (visible[i].id !== leftId) beforeCount++;
    }
    const offset = delta > 0 ? beforeCount + delta - 1 : beforeCount + delta;
    const nextIdx = Math.max(0, Math.min(candidates.length - 1, offset));
    return candidates[nextIdx].id;
  }

  const { effectiveRightIdx } = resolveEffectiveRightIndex(visible, leftId, currentRightId);
  const baseIdx = effectiveRightIdx >= 0 ? effectiveRightIdx : 0;
  const nextIdx = Math.max(0, Math.min(candidates.length - 1, baseIdx + delta));
  return candidates[nextIdx].id;
}

/**
 * Selects the rendered image kind for `CompareImage`.
 * Never returns `"preview"` before `isReady` is true for `(path, "preview")`;
 * falls back to cached `"thumb"` when available, otherwise `"strip"`.
 */
export function resolveCompareImageKind(
  targetKind: ProgressiveTargetKind,
  isReady: boolean,
  path: string,
  cacheSet?: ReadonlySet<string>,
): "strip" | "thumb" | "preview" {
  if (isReady) return targetKind;
  if (targetKind === "preview" && cacheSet?.has(progressiveCacheKey("thumb", path))) {
    return "thumb";
  }
  return "strip";
}

function CompareImage({
  path,
  alt,
  zoomed,
  pan,
  alignPct,
  dragging,
  preferPreview,
}: {
  path: string;
  alt: string;
  zoomed: boolean;
  pan: { x: number; y: number };
  alignPct?: [number, number];
  dragging: boolean;
  preferPreview: boolean;
}) {
  const targetKind: ProgressiveTargetKind = preferPreview || zoomed ? "preview" : "thumb";
  const { isReady } = useProgressiveImage({
    path,
    targetKind,
    rapidScrubDelayMs: 60,
    maxRetries: 2,
    cacheSet: compareImageCache,
  });

  const renderKind = resolveCompareImageKind(targetKind, isReady, path, compareImageCache);
  const ax = alignPct?.[0] ?? 0;
  const ay = alignPct?.[1] ?? 0;

  return (
    <img
      src={mediaUrl(renderKind, path)}
      alt={alt}
      draggable={false}
      style={
        zoomed
          ? {
              transform: `translate3d(${pan.x}px, ${pan.y}px, 0) scale(2.4) translate(${ax}%, ${ay}%)`,
              transition: dragging ? "none" : "transform 100ms ease-out",
            }
          : undefined
      }
      className="max-w-full max-h-full object-contain select-none"
    />
  );
}

export function CompareView() {
  const t = useT();
  const activeId = useGalleryStore((s) => s.activeId);
  const compareSecondId = useGalleryStore((s) => s.compareSecondId);
  const zoomed = useGalleryStore((s) => s.zoomed);
  const seriesEnabled = useGalleryStore((s) => s.settings.seriesEnabled ?? true);

  const setActiveId = useGalleryStore((s) => s.setActiveId);
  const setCompareSecondId = useGalleryStore((s) => s.setCompareSecondId);
  const setFlagForShot = useGalleryStore((s) => s.setFlagForShot);
  const setRatingForShot = useGalleryStore((s) => s.setRatingForShot);
  const rejectRestOfSeries = useGalleryStore((s) => s.rejectRestOfSeries);
  const setZoomed = useGalleryStore((s) => s.setZoomed);

  const byId = useSeriesStore((s) => s.byId);
  const byPath = useSeriesStore((s) => s.byPath);
  const dismissedIds = useSeriesStore((s) => s.dismissedIds);

  const visible = useVisibleShots();
  const { leftShot, rightShot } = useMemo(
    () => resolveComparePair(visible, activeId, compareSecondId),
    [visible, activeId, compareSecondId],
  );
  const { candidates: rightCandidates, effectiveRightIdx } = useMemo(
    () => resolveEffectiveRightIndex(visible, leftShot?.id ?? null, rightShot?.id ?? null),
    [visible, leftShot?.id, rightShot?.id],
  );
  const canStepRightPrev = rightCandidates.length > 1 && effectiveRightIdx > 0;
  const canStepRightNext =
    rightCandidates.length > 1 &&
    effectiveRightIdx >= 0 &&
    effectiveRightIdx < rightCandidates.length - 1;

  const activeSeries = useMemo(() => {
    if (!seriesEnabled || !leftShot) return null;
    const hit = resolveSeriesForShot(leftShot, byId, byPath, dismissedIds);
    return hit && hit.series.members.length >= 2 ? hit.series : null;
  }, [byId, byPath, dismissedIds, leftShot, seriesEnabled]);

  const seriesShots = useMemo(() => {
    if (!activeSeries) return [];
    const byPrimary = new Map(visible.map((s) => [s.primaryPath, s]));
    return activeSeries.members
      .map((p) => byPrimary.get(p))
      .filter((s): s is Shot => Boolean(s));
  }, [activeSeries, visible]);

  const canShowSeriesMode = activeSeries !== null && seriesShots.length >= 2;
  const [preferTwoPane, setPreferTwoPane] = useState(false);
  const [autoAlign, setAutoAlign] = useState(true);
  const [page, setPage] = useState(0);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [dragging, setDragging] = useState(false);
  const dragStartRef = useRef({ x: 0, y: 0, panX: 0, panY: 0 });

  const hasMemberShifts = useMemo(() => {
    const shifts = activeSeries?.memberShifts;
    if (!shifts) return false;
    return Object.values(shifts).some(([dx, dy]) => Math.abs(dx) > 0.002 || Math.abs(dy) > 0.002);
  }, [activeSeries]);

  const refShift = useMemo<[number, number]>(() => {
    if (!activeSeries?.memberShifts || !leftShot) return [0, 0];
    return activeSeries.memberShifts[leftShot.primaryPath] ?? [0, 0];
  }, [activeSeries, leftShot]);

  const alignPctFor = (shot: Shot): [number, number] | undefined => {
    if (!zoomed || !autoAlign || !activeSeries?.memberShifts) return undefined;
    const shift = activeSeries.memberShifts[shot.primaryPath];
    if (!shift) return undefined;
    const clampShift = (v: number) => Math.max(-0.35, Math.min(0.35, v));
    const dx = clampShift(shift[0] - refShift[0]);
    const dy = clampShift(shift[1] - refShift[1]);
    return [-dx * 100, -dy * 100];
  };

  // Reset pagination when switching to another series
  useEffect(() => {
    setPage(0);
    setPan({ x: 0, y: 0 });
  }, [activeSeries?.id]);

  // Keep page synced with active shot inside paginated series
  useEffect(() => {
    if (!canShowSeriesMode || preferTwoPane || !activeId) return;
    const idx = seriesShots.findIndex((s) => s.id === activeId);
    if (idx >= 0) {
      setPage(Math.floor(idx / SERIES_PAGE_SIZE));
    }
  }, [activeId, canShowSeriesMode, preferTwoPane, seriesShots]);

  const stepRight = (delta: number) => {
    const nextId = stepCompareRightId(
      visible,
      leftShot?.id ?? null,
      rightShot?.id ?? null,
      delta,
    );
    if (nextId !== null) {
      setCompareSecondId(nextId);
    }
  };

  const handleViewportKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (e.target !== e.currentTarget || e.ctrlKey || e.metaKey || e.altKey) return;
    if (!zoomed) {
      if (e.key === "Enter") {
        e.preventDefault();
        e.nativeEvent.stopPropagation();
        setPan({ x: 0, y: 0 });
        setZoomed(true);
      }
      return;
    }

    const step = e.shiftKey ? COMPARE_KEY_PAN_STEP * 2 : COMPARE_KEY_PAN_STEP;
    const rect = e.currentTarget.getBoundingClientRect();
    let nextPan: { x: number; y: number } | null = null;
    if (e.key === "ArrowLeft") nextPan = { x: pan.x + step, y: pan.y };
    else if (e.key === "ArrowRight") nextPan = { x: pan.x - step, y: pan.y };
    else if (e.key === "ArrowUp") nextPan = { x: pan.x, y: pan.y + step };
    else if (e.key === "ArrowDown") nextPan = { x: pan.x, y: pan.y - step };
    else if (e.key === "Home") nextPan = { x: 0, y: 0 };

    if (!nextPan) return;
    e.preventDefault();
    e.stopPropagation();
    e.nativeEvent.stopPropagation();
    setPan(clampComparePan(nextPan.x, nextPan.y, rect.width, rect.height));
  };

  const inSeriesGrid = canShowSeriesMode && !preferTwoPane && activeSeries !== null;
  const totalPages = inSeriesGrid ? Math.ceil(seriesShots.length / SERIES_PAGE_SIZE) : 1;
  const pageShots = inSeriesGrid
    ? seriesShots.slice(page * SERIES_PAGE_SIZE, (page + 1) * SERIES_PAGE_SIZE)
    : [];

  const gridColsClass =
    pageShots.length <= 2
      ? "grid-cols-2"
      : pageShots.length <= 4
        ? "grid-cols-2"
        : "grid-cols-3";

  const renderHeaderBar = () => {
    if (!canShowSeriesMode || !activeSeries) return null;
    const style = getSeriesStyle(activeSeries.kind);
    const showRejectRest = !activeSeries.confirmed;

    return (
      <div className="h-9 shrink-0 px-3 bg-[#16161b] border-b border-zinc-800 flex items-center justify-between gap-2 text-xs">
        <div className="flex items-center gap-2 min-w-0">
          <div className="flex items-center bg-zinc-900 p-0.5 rounded-md border border-zinc-800">
            <button
              type="button"
              onClick={() => setPreferTwoPane(false)}
              aria-pressed={!preferTwoPane}
              className={`flex items-center gap-1 px-2 py-0.5 rounded text-[11px] font-medium cursor-pointer ${
                !preferTwoPane ? "bg-zinc-700 text-white" : "text-zinc-400 hover:text-zinc-200"
              }`}
            >
              <LayoutGrid className="w-3 h-3" />
              <span>
                {t("seriesCompareTabSeries")} ({seriesShots.length})
              </span>
            </button>
            <button
              type="button"
              onClick={() => setPreferTwoPane(true)}
              aria-pressed={preferTwoPane}
              className={`flex items-center gap-1 px-2 py-0.5 rounded text-[11px] font-medium cursor-pointer ${
                preferTwoPane ? "bg-zinc-700 text-white" : "text-zinc-400 hover:text-zinc-200"
              }`}
            >
              <Columns2 className="w-3 h-3" />
              <span>{t("seriesCompareTabTwo")}</span>
            </button>
          </div>

          <span className={`px-2 py-0.5 rounded border text-[10px] font-medium ${style.pill}`}>
            {t(style.labelKey)}
          </span>
        </div>

        <div className="flex items-center gap-2 shrink-0">
          {inSeriesGrid && totalPages > 1 && (
            <div className="flex items-center gap-1 text-[11px] text-zinc-400">
              <button
                type="button"
                disabled={page === 0}
                onClick={() => setPage((p) => Math.max(0, p - 1))}
                aria-label="Previous series page"
                className="p-1 rounded hover:bg-zinc-800 disabled:opacity-35 disabled:cursor-not-allowed cursor-pointer"
              >
                <ChevronLeft className="w-3.5 h-3.5" />
              </button>
              <span className="tabular-nums">
                {page + 1}/{totalPages}
              </span>
              <button
                type="button"
                disabled={page >= totalPages - 1}
                onClick={() => setPage((p) => Math.min(totalPages - 1, p + 1))}
                aria-label="Next series page"
                className="p-1 rounded hover:bg-zinc-800 disabled:opacity-35 disabled:cursor-not-allowed cursor-pointer"
              >
                <ChevronRight className="w-3.5 h-3.5" />
              </button>
            </div>
          )}

          {inSeriesGrid && showRejectRest && (
            <button
              type="button"
              onClick={() => void rejectRestOfSeries(activeSeries.id)}
              className="flex items-center gap-1 px-2.5 py-1 rounded-md bg-rose-500/15 border border-rose-500/40 text-rose-300 hover:bg-rose-500/25 text-[11px] font-medium cursor-pointer"
            >
              <Ban className="w-3 h-3" />
              <span>{t("seriesRejectRest")}</span>
            </button>
          )}
        </div>
      </div>
    );
  };

  const renderPane = (shot: Shot | null, label: string, isRight: boolean) => {
    if (!shot) {
      return (
        <div className="flex-1 flex items-center justify-center text-zinc-500 text-sm">
          {t("compareNoSecond")}
        </div>
      );
    }

    return (
      <div className="flex-1 min-w-0 flex flex-col border-r last:border-r-0 border-zinc-800/80 relative">
        <div className="h-9 shrink-0 px-3 bg-[#16161b] border-b border-zinc-800/80 flex items-center justify-between text-xs">
          <div className="flex items-center gap-2 min-w-0">
            <span className="text-[10px] uppercase tracking-wider text-zinc-500 font-semibold">
              {label}
            </span>
            <span className="font-mono text-zinc-200 truncate">{shot.displayName}</span>
            {activeSeries?.sharpestMember === shot.primaryPath && (
              <span
                title={t("seriesSharpestTooltip")}
                className="inline-flex items-center gap-0.5 px-1.5 py-0.2 rounded bg-emerald-500/20 border border-emerald-500/40 text-emerald-300 text-[10px] font-medium shrink-0"
              >
                <Sparkles className="w-2.5 h-2.5" />
                <span>{t("seriesSharpestBadge")}</span>
              </span>
            )}
          </div>

          <div className="flex items-center gap-1.5 shrink-0">
            {isRight && (
              <div className="flex items-center gap-0.5 mr-1">
                <button
                  type="button"
                  disabled={!canStepRightPrev}
                  onClick={() => stepRight(-1)}
                  title={t("comparePrevRight")}
                  aria-label={t("comparePrevRight")}
                  className="p-1 rounded hover:bg-zinc-800 text-zinc-400 hover:text-white disabled:opacity-35 disabled:cursor-not-allowed cursor-pointer"
                >
                  <ChevronLeft className="w-3.5 h-3.5" />
                </button>
                <button
                  type="button"
                  disabled={!canStepRightNext}
                  onClick={() => stepRight(1)}
                  title={t("compareNextRight")}
                  aria-label={t("compareNextRight")}
                  className="p-1 rounded hover:bg-zinc-800 text-zinc-400 hover:text-white disabled:opacity-35 disabled:cursor-not-allowed cursor-pointer"
                >
                  <ChevronRight className="w-3.5 h-3.5" />
                </button>
              </div>
            )}

            <button
              type="button"
              onClick={() =>
                void setFlagForShot(shot.id, shot.flag === "pick" ? null : "pick", {
                  respectConfirmedSet: true,
                })
              }
              aria-label={`${t("comparePick")} ${shot.displayName}`}
              aria-pressed={shot.flag === "pick"}
              className={`px-2 py-0.5 rounded text-[11px] flex items-center gap-1 cursor-pointer ${
                shot.flag === "pick"
                  ? "bg-emerald-600 text-white"
                  : "bg-zinc-800 text-zinc-300 hover:bg-emerald-600/30"
              }`}
            >
              <Flag className="w-3 h-3" />
              {t("comparePick")}
            </button>
            <button
              type="button"
              onClick={() =>
                void setFlagForShot(shot.id, shot.flag === "reject" ? null : "reject", {
                  respectConfirmedSet: true,
                })
              }
              aria-label={`${t("compareReject")} ${shot.displayName}`}
              aria-pressed={shot.flag === "reject"}
              className={`px-2 py-0.5 rounded text-[11px] flex items-center gap-1 cursor-pointer ${
                shot.flag === "reject"
                  ? "bg-rose-600 text-white"
                  : "bg-zinc-800 text-zinc-300 hover:bg-rose-600/30"
              }`}
            >
              <Ban className="w-3 h-3" />
              {t("compareReject")}
            </button>

            <div role="group" aria-label={`${t("ratingTooltip")}: ${shot.displayName}`} className="flex items-center gap-0.5 ml-1">
              {[1, 2, 3, 4, 5].map((star) => (
                <button
                  key={star}
                  type="button"
                  onClick={() => void setRatingForShot(shot.id, star)}
                  aria-label={`${star} / 5 — ${shot.displayName}`}
                  aria-pressed={shot.rating === star}
                  className="cursor-pointer"
                >
                  <Star
                    className={`w-3 h-3 ${
                      star <= shot.rating
                        ? "text-amber-400 fill-amber-400"
                        : "text-zinc-600 hover:text-zinc-400"
                    }`}
                  />
                </button>
              ))}
            </div>
          </div>
        </div>

        <div
          tabIndex={0}
          role="region"
          aria-label={
            zoomed
              ? `${label}: ${shot.displayName} — arrow keys to pan, Home to center`
              : `${label}: ${shot.displayName}`
          }
          onKeyDown={handleViewportKeyDown}
          onMouseDown={(e) => {
            if (!zoomed || e.button !== 0) return;
            setDragging(true);
            dragStartRef.current = { x: e.clientX, y: e.clientY, panX: pan.x, panY: pan.y };
          }}
          onMouseMove={(e) => {
            if (!dragging || !zoomed) return;
            setPan({
              x: dragStartRef.current.panX + (e.clientX - dragStartRef.current.x),
              y: dragStartRef.current.panY + (e.clientY - dragStartRef.current.y),
            });
          }}
          onMouseUp={() => setDragging(false)}
          onMouseLeave={() => setDragging(false)}
          onDoubleClick={() => {
            setPan({ x: 0, y: 0 });
            setZoomed(!zoomed);
          }}
          className={`flex-1 min-h-0 flex items-center justify-center overflow-hidden p-3 bg-[#121214] focus:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-emerald-400/60 ${
            zoomed ? (dragging ? "cursor-grabbing" : "cursor-grab") : "cursor-zoom-in"
          }`}
        >
          <CompareImage
            path={shot.previewPath}
            alt={shot.displayName}
            zoomed={zoomed}
            pan={pan}
            alignPct={alignPctFor(shot)}
            dragging={dragging}
            preferPreview
          />
        </div>
      </div>
    );
  };

  return (
    <div className="relative flex-1 min-h-0 flex flex-col bg-[#121214]">
      {renderHeaderBar()}

      {inSeriesGrid && activeSeries ? (
        <div
          className={`flex-1 min-h-0 grid ${gridColsClass} auto-rows-fr gap-1.5 p-2 bg-[#121214] overflow-hidden`}
        >
          {pageShots.map((shot, idx) => {
            const globalIdx = page * SERIES_PAGE_SIZE + idx;
            const isActive = shot.id === activeId;
            const evVal =
              activeSeries.kind === "hdr" ? activeSeries.evOffsets[shot.primaryPath] : undefined;

            return (
              <div
                key={shot.id}
                role="button"
                tabIndex={0}
                aria-pressed={isActive}
                aria-label={`${shot.displayName}${
                  shot.flag === "pick"
                    ? ` (${t("picked")})`
                    : shot.flag === "reject"
                      ? ` (${t("rejected")})`
                      : ""
                }`}
                onClick={() => setActiveId(shot.id)}
                onKeyDown={(e) => {
                  if (e.target !== e.currentTarget) return;
                  if (e.key === "Enter" || e.key === " ") {
                    e.preventDefault();
                    e.nativeEvent.stopPropagation();
                    setActiveId(shot.id);
                  }
                }}
                className={`relative flex flex-col rounded-lg overflow-hidden bg-[#151519] border-2 transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-emerald-400 ${
                  isActive
                    ? "border-emerald-400 ring-1 ring-emerald-400/40"
                    : shot.flag === "pick"
                      ? "border-emerald-500/70"
                      : shot.flag === "reject"
                        ? "border-rose-500/40 opacity-55"
                        : "border-zinc-800 hover:border-zinc-600"
                }`}
              >
                <div className="h-7 shrink-0 px-2 bg-[#18181d] border-b border-zinc-800/80 flex items-center justify-between gap-1 text-[11px]">
                  <div className="flex items-center gap-1.5 min-w-0">
                    <span className="text-[10px] font-mono text-zinc-500 tabular-nums">
                      #{globalIdx + 1}
                    </span>
                    <span className="font-mono text-zinc-200 truncate">{shot.displayName}</span>
                    {evVal !== undefined && (
                      <span className="px-1 py-0.2 rounded bg-amber-500/20 text-amber-300 font-mono text-[10px] shrink-0">
                        {formatEvOffset(evVal)}
                      </span>
                    )}
                    {activeSeries.sharpestMember === shot.primaryPath && (
                      <span
                        title={t("seriesSharpestTooltip")}
                        className="inline-flex items-center gap-0.5 px-1 py-0.2 rounded bg-emerald-500/20 text-emerald-300 text-[10px] font-medium shrink-0"
                      >
                        <Sparkles className="w-2.5 h-2.5" />
                        <span>{t("seriesSharpestBadge")}</span>
                      </span>
                    )}
                    {activeSeries.sharpestMember !== shot.primaryPath &&
                      activeSeries.sharpnessScores?.[shot.primaryPath] !== undefined && (
                        <span
                          title={`${t("seriesSharpnessLabel")}: ${Math.round(activeSeries.sharpnessScores[shot.primaryPath] * 100)}%`}
                          className="text-[10px] font-mono text-zinc-500 tabular-nums shrink-0"
                        >
                          {Math.round(activeSeries.sharpnessScores[shot.primaryPath] * 100)}%
                        </span>
                      )}
                  </div>

                  <div
                    onClick={(e) => e.stopPropagation()}
                    className="flex items-center gap-1 shrink-0"
                  >
                    <button
                      type="button"
                      onClick={() =>
                        void setFlagForShot(shot.id, shot.flag === "pick" ? null : "pick", {
                          respectConfirmedSet: true,
                        })
                      }
                      aria-label={`${t("comparePick")} ${shot.displayName}`}
                      aria-pressed={shot.flag === "pick"}
                      className={`p-1 rounded cursor-pointer ${
                        shot.flag === "pick"
                          ? "bg-emerald-600 text-white"
                          : "bg-zinc-800 text-zinc-400 hover:text-emerald-300"
                      }`}
                    >
                      <Flag className="w-2.5 h-2.5" />
                    </button>
                    <button
                      type="button"
                      onClick={() =>
                        void setFlagForShot(shot.id, shot.flag === "reject" ? null : "reject", {
                          respectConfirmedSet: true,
                        })
                      }
                      aria-label={`${t("compareReject")} ${shot.displayName}`}
                      aria-pressed={shot.flag === "reject"}
                      className={`p-1 rounded cursor-pointer ${
                        shot.flag === "reject"
                          ? "bg-rose-600 text-white"
                          : "bg-zinc-800 text-zinc-400 hover:text-rose-300"
                      }`}
                    >
                      <Ban className="w-2.5 h-2.5" />
                    </button>
                  </div>
                </div>

                <div
                  tabIndex={zoomed ? 0 : -1}
                  role="region"
                  aria-label={
                    zoomed
                      ? `${shot.displayName} — arrow keys to pan, Home to center`
                      : shot.displayName
                  }
                  onKeyDown={handleViewportKeyDown}
                  onMouseDown={(e) => {
                    if (!zoomed || e.button !== 0) return;
                    setDragging(true);
                    dragStartRef.current = { x: e.clientX, y: e.clientY, panX: pan.x, panY: pan.y };
                  }}
                  onMouseMove={(e) => {
                    if (!dragging || !zoomed) return;
                    setPan({
                      x: dragStartRef.current.panX + (e.clientX - dragStartRef.current.x),
                      y: dragStartRef.current.panY + (e.clientY - dragStartRef.current.y),
                    });
                  }}
                  onMouseUp={() => setDragging(false)}
                  onMouseLeave={() => setDragging(false)}
                  onDoubleClick={() => {
                    setPan({ x: 0, y: 0 });
                    setZoomed(!zoomed);
                  }}
                  className={`flex-1 min-h-0 flex items-center justify-center overflow-hidden p-1.5 bg-[#121214] focus:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-emerald-400/60 ${
                    zoomed ? (dragging ? "cursor-grabbing" : "cursor-grab") : "cursor-zoom-in"
                  }`}
                >
                  <CompareImage
                    path={shot.previewPath}
                    alt={shot.displayName}
                    zoomed={zoomed}
                    pan={pan}
                    alignPct={alignPctFor(shot)}
                    dragging={dragging}
                    preferPreview={pageShots.length <= 4}
                  />
                </div>
              </div>
            );
          })}
        </div>
      ) : (
        <div className="flex-1 min-h-0 flex">
          {renderPane(leftShot, t("compareLeft"), false)}
          {renderPane(rightShot, t("compareRight"), true)}
        </div>
      )}

      <div className="absolute bottom-3 right-3 flex items-center gap-1.5">
        {hasMemberShifts && (
          <button
            type="button"
            onClick={() => setAutoAlign((v) => !v)}
            title={t("seriesAutoAlignTitle")}
            aria-label={t("seriesAutoAlignTitle")}
            aria-pressed={autoAlign}
            className={`flex items-center gap-1.5 px-2.5 py-1.5 rounded-lg border text-xs cursor-pointer shadow-xl transition-colors ${
              autoAlign
                ? "bg-teal-500/20 border-teal-500/50 text-teal-200 hover:bg-teal-500/30"
                : "bg-[#16161b]/90 border-zinc-700 text-zinc-400 hover:text-zinc-200 hover:bg-zinc-800"
            }`}
          >
            <Crosshair className="w-3.5 h-3.5" />
            <span>{t("seriesAutoAlignLabel")}</span>
          </button>
        )}

        <button
          type="button"
          onClick={() => {
            setPan({ x: 0, y: 0 });
            setZoomed(!zoomed);
          }}
          title={t("compareSyncZoomTitle")}
          aria-label={zoomed ? t("compareFit") : t("compareSyncZoomTitle")}
          aria-pressed={zoomed}
          className="flex items-center gap-1.5 px-2.5 py-1.5 rounded-lg bg-[#16161b]/90 border border-zinc-700 text-xs text-zinc-200 hover:bg-zinc-800 cursor-pointer shadow-xl"
        >
          {zoomed ? <ZoomOut className="w-3.5 h-3.5" /> : <ZoomIn className="w-3.5 h-3.5" />}
          <span>{zoomed ? t("compareFit") : t("compareSyncZoom")}</span>
        </button>
      </div>
    </div>
  );
}
