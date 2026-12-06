import { useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  Ban,
  Check,
  ChevronLeft,
  ChevronRight,
  Crosshair,
  Flag,
  Layers,
  Link2,
  Scissors,
  SlidersHorizontal,
  Sparkles,
  SunMedium,
  X,
  ZoomIn,
  ZoomOut,
} from "lucide-react";
import { useGalleryStore, useVisibleShots } from "../store/useGalleryStore";
import { resolveSeriesForShot, useSeriesStore } from "../store/useSeriesStore";
import { useProgressiveImage } from "../hooks/useProgressiveImage";
import { useT } from "../i18n";
import { renderInspectionOverlay } from "../utils/inspectionOverlay";
import { formatEvOffset, getSeriesStyle } from "../utils/seriesStyle";
import { LoupeToolbar } from "./LoupeToolbar";
import { colorDotClass, formatBytes, mediaUrl, type Shot } from "../types/gallery";

export function LoupeView() {
  const t = useT();
  const activeId = useGalleryStore((s) => s.activeId);
  const zoomed = useGalleryStore((s) => s.zoomed);
  const showClipping = useGalleryStore((s) => s.showClipping);
  const showFocusPeaking = useGalleryStore((s) => s.showFocusPeaking);

  const stepActive = useGalleryStore((s) => s.stepActive);
  const setActiveId = useGalleryStore((s) => s.setActiveId);
  const setZoomed = useGalleryStore((s) => s.setZoomed);
  const toggleClipping = useGalleryStore((s) => s.toggleClipping);
  const toggleFocusPeaking = useGalleryStore((s) => s.toggleFocusPeaking);
  const showToast = useGalleryStore((s) => s.showToast);
  const seriesEnabled = useGalleryStore((s) => s.settings.seriesEnabled ?? true);

  const byId = useSeriesStore((s) => s.byId);
  const byPath = useSeriesStore((s) => s.byPath);
  const dismissedIds = useSeriesStore((s) => s.dismissedIds);
  const confirmSeries = useSeriesStore((s) => s.confirmSeries);
  const dismissSuggestion = useSeriesStore((s) => s.dismissSuggestion);
  const dissolveSeries = useSeriesStore((s) => s.dissolveSeries);
  const splitSeriesAt = useSeriesStore((s) => s.splitSeriesAt);
  const mergeSeriesPair = useSeriesStore((s) => s.mergeSeriesPair);

  const visible = useVisibleShots();
  const activeIdx = visible.findIndex((s) => s.id === activeId);
  const shot = activeIdx >= 0 ? visible[activeIdx] : null;
  const hasShot = shot !== null;
  const activeSeriesInfo = seriesEnabled
    ? resolveSeriesForShot(shot, byId, byPath, dismissedIds)
    : null;
  const activeSeriesMembers = activeSeriesInfo?.series.members ?? null;

  const seriesMemberShots = useMemo(() => {
    if (!activeSeriesMembers || activeSeriesMembers.length < 2) return [];
    const byPrimary = new Map<string, Shot>();
    for (const s of visible) {
      byPrimary.set(s.primaryPath, s);
    }
    const out: Shot[] = [];
    for (const memberPath of activeSeriesMembers.slice(0, 20)) {
      const m = byPrimary.get(memberPath);
      if (m) out.push(m);
    }
    return out;
  }, [activeSeriesMembers, visible]);

  const containerRef = useRef<HTMLDivElement>(null);
  const imgRef = useRef<HTMLImageElement>(null);
  const overlayRef = useRef<HTMLCanvasElement>(null);
  const sampleCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const [stageBox, setStageBox] = useState<{ w: number; h: number } | null>(null);

  const [scale, setScale] = useState(1);
  const [oneToOneScale, setOneToOneScale] = useState(2.2);
  const oneToOneScaleRef = useRef(2.2);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [dragging, setDragging] = useState(false);
  const dragStartRef = useRef({ x: 0, y: 0, panX: 0, panY: 0, moved: false });
  const [imgLoadedKey, setImgLoadedKey] = useState<string>("");

  const { isReady: fullPreviewReady, error: imgError } = useProgressiveImage({
    path: shot?.previewPath ?? null,
    targetKind: "preview",
    rapidScrubDelayMs: 75,
    maxRetries: 2,
    crossOrigin: "anonymous",
  });

  // Measure available stage area once while mounted (no teardown/recreation on every shot change)
  useEffect(() => {
    if (!hasShot) return;
    const el = containerRef.current;
    if (!el) return;
    const measure = () => {
      const w = Math.max(100, el.clientWidth - 32);
      const h = Math.max(100, el.clientHeight - 32);
      setStageBox((prev) => (prev && prev.w === w && prev.h === h ? prev : { w, h }));
    };
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    measure();
    return () => ro.disconnect();
  }, [hasShot]);

  // Sync store `zoomed` flag (e.g. triggered via Z or Esc) with continuous `scale`
  useEffect(() => {
    if (!zoomed) {
      setScale(1);
      setPan({ x: 0, y: 0 });
    } else {
      setScale((cur) => (cur <= 1.05 ? oneToOneScaleRef.current : cur));
    }
  }, [zoomed]);

  // Reset zoom/pan on shot change
  useEffect(() => {
    setScale(1);
    setPan({ x: 0, y: 0 });
  }, [shot?.id]);

  // Recompute Clipping / Focus-Peaking overlay via rAF with a reused offscreen sample canvas
  useEffect(() => {
    const img = imgRef.current;
    const canvas = overlayRef.current;
    if (!img || !canvas || !img.complete || img.naturalWidth === 0) return;

    const rafId = window.requestAnimationFrame(() => {
      if (!sampleCanvasRef.current) {
        sampleCanvasRef.current = document.createElement("canvas");
      }
      renderInspectionOverlay(
        img,
        canvas,
        sampleCanvasRef.current,
        showClipping,
        showFocusPeaking,
      );
    });
    return () => window.cancelAnimationFrame(rafId);
  }, [showClipping, showFocusPeaking, imgLoadedKey]);

  const handleImgLoad = () => {
    const img = imgRef.current;
    if (!img || !shot) return;
    const baseW = img.clientWidth || 1;
    const exact1to1 = img.naturalWidth > 0 ? img.naturalWidth / baseW : 2.2;
    const clamped = Math.max(1.5, Math.min(6, exact1to1));
    oneToOneScaleRef.current = clamped;
    setOneToOneScale(clamped);
    setImgLoadedKey(`${shot.previewPath}::${img.naturalWidth}x${img.naturalHeight}`);
  };

  if (!shot) {
    return (
      <div className="flex-1 flex flex-col items-center justify-center bg-[#121214] text-zinc-500 text-sm gap-2">
        <p>{t("noFilterImages")}</p>
      </div>
    );
  }

  const isZoomed = scale > 1.02;
  const maxScale = Math.max(4, oneToOneScale * 2);

  const clampPan = (nx: number, ny: number, targetScale: number) => {
    const img = imgRef.current;
    const cont = containerRef.current;
    if (!img || !cont || targetScale <= 1.02) return { x: 0, y: 0 };
    const maxX = Math.max(0, (img.clientWidth * targetScale - cont.clientWidth) / 2 + 80);
    const maxY = Math.max(0, (img.clientHeight * targetScale - cont.clientHeight) / 2 + 80);
    return {
      x: Math.max(-maxX, Math.min(maxX, nx)),
      y: Math.max(-maxY, Math.min(maxY, ny)),
    };
  };

  const handleWheel = (e: React.WheelEvent<HTMLDivElement>) => {
    e.preventDefault();
    const cont = containerRef.current;
    if (!cont) return;
    const factor = e.deltaY < 0 ? 1.18 : 1 / 1.18;
    const nextScale = Math.max(1, Math.min(maxScale, scale * factor));

    if (nextScale <= 1.03) {
      setScale(1);
      setPan({ x: 0, y: 0 });
      if (zoomed) setZoomed(false);
      return;
    }

    const rect = cont.getBoundingClientRect();
    const cx = e.clientX - rect.left - rect.width / 2;
    const cy = e.clientY - rect.top - rect.height / 2;
    const ratio = nextScale / scale;
    const nx = cx - (cx - pan.x) * ratio;
    const ny = cy - (cy - pan.y) * ratio;

    setScale(nextScale);
    setPan(clampPan(nx, ny, nextScale));
    if (!zoomed) setZoomed(true);
  };

  const handleMouseDown = (e: React.MouseEvent) => {
    if (e.button !== 0 || !isZoomed) return;
    setDragging(true);
    dragStartRef.current = {
      x: e.clientX,
      y: e.clientY,
      panX: pan.x,
      panY: pan.y,
      moved: false,
    };
  };

  const handleMouseMove = (e: React.MouseEvent) => {
    if (!dragging || !isZoomed) return;
    const dx = e.clientX - dragStartRef.current.x;
    const dy = e.clientY - dragStartRef.current.y;
    if (Math.abs(dx) > 4 || Math.abs(dy) > 4) {
      dragStartRef.current.moved = true;
    }
    setPan(clampPan(dragStartRef.current.panX + dx, dragStartRef.current.panY + dy, scale));
  };

  const handleMouseUp = () => setDragging(false);

  const handleImageClick = (e: React.MouseEvent<HTMLDivElement>) => {
    if (dragStartRef.current.moved) {
      dragStartRef.current.moved = false;
      return;
    }
    if (!isZoomed && containerRef.current) {
      const rect = containerRef.current.getBoundingClientRect();
      const cx = e.clientX - rect.left - rect.width / 2;
      const cy = e.clientY - rect.top - rect.height / 2;
      const targetScale = oneToOneScale;
      setScale(targetScale);
      setPan(clampPan(-cx * (targetScale - 1), -cy * (targetScale - 1), targetScale));
      setZoomed(true);
    } else {
      setScale(1);
      setPan({ x: 0, y: 0 });
      setZoomed(false);
    }
  };

  const handleMinimapClick = (e: React.MouseEvent<HTMLDivElement>) => {
    e.stopPropagation();
    const img = imgRef.current;
    if (!img) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const relX = (e.clientX - rect.left) / rect.width - 0.5;
    const relY = (e.clientY - rect.top) / rect.height - 0.5;
    setPan(clampPan(-relX * img.clientWidth * scale, -relY * img.clientHeight * scale, scale));
  };

  const badgeText = shot.isPair
    ? `${shot.rawFile?.ext ?? "RAW"}+${shot.jpgFile?.ext ?? "JPG"}`
    : (shot.rawFile?.ext ?? shot.jpgFile?.ext ?? "");
  const dotCls = colorDotClass(shot.colorLabel);
  const actualZoomPct = Math.round((scale / Math.max(0.01, oneToOneScale)) * 100);

  const imgEl = imgRef.current;
  const contEl = containerRef.current;
  const miniBox =
    isZoomed && imgEl && contEl && imgEl.clientWidth > 0 && imgEl.clientHeight > 0
      ? (() => {
          const vw = Math.min(1, contEl.clientWidth / (imgEl.clientWidth * scale));
          const vh = Math.min(1, contEl.clientHeight / (imgEl.clientHeight * scale));
          const cx = 0.5 - pan.x / (imgEl.clientWidth * scale);
          const cy = 0.5 - pan.y / (imgEl.clientHeight * scale);
          return {
            left: Math.max(0, Math.min(1 - vw, cx - vw / 2)) * 100,
            top: Math.max(0, Math.min(1 - vh, cy - vh / 2)) * 100,
            width: vw * 100,
            height: vh * 100,
          };
        })()
      : null;

  return (
    <div className="relative flex-1 min-h-0 flex flex-col bg-[#121214] overflow-hidden">
      {/* Main image stage (always neutral dark #121214 for accurate photo evaluation) */}
      <div
        ref={containerRef}
        onWheel={handleWheel}
        onMouseDown={handleMouseDown}
        onMouseMove={handleMouseMove}
        onMouseUp={handleMouseUp}
        onMouseLeave={handleMouseUp}
        onClick={handleImageClick}
        className={`relative flex-1 min-h-0 flex items-center justify-center overflow-hidden p-4 ${
          isZoomed ? (dragging ? "cursor-grabbing" : "cursor-grab") : "cursor-zoom-in"
        }`}
      >
        {!imgError ? (
          <div
            style={{
              transform: `translate3d(${pan.x}px, ${pan.y}px, 0) scale(${scale})`,
              transition: dragging ? "none" : "transform 90ms ease-out",
            }}
            className="relative max-w-full max-h-full flex items-center justify-center"
          >
            {!fullPreviewReady ? (
              <img
                src={mediaUrl("strip", shot.previewPath)}
                alt={shot.displayName}
                draggable={false}
                style={
                  stageBox
                    ? { width: `${stageBox.w}px`, height: `${stageBox.h}px` }
                    : undefined
                }
                className={`object-contain select-none ${
                  !stageBox ? "w-full h-full" : ""
                } ${shot.flag === "reject" ? "opacity-45 grayscale-[35%]" : ""}`}
              />
            ) : (
              <>
                <img
                  ref={imgRef}
                  src={mediaUrl("preview", shot.previewPath)}
                  crossOrigin="anonymous"
                  alt={shot.displayName}
                  draggable={false}
                  onLoad={handleImgLoad}
                  style={
                    stageBox
                      ? { maxWidth: `${stageBox.w}px`, maxHeight: `${stageBox.h}px` }
                      : undefined
                  }
                  className={`object-contain block select-none ${
                    !stageBox ? "max-w-full max-h-full" : ""
                  } ${shot.flag === "reject" ? "opacity-45 grayscale-[35%]" : ""}`}
                />
                {(showClipping || showFocusPeaking) && (
                  <canvas
                    ref={overlayRef}
                    className="absolute inset-0 w-full h-full pointer-events-none"
                  />
                )}
              </>
            )}
          </div>
        ) : (
          <div className="text-center text-zinc-500 text-sm px-6 py-8 rounded-xl bg-zinc-900/70 border border-zinc-800">
            <p className="font-medium text-zinc-300 mb-1">{t("noPreviewAvailable")}</p>
            <p className="text-xs text-zinc-500 font-mono">{shot.previewPath}</p>
          </div>
        )}

        {/* Top-left metadata pill */}
        <div
          onClick={(e) => e.stopPropagation()}
          className="absolute top-3 left-3 flex items-center gap-2 px-2.5 py-1.5 rounded-lg bg-[#141418]/85 backdrop-blur-md border border-zinc-800/80 text-xs text-zinc-100"
        >
          <span className="font-mono text-zinc-200 font-medium">{shot.displayName}</span>
          <span
            className={`px-1.5 py-0.5 rounded text-[10px] font-semibold tracking-wide ${
              shot.isPair
                ? "bg-sky-500/20 text-sky-300 border border-sky-500/30"
                : shot.rawFile
                  ? "bg-amber-500/20 text-amber-300 border border-amber-500/30"
                  : "bg-zinc-700/70 text-zinc-300"
            }`}
          >
            {badgeText}
          </span>
          {shot.hasEdits && (
            <span
              title={t("editedTooltip")}
              className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-violet-500/20 text-violet-300 border border-violet-500/30 text-[10px]"
            >
              <SlidersHorizontal className="w-2.5 h-2.5" />
              {t("editedBadge")}
            </span>
          )}
          {dotCls && <span className={`w-2.5 h-2.5 rounded-full ${dotCls}`} />}
          <span className="text-zinc-500 tabular-nums">
            {activeIdx + 1} / {visible.length}
          </span>
          <span className="text-zinc-600 tabular-nums hidden sm:inline">
            {formatBytes(shot.sizeBytes)}
          </span>
        </div>

        {/* Series overlay pill (shown only when active photo belongs to a series / confirmed set) */}
        {activeSeriesInfo &&
          (() => {
            const { series, ref } = activeSeriesInfo;
            const style = getSeriesStyle(series.kind);
            const isSuggestion = !series.confirmed && series.kind !== "similar";
            const evVal =
              series.kind === "hdr" ? series.evOffsets[shot.primaryPath] : undefined;
            const posLabel =
              ref.index >= 0
                ? `${ref.index + 1}/${series.members.length}`
                : `·/${series.members.length}`;

            return (
              <div
                onClick={(e) => e.stopPropagation()}
                className={`absolute top-14 left-3 flex flex-wrap items-center gap-1.5 px-2.5 py-1 rounded-lg backdrop-blur-md border text-[11px] ${style.pill} ${
                  series.confirmed ? "border-solid" : "border-dashed"
                }`}
              >
                <Layers className="w-3 h-3 shrink-0" />
                <span className="font-semibold tabular-nums">
                  {t("seriesLabel")} {posLabel}
                </span>
                <span className="opacity-80">· {t(style.labelKey)}</span>

                {evVal !== undefined && (
                  <span className="px-1.5 py-0.2 rounded bg-black/40 font-mono text-[10px]">
                    {formatEvOffset(evVal)}
                  </span>
                )}

                {series.sharpestMember === shot.primaryPath && (
                  <span
                    title={t("seriesSharpestTooltip")}
                    className="inline-flex items-center gap-0.5 px-1.5 py-0.2 rounded bg-emerald-500/25 text-emerald-200 text-[10px] font-medium"
                  >
                    <Sparkles className="w-2.5 h-2.5" />
                    {t("seriesSharpestBadge")}
                  </span>
                )}

                {series.confirmed && !series.orphaned && (
                  <span className="px-1.5 py-0.2 rounded bg-black/35 text-[10px]">
                    {t("seriesConfirmedBadge")}
                  </span>
                )}

                {series.orphaned && (
                  <button
                    type="button"
                    onClick={async () => {
                      await dissolveSeries(series.id);
                      showToast(t("seriesDissolvedToast"));
                    }}
                    title={t("seriesOrphanedHint")}
                    className="px-1.5 py-0.5 rounded bg-rose-500/25 hover:bg-rose-500/40 text-rose-200 text-[10px] cursor-pointer"
                  >
                    {t("seriesOrphanedBadge")} · {t("seriesOrphanedCleanup")}
                  </button>
                )}

                {isSuggestion && (
                  <>
                    <button
                      type="button"
                      onClick={async () => {
                        const tag = await confirmSeries(series.kind, series.members);
                        if (tag) showToast(t("seriesConfirmedToast"));
                      }}
                      className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-emerald-600/85 hover:bg-emerald-500 text-white text-[10px] font-medium cursor-pointer"
                    >
                      <Check className="w-2.5 h-2.5" />
                      {t("seriesConfirmButton")}
                    </button>
                    <button
                      type="button"
                      onClick={() => dismissSuggestion(series.id)}
                      title={t("seriesDismissButton")}
                      className="p-0.5 rounded hover:bg-black/30 text-current opacity-80 hover:opacity-100 cursor-pointer"
                    >
                      <X className="w-3 h-3" />
                    </button>
                  </>
                )}

                {series.confirmed && !series.orphaned && (
                  <button
                    type="button"
                    onClick={async () => {
                      await dissolveSeries(series.id);
                      showToast(t("seriesDissolvedToast"));
                    }}
                    title={t("seriesDissolveButton")}
                    className="p-0.5 rounded hover:bg-black/30 text-current opacity-75 hover:opacity-100 cursor-pointer"
                  >
                    <X className="w-3 h-3" />
                  </button>
                )}

                {!series.confirmed && ref.index > 0 && (
                  <button
                    type="button"
                    onClick={async () => {
                      const prevPath = series.members[ref.index - 1];
                      if (await splitSeriesAt(prevPath, shot.primaryPath)) {
                        showToast(t("seriesSplitToast"));
                      }
                    }}
                    title={t("seriesSplitBefore")}
                    className="p-0.5 rounded hover:bg-black/30 text-current opacity-80 hover:opacity-100 cursor-pointer"
                  >
                    <Scissors className="w-3 h-3" />
                  </button>
                )}

                {!series.confirmed &&
                  ref.index === series.members.length - 1 &&
                  activeIdx >= 0 &&
                  activeIdx + 1 < visible.length && (
                    <button
                      type="button"
                      onClick={async () => {
                        const nextShot = visible[activeIdx + 1];
                        if (nextShot && (await mergeSeriesPair(shot.primaryPath, nextShot.primaryPath))) {
                          showToast(t("seriesMergedToast"));
                        }
                      }}
                      title={t("seriesMergeNext")}
                      className="p-0.5 rounded hover:bg-black/30 text-current opacity-80 hover:opacity-100 cursor-pointer"
                    >
                      <Link2 className="w-3 h-3" />
                    </button>
                  )}

                {series.tooLong && (
                  <span title={t("seriesTooLongHint")} className="text-amber-300">
                    <AlertTriangle className="w-3 h-3" />
                  </span>
                )}
              </div>
            );
          })()}

        {/* Top-right flag, inspection overlays & zoom status */}
        <div
          onClick={(e) => e.stopPropagation()}
          className="absolute top-3 right-3 flex items-center gap-1.5"
        >
          {shot.flag === "pick" && (
            <div className="flex items-center gap-1.5 px-2.5 py-1 rounded-lg bg-emerald-500/20 border border-emerald-500/50 text-emerald-300 text-xs font-semibold backdrop-blur-md">
              <Flag className="w-3.5 h-3.5 fill-emerald-400/30" />
              {t("pickedUpper")}
            </div>
          )}
          {shot.flag === "reject" && (
            <div className="flex items-center gap-1.5 px-2.5 py-1 rounded-lg bg-rose-500/20 border border-rose-500/50 text-rose-300 text-xs font-semibold backdrop-blur-md">
              <Ban className="w-3.5 h-3.5" />
              {t("rejectedUpper")}
            </div>
          )}

          <button
            onClick={toggleClipping}
            title={t("clippingTooltip")}
            className={`p-1.5 rounded-lg border transition-colors cursor-pointer ${
              showClipping
                ? "bg-rose-500/25 border-rose-400/60 text-rose-200"
                : "bg-[#141418]/85 border-zinc-800/80 text-zinc-400 hover:text-white hover:bg-zinc-800"
            }`}
          >
            <SunMedium className="w-4 h-4" />
          </button>

          <button
            onClick={toggleFocusPeaking}
            title={t("focusPeakingTooltip")}
            className={`p-1.5 rounded-lg border transition-colors cursor-pointer ${
              showFocusPeaking
                ? "bg-emerald-500/25 border-emerald-400/60 text-emerald-200"
                : "bg-[#141418]/85 border-zinc-800/80 text-zinc-400 hover:text-white hover:bg-zinc-800"
            }`}
          >
            <Crosshair className="w-4 h-4" />
          </button>

          <button
            onClick={() => {
              if (isZoomed) {
                setScale(1);
                setPan({ x: 0, y: 0 });
                setZoomed(false);
              } else {
                setScale(oneToOneScale);
                setZoomed(true);
              }
            }}
            title={t("zoomToggleTooltip")}
            className="flex items-center gap-1 px-2 py-1.5 rounded-lg bg-[#141418]/85 border border-zinc-800/80 text-zinc-300 hover:text-white hover:bg-zinc-800 transition-colors cursor-pointer text-xs tabular-nums"
          >
            {isZoomed ? (
              <>
                <ZoomOut className="w-3.5 h-3.5" />
                <span>{actualZoomPct}%</span>
              </>
            ) : (
              <ZoomIn className="w-4 h-4" />
            )}
          </button>
        </div>

        {/* Minimap while zoomed */}
        {miniBox && (
          <div
            onClick={handleMinimapClick}
            title={t("minimapTooltip")}
            className="absolute bottom-16 right-3 w-36 rounded-lg overflow-hidden border border-zinc-700 bg-black/80 shadow-2xl cursor-crosshair"
          >
            <img
              src={mediaUrl("strip", shot.previewPath)}
              alt=""
              draggable={false}
              className="w-full h-auto block opacity-80"
            />
            <div
              style={{
                left: `${miniBox.left}%`,
                top: `${miniBox.top}%`,
                width: `${miniBox.width}%`,
                height: `${miniBox.height}%`,
              }}
              className="absolute border-2 border-emerald-400 bg-emerald-400/15 pointer-events-none"
            />
          </div>
        )}

        {/* Side navigation arrows */}
        {activeIdx > 0 && (
          <button
            onClick={(e) => {
              e.stopPropagation();
              stepActive(-1);
            }}
            title={t("prevImageTooltip")}
            className="absolute left-3 top-1/2 -translate-y-1/2 p-2 rounded-full bg-[#141418]/70 hover:bg-zinc-800/90 text-zinc-300 hover:text-white border border-zinc-800/60 transition-opacity opacity-60 hover:opacity-100 cursor-pointer"
          >
            <ChevronLeft className="w-5 h-5" />
          </button>
        )}
        {activeIdx < visible.length - 1 && (
          <button
            onClick={(e) => {
              e.stopPropagation();
              stepActive(1);
            }}
            title={t("nextImageTooltip")}
            className="absolute right-3 top-1/2 -translate-y-1/2 p-2 rounded-full bg-[#141418]/70 hover:bg-zinc-800/90 text-zinc-300 hover:text-white border border-zinc-800/60 transition-opacity opacity-60 hover:opacity-100 cursor-pointer"
          >
            <ChevronRight className="w-5 h-5" />
          </button>
        )}

        {/* Series member position dots above LoupeToolbar */}
        {activeSeriesInfo && seriesMemberShots.length >= 2 && (
          <div
            onClick={(e) => e.stopPropagation()}
            className="absolute bottom-14 left-1/2 -translate-x-1/2 z-20 flex items-center gap-1.5 px-2.5 py-1 rounded-full bg-[#141418]/80 backdrop-blur-md border border-zinc-800/80"
          >
            {seriesMemberShots.map((memberShot) => {
              const isCur = memberShot.id === shot.id;
              return (
                <button
                  key={memberShot.primaryPath}
                  type="button"
                  title={memberShot.displayName}
                  onClick={() => setActiveId(memberShot.id)}
                  className={`rounded-full transition-all cursor-pointer ${
                    isCur ? "w-2.5 h-2.5 ring-2 ring-white" : "w-2 h-2 opacity-75 hover:opacity-100"
                  } ${
                    memberShot.flag === "pick"
                      ? "bg-emerald-400"
                      : memberShot.flag === "reject"
                        ? "bg-rose-400"
                        : "bg-zinc-400"
                  }`}
                />
              );
            })}
            {activeSeriesInfo.series.members.length > 20 && (
              <span className="text-[10px] text-zinc-400 tabular-nums">
                +{activeSeriesInfo.series.members.length - 20}
              </span>
            )}
          </div>
        )}

        <LoupeToolbar shot={shot} />
      </div>
    </div>
  );
}
