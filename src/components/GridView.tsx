import { useEffect, useMemo, useRef, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { Ban, Flag, Layers, Star, Trash2 } from "lucide-react";
import { useGalleryStore, useVisibleShots } from "../store/useGalleryStore";
import { resolveSeriesForShot, useSeriesStore } from "../store/useSeriesStore";
import { useProgressiveImage } from "../hooks/useProgressiveImage";
import { useT } from "../i18n";
import { isFormControlTarget, isInteractiveKeyboardTarget } from "../utils/keyboard";
import { getSeriesStyle } from "../utils/seriesStyle";
import { colorDotClass, isImmichPath, mediaUrl } from "../types/gallery";

// Remembers which grid high-res thumbs are already loaded in browser/backend cache
// so switching Loupe <-> Grid or scrolling back renders crisp tiles with zero delay.
const loadedGridThumbs = new Set<string>();

function GridTileImage({
  path,
  alt,
  highRes,
}: {
  path: string;
  alt: string;
  highRes: boolean;
}) {
  // Immich serves the exact same `?size=thumbnail` bytes for strip and thumb -> skip progressive double decode
  const isImmich = isImmichPath(path);
  const { isReady: thumbReady } = useProgressiveImage({
    path,
    targetKind: "thumb",
    enabled: highRes && !isImmich,
    delayMs: 45,
    maxRetries: 1,
    cacheSet: loadedGridThumbs,
  });

  if (isImmich) {
    return (
      <div className="relative w-full h-full">
        <img
          src={mediaUrl("strip", path)}
          alt={alt}
          decoding="async"
          className="w-full h-full object-cover"
        />
      </div>
    );
  }

  return (
    <div className="relative w-full h-full">
      {(!thumbReady || !highRes) && (
        <img
          src={mediaUrl("strip", path)}
          alt={alt}
          decoding="async"
          className="w-full h-full object-cover"
        />
      )}
      {highRes && thumbReady && (
        <img
          src={mediaUrl("thumb", path)}
          alt={alt}
          decoding="async"
          className="absolute inset-0 w-full h-full object-cover"
        />
      )}
    </div>
  );
}

export function GridView() {
  const t = useT();
  const folderPath = useGalleryStore((s) => s.folderPath);
  const immichGeneration = useGalleryStore((s) => s.immichGeneration);
  const activeId = useGalleryStore((s) => s.activeId);
  const selectedIds = useGalleryStore((s) => s.selectedIds);

  const setActiveId = useGalleryStore((s) => s.setActiveId);
  const setLayout = useGalleryStore((s) => s.setLayout);
  const toggleFlagForActive = useGalleryStore((s) => s.toggleFlagForActive);
  const requestDeleteForActive = useGalleryStore((s) => s.requestDeleteForActive);
  const showToast = useGalleryStore((s) => s.showToast);
  const seriesEnabled = useGalleryStore((s) => s.settings.seriesEnabled ?? true);

  const byId = useSeriesStore((s) => s.byId);
  const byPath = useSeriesStore((s) => s.byPath);
  const dismissedIds = useSeriesStore((s) => s.dismissedIds);
  const confirmSeries = useSeriesStore((s) => s.confirmSeries);

  const visible = useVisibleShots();
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  const rangeAnchorRef = useRef<string | null>(null);
  const focusActiveCardRef = useRef(false);
  const selectedIdSet = useMemo(() => new Set(selectedIds), [selectedIds]);
  const containerRef = useRef<HTMLDivElement>(null);
  const [containerWidth, setContainerWidth] = useState(1100);
  const [tileSize, setTileSize] = useState(210);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const ro = new ResizeObserver((entries) => {
      for (const entry of entries) {
        setContainerWidth(entry.contentRect.width);
      }
    });
    ro.observe(el);
    setContainerWidth(el.clientWidth);
    return () => ro.disconnect();
  }, []);

  useEffect(() => {
    loadedGridThumbs.clear();
  }, [folderPath, immichGeneration]);

  const gap = 12;
  const cols = Math.max(2, Math.floor((containerWidth - 24 + gap) / (tileSize + gap)));
  const rowCount = Math.ceil(visible.length / cols);
  const rowHeight = Math.round(tileSize * 0.82) + gap;

  const rowVirtualizer = useVirtualizer({
    count: rowCount,
    getScrollElement: () => containerRef.current,
    estimateSize: () => rowHeight,
    overscan: 2,
  });

  useEffect(() => {
    rowVirtualizer.measure();
  }, [rowHeight, rowVirtualizer]);

  // Grid keyboard navigation & multiselect with modal guards (RS-064, RS-067)
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      if (isFormControlTarget(target)) return;

      const state = useGalleryStore.getState();
      if (
        state.layout !== "grid" ||
        state.loading ||
        state.deleting ||
        state.showSettings ||
        state.showHelp ||
        state.showBatch ||
        state.showImmichBrowser ||
        state.pendingDeleteShots.length > 0 ||
        useSeriesStore.getState().pendingSetReject !== null ||
        state.settings.shootingProfileAsked === false ||
        (typeof document !== "undefined" && document.querySelector("[data-modal-root]") !== null)
      ) {
        return;
      }

      const cardEl = target?.closest?.("[data-grid-card]") as HTMLElement | null;
      const insideGridCard = Boolean(cardEl);
      if (!insideGridCard && isInteractiveKeyboardTarget(target)) {
        return;
      }

      const currentVisible = visibleRef.current;
      if (currentVisible.length === 0) return;

      // Ctrl/Cmd+A selects all visible shots
      if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === "a") {
        e.preventDefault();
        e.stopPropagation();
        const ids = currentVisible.map((s) => s.id);
        const nextActive = state.activeId && ids.includes(state.activeId) ? state.activeId : ids[0];
        rangeAnchorRef.current = nextActive;
        useGalleryStore.setState({ selectedIds: ids, activeId: nextActive, zoomed: false });
        return;
      }

      if (e.ctrlKey || e.metaKey || e.altKey) return;

      // Card-focused Space toggles selection (Shift+Space extends range)
      if (e.key === " " && insideGridCard) {
        const shotId = cardEl?.getAttribute("data-shot-id");
        if (!shotId) return;
        e.preventDefault();
        e.stopPropagation();
        if (e.shiftKey) {
          const anchorId = rangeAnchorRef.current ?? state.activeId ?? shotId;
          rangeAnchorRef.current = anchorId;
          const a = currentVisible.findIndex((s) => s.id === anchorId);
          const b = currentVisible.findIndex((s) => s.id === shotId);
          if (a >= 0 && b >= 0) {
            const [start, end] = a < b ? [a, b] : [b, a];
            useGalleryStore.setState({
              activeId: shotId,
              selectedIds: currentVisible.slice(start, end + 1).map((s) => s.id),
              zoomed: false,
            });
          } else {
            state.setActiveId(shotId, "range");
          }
        } else {
          rangeAnchorRef.current = shotId;
          state.setActiveId(shotId, "toggle");
        }
        return;
      }

      // Card-focused Enter opens the shot in Loupe view
      if (e.key === "Enter" && !e.shiftKey && insideGridCard) {
        const shotId = cardEl?.getAttribute("data-shot-id");
        if (!shotId) return;
        e.preventDefault();
        e.stopPropagation();
        rangeAnchorRef.current = null;
        state.setActiveId(shotId, "single");
        state.setLayout("loupe");
        return;
      }

      const delta =
        e.key === "ArrowUp"
          ? -cols
          : e.key === "ArrowDown"
            ? cols
            : e.key === "ArrowLeft"
              ? -1
              : e.key === "ArrowRight"
                ? 1
                : 0;
      if (delta === 0) return;

      // Shift+Arrow* extends range selection across visible shots
      if (e.shiftKey) {
        e.preventDefault();
        e.stopPropagation();
        const curIdx = currentVisible.findIndex((s) => s.id === state.activeId);
        const anchorId = rangeAnchorRef.current ?? state.activeId ?? currentVisible[0].id;
        rangeAnchorRef.current = anchorId;
        const anchorIdx = currentVisible.findIndex((s) => s.id === anchorId);
        const nextIdx =
          curIdx < 0
            ? 0
            : Math.max(0, Math.min(currentVisible.length - 1, curIdx + delta));
        const nextId = currentVisible[nextIdx].id;
        const safeAnchor = anchorIdx >= 0 ? anchorIdx : nextIdx;
        const [start, end] = safeAnchor < nextIdx ? [safeAnchor, nextIdx] : [nextIdx, safeAnchor];
        if (insideGridCard) focusActiveCardRef.current = true;
        useGalleryStore.setState({
          activeId: nextId,
          selectedIds: currentVisible.slice(start, end + 1).map((s) => s.id),
          zoomed: false,
        });
        return;
      }

      // Unmodified ArrowUp/ArrowDown always navigate rows in Grid; ArrowLeft/Right track card focus
      if (e.key === "ArrowUp" || e.key === "ArrowDown" || insideGridCard) {
        e.preventDefault();
        e.stopPropagation();
        rangeAnchorRef.current = null;
        if (insideGridCard) focusActiveCardRef.current = true;
        state.stepActive(delta);
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [cols]);

  // Keep active item scrolled into view and restore DOM focus during card keyboard navigation
  useEffect(() => {
    const idx = visible.findIndex((s) => s.id === activeId);
    if (idx >= 0) {
      rowVirtualizer.scrollToIndex(Math.floor(idx / cols), { align: "auto" });
    }
    if (!focusActiveCardRef.current || !activeId) return;
    focusActiveCardRef.current = false;
    const rafId = window.requestAnimationFrame(() => {
      const container = containerRef.current;
      if (!container) return;
      const cards = container.querySelectorAll<HTMLElement>("[data-grid-card]");
      for (const card of cards) {
        if (card.getAttribute("data-shot-id") === activeId) {
          card.focus({ preventScroll: true });
          break;
        }
      }
    });
    return () => window.cancelAnimationFrame(rafId);
  }, [activeId, cols, visible, rowVirtualizer]);

  const visibleIdSet = useMemo(() => new Set(visible.map((s) => s.id)), [visible]);
  const visibleSelectedCount = useMemo(
    () => selectedIds.filter((id) => visibleIdSet.has(id)).length,
    [selectedIds, visibleIdSet],
  );

  return (
    <div className="flex-1 min-h-0 flex flex-col bg-[#121214]">
      {/* Grid toolbar (themed chrome; photo grid itself stays dark #121214) */}
      <div className="h-9 shrink-0 px-4 border-b border-[var(--ui-border)] bg-[var(--ui-bar-sub)] flex items-center justify-between text-xs text-[var(--ui-text-muted)]">
        <div className="flex items-center gap-3">
          <span>
            {visibleSelectedCount > 1
              ? `${visibleSelectedCount} ${t("gridSelectedCount")}`
              : `${visible.length} ${t("gridImagesCount")}`}
          </span>
          {visibleSelectedCount > 1 && (
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                onClick={() => void toggleFlagForActive("pick")}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-emerald-600/25 border border-emerald-500/40 text-emerald-300 hover:bg-emerald-600/40 cursor-pointer"
              >
                <Flag className="w-3 h-3" />
                {t("gridPickAll")}
              </button>
              <button
                type="button"
                onClick={() => void toggleFlagForActive("reject")}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-rose-600/25 border border-rose-500/40 text-rose-300 hover:bg-rose-600/40 cursor-pointer"
              >
                <Ban className="w-3 h-3" />
                {t("gridRejectAll")}
              </button>
              <button
                type="button"
                onClick={() => void requestDeleteForActive()}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-zinc-800 border border-zinc-700 text-rose-300 hover:bg-rose-600/30 cursor-pointer"
              >
                <Trash2 className="w-3 h-3" />
                {t("gridTrashSelected")}
              </button>
              <button
                type="button"
                onClick={async () => {
                  const paths = visible
                    .filter((s) => selectedIdSet.has(s.id))
                    .map((s) => s.primaryPath);
                  const tag = await confirmSeries("hdr", paths);
                  const err = useSeriesStore.getState().lastError;
                  if (tag && err) showToast(`${t("seriesPartialWriteWarning")}: ${err}`);
                  else if (tag) showToast(t("seriesConfirmedToast"));
                  else if (err) showToast(err);
                }}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-amber-500/20 border border-amber-500/40 text-amber-300 hover:bg-amber-500/30 cursor-pointer"
              >
                <Layers className="w-3 h-3" />
                {t("seriesMarkAsHdr")}
              </button>
              <button
                type="button"
                onClick={async () => {
                  const paths = visible
                    .filter((s) => selectedIdSet.has(s.id))
                    .map((s) => s.primaryPath);
                  const tag = await confirmSeries("focusStack", paths);
                  const err = useSeriesStore.getState().lastError;
                  if (tag && err) showToast(`${t("seriesPartialWriteWarning")}: ${err}`);
                  else if (tag) showToast(t("seriesConfirmedToast"));
                  else if (err) showToast(err);
                }}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-violet-500/20 border border-violet-500/40 text-violet-300 hover:bg-violet-500/30 cursor-pointer"
              >
                <Layers className="w-3 h-3" />
                {t("seriesMarkAsStack")}
              </button>
              <button
                type="button"
                onClick={async () => {
                  const paths = visible
                    .filter((s) => selectedIdSet.has(s.id))
                    .map((s) => s.primaryPath);
                  const tag = await confirmSeries("panorama", paths);
                  const err = useSeriesStore.getState().lastError;
                  if (tag && err) showToast(`${t("seriesPartialWriteWarning")}: ${err}`);
                  else if (tag) showToast(t("seriesConfirmedToast"));
                  else if (err) showToast(err);
                }}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-sky-500/20 border border-sky-500/40 text-sky-300 hover:bg-sky-500/30 cursor-pointer"
              >
                <Layers className="w-3 h-3" />
                {t("seriesMarkAsPanorama")}
              </button>
            </div>
          )}
        </div>

        <label className="flex items-center gap-2 text-[11px]">
          <span>{t("gridSize")}</span>
          <input
            type="range"
            min={140}
            max={320}
            step={10}
            value={tileSize}
            onChange={(e) => setTileSize(Number(e.target.value))}
            className="w-24 accent-emerald-500 cursor-pointer"
          />
        </label>
      </div>

      {/* Virtualized rows */}
      <div ref={containerRef} className="flex-1 overflow-y-auto p-3">
        {visible.length === 0 ? (
          <div className="h-full flex items-center justify-center text-zinc-500 text-sm">
            {t("noFilterImages")}
          </div>
        ) : (
          <div
            role="listbox"
            aria-multiselectable="true"
            aria-label={t("gridImagesCount")}
            style={{
              height: `${rowVirtualizer.getTotalSize()}px`,
              width: "100%",
              position: "relative",
            }}
          >
            {rowVirtualizer.getVirtualItems().map((vRow) => {
              const startIdx = vRow.index * cols;
              const rowShots = visible.slice(startIdx, startIdx + cols);

              return (
                <div
                  key={vRow.key}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: "100%",
                    height: `${rowHeight - gap}px`,
                    transform: `translateY(${vRow.start}px)`,
                    gridTemplateColumns: `repeat(${cols}, minmax(0, 1fr))`,
                    gap: `${gap}px`,
                  }}
                  className="grid"
                >
                  {rowShots.map((shot, colIdx) => {
                    const globalIdx = startIdx + colIdx;
                    const isSelected = selectedIdSet.has(shot.id);
                    const isActive = shot.id === activeId;
                    const isTabStop = isActive || (!activeId && globalIdx === 0);
                    const dotCls = colorDotClass(shot.colorLabel);
                    const seriesHit = seriesEnabled
                      ? resolveSeriesForShot(shot, byId, byPath, dismissedIds)
                      : null;
                    const seriesStyle = seriesHit ? getSeriesStyle(seriesHit.series.kind) : null;

                    return (
                      <div
                        key={shot.id}
                        role="option"
                        tabIndex={isTabStop ? 0 : -1}
                        aria-selected={isSelected}
                        aria-label={`${shot.displayName}${
                          shot.flag === "pick"
                            ? ` (${t("picked")})`
                            : shot.flag === "reject"
                              ? ` (${t("rejected")})`
                              : ""
                        }`}
                        data-grid-card=""
                        data-shot-id={shot.id}
                        onClick={(e) => {
                          if (e.shiftKey) {
                            setActiveId(shot.id, "range");
                          } else if (e.ctrlKey || e.metaKey) {
                            rangeAnchorRef.current = shot.id;
                            setActiveId(shot.id, "toggle");
                          } else {
                            rangeAnchorRef.current = shot.id;
                            setActiveId(shot.id, "single");
                          }
                        }}
                        onDoubleClick={() => {
                          rangeAnchorRef.current = null;
                          setActiveId(shot.id, "single");
                          setLayout("loupe");
                        }}
                        className={`group relative rounded-lg overflow-hidden bg-zinc-900 border-2 flex flex-col cursor-pointer transition-all focus:outline-none focus-visible:ring-2 focus-visible:ring-emerald-400 ${
                          isActive
                            ? "border-white ring-1 ring-white/40"
                            : isSelected
                              ? "border-sky-400"
                              : shot.flag === "pick"
                                ? "border-emerald-500/75"
                                : shot.flag === "reject"
                                  ? "border-rose-500/40 opacity-50"
                                  : "border-zinc-800/80 hover:border-zinc-600"
                        }`}
                      >
                        <div className="flex-1 min-h-0 bg-zinc-950 flex items-center justify-center overflow-hidden">
                          <GridTileImage
                            path={shot.previewPath}
                            alt={shot.displayName}
                            highRes={tileSize > 165}
                          />
                        </div>

                        <div className="h-7 shrink-0 px-2 bg-[#18181d] flex items-center justify-between gap-1 text-[11px]">
                          <span className="truncate font-mono text-zinc-300">
                            {shot.displayName}
                          </span>
                          <div className="flex items-center gap-1 shrink-0">
                            {shot.rating > 0 && (
                              <span className="inline-flex items-center gap-0.5 text-amber-400">
                                <Star className="w-2.5 h-2.5 fill-amber-400" />
                                <span className="text-[10px]">{shot.rating}</span>
                              </span>
                            )}
                            {dotCls && <span className={`w-2 h-2 rounded-full ${dotCls}`} />}
                          </div>
                        </div>

                        {/* Top-left format + optional series badge */}
                        <div className="absolute top-1.5 left-1.5 flex items-center gap-1">
                          <span className="px-1.5 py-0.5 rounded bg-black/70 text-[10px] font-semibold text-zinc-200">
                            {shot.isPair
                              ? "RAW+JPG"
                              : shot.rawFile?.ext ?? shot.jpgFile?.ext ?? ""}
                          </span>
                          {seriesHit && seriesStyle && (
                            <span
                              className={`inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border text-[9px] font-semibold backdrop-blur-xs ${seriesStyle.pill} ${
                                seriesHit.series.confirmed ? "border-solid" : "border-dashed"
                              }`}
                            >
                              <Layers className="w-2.5 h-2.5" />
                              {seriesStyle.shortTag || `${seriesHit.ref.index + 1}/${seriesHit.series.members.length}`}
                            </span>
                          )}
                        </div>

                        {/* Top-right flag badge */}
                        {shot.flag === "pick" && (
                          <span className="absolute top-1.5 right-1.5 p-1 rounded bg-emerald-600 text-white shadow">
                            <Flag className="w-3 h-3" />
                          </span>
                        )}
                        {shot.flag === "reject" && (
                          <span className="absolute top-1.5 right-1.5 p-1 rounded bg-rose-600 text-white shadow">
                            <Ban className="w-3 h-3" />
                          </span>
                        )}
                      </div>
                    );
                  })}
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}
