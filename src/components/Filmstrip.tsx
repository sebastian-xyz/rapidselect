import { useEffect, useMemo, useRef, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import {
  AlertTriangle,
  Ban,
  Check,
  Flag,
  Layers,
  Link2,
  Scissors,
  Sparkles,
  Star,
  Unlink,
} from "lucide-react";
import { useGalleryStore, useVisibleShots } from "../store/useGalleryStore";
import {
  buildFilmstripEntries,
  useSeriesStore,
  type FilmstripEntry,
  type PathSeriesRef,
} from "../store/useSeriesStore";
import { useT } from "../i18n";
import { formatBoundaryTooltip, getSeriesStyle } from "../utils/seriesStyle";
import {
  colorDotClass,
  mediaUrl,
  type FilmstripStackMode,
  type SeriesDto,
  type SeriesKind,
  type Shot,
} from "../types/gallery";

function collectOverlayKinds(
  primary: SeriesDto,
  paths: string[],
  byId: Record<string, SeriesDto>,
  membershipsByPath: Record<string, PathSeriesRef[]>,
  dismissedIds: Record<string, true>,
): SeriesKind[] {
  const out: SeriesKind[] = [];
  const seen = new Set<SeriesKind>([primary.kind]);
  for (const label of primary.labels ?? []) {
    if (label !== "similar" && !seen.has(label)) {
      seen.add(label);
      out.push(label);
    }
  }
  for (const p of paths) {
    const refs = membershipsByPath[p];
    if (!refs) continue;
    for (const ref of refs) {
      if (ref.seriesId === primary.id) continue;
      const other = byId[ref.seriesId];
      if (!other) continue;
      const effectiveKind =
        !other.confirmed && dismissedIds[other.id] && other.kind !== "similar"
          ? "similar"
          : other.kind;
      if (effectiveKind !== "similar" && !seen.has(effectiveKind)) {
        seen.add(effectiveKind);
        out.push(effectiveKind);
      }
    }
  }
  return out;
}

const loadedStripPaths = new Set<string>();

function StripImage({ path, alt }: { path: string; alt: string }) {
  const [retry, setRetry] = useState(0);
  const [loaded, setLoaded] = useState(() => loadedStripPaths.has(path));
  const imgRef = useRef<HTMLImageElement>(null);
  const retryTimerRef = useRef<number | null>(null);

  useEffect(() => {
    const img = imgRef.current;
    if (img && img.complete && img.naturalWidth > 0) {
      loadedStripPaths.add(path);
      setLoaded(true);
    }
    return () => {
      if (retryTimerRef.current !== null) {
        window.clearTimeout(retryTimerRef.current);
        retryTimerRef.current = null;
      }
    };
  }, [path, retry]);

  const src = retry === 0 ? mediaUrl("strip", path) : `${mediaUrl("strip", path)}&r=${retry}`;
  const isLoaded = loaded || loadedStripPaths.has(path);

  return (
    <img
      ref={imgRef}
      src={src}
      alt={alt}
      decoding="async"
      onLoad={() => {
        loadedStripPaths.add(path);
        setLoaded(true);
      }}
      onError={() => {
        if (retry < 3) {
          if (retryTimerRef.current !== null) window.clearTimeout(retryTimerRef.current);
          const delay = 220 * (retry + 1);
          retryTimerRef.current = window.setTimeout(() => {
            retryTimerRef.current = null;
            setRetry((r) => r + 1);
          }, delay);
        }
      }}
      className={`w-full h-full object-cover transition-opacity duration-100 ${
        isLoaded ? "opacity-100" : "opacity-0"
      }`}
    />
  );
}

export function Filmstrip() {
  const t = useT();
  const folderPath = useGalleryStore((s) => s.folderPath);
  const immichGeneration = useGalleryStore((s) => s.immichGeneration);
  const activeId = useGalleryStore((s) => s.activeId);
  const setActiveId = useGalleryStore((s) => s.setActiveId);
  const showToast = useGalleryStore((s) => s.showToast);
  const sortBy = useGalleryStore((s) => s.sortBy);
  const seriesEnabled = useGalleryStore((s) => s.settings.seriesEnabled ?? true);
  const stackMode: FilmstripStackMode = useGalleryStore(
    (s) => s.settings.filmstripStackMode ?? "collapsed",
  );
  const settingsProfile = useGalleryStore((s) => s.settings.shootingProfile ?? "general");
  const settingsOverrides = useGalleryStore((s) => s.settings.seriesOverrides);

  const byId = useSeriesStore((s) => s.byId);
  const byPath = useSeriesStore((s) => s.byPath);
  const membershipsByPath = useSeriesStore((s) => s.membershipsByPath);
  const dismissedIds = useSeriesStore((s) => s.dismissedIds);
  const pendingClusterSizes = useSeriesStore((s) => s.pendingClusterSizes);
  const presets = useSeriesStore((s) => s.presets);
  const sessionProfile = useSeriesStore((s) => s.sessionProfile);
  const sessionOverrides = useSeriesStore((s) => s.sessionOverrides);
  const confirmSeries = useSeriesStore((s) => s.confirmSeries);
  const dissolveSeries = useSeriesStore((s) => s.dissolveSeries);
  const splitSeriesAt = useSeriesStore((s) => s.splitSeriesAt);
  const mergeSeriesPair = useSeriesStore((s) => s.mergeSeriesPair);

  const [ctxMenu, setCtxMenu] = useState<{
    x: number;
    shot: Shot;
    series?: SeriesDto;
    memberIdx?: number;
    lastPath: string;
    nextShot?: Shot;
  } | null>(null);

  useEffect(() => {
    if (!ctxMenu) return;
    const onDown = () => setCtxMenu(null);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        setCtxMenu(null);
      }
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey, true);
    };
  }, [ctxMenu]);

  const visible = useVisibleShots();

  const effectiveCut = useMemo(() => {
    const prof = sessionProfile ?? settingsProfile;
    const ov = sessionOverrides ?? settingsOverrides ?? {};
    const preset = presets.find((p) => p.profile === prof);
    return ov.cut ?? preset?.cut ?? 0.35;
  }, [presets, sessionOverrides, sessionProfile, settingsOverrides, settingsProfile]);

  const entries = useMemo<FilmstripEntry[]>(() => {
    if (!seriesEnabled) {
      return visible.map((shot) => ({ kind: "single", shot }));
    }
    return buildFilmstripEntries(
      visible,
      byId,
      byPath,
      dismissedIds,
      activeId,
      stackMode,
      sortBy,
    );
  }, [activeId, byId, byPath, dismissedIds, seriesEnabled, sortBy, stackMode, visible]);

  const activeEntryIdx = useMemo(
    () =>
      entries.findIndex((e) =>
        e.kind === "single" ? e.shot.id === activeId : e.shots.some((s) => s.id === activeId),
      ),
    [activeId, entries],
  );

  const scrollRef = useRef<HTMLDivElement>(null);

  const virtualizer = useVirtualizer({
    horizontal: true,
    count: entries.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => 116,
    overscan: 5,
  });

  useEffect(() => {
    loadedStripPaths.clear();
  }, [folderPath, immichGeneration]);

  // Instant scroll alignment (no smooth animation lag during fast arrow-key scrubbing)
  useEffect(() => {
    if (activeEntryIdx >= 0) {
      virtualizer.scrollToIndex(activeEntryIdx, { align: "auto", behavior: "auto" });
    }
  }, [activeEntryIdx, entries.length, virtualizer]);

  if (visible.length === 0) return null;

  return (
    <div className="h-[112px] shrink-0 bg-[var(--ui-bar-sub)] border-t border-[var(--ui-border)] px-2 pt-2 pb-1.5">
      <div
        ref={scrollRef}
        className="h-full w-full overflow-x-auto overflow-y-hidden relative"
      >
        <div
          style={{
            width: `${virtualizer.getTotalSize()}px`,
            height: "100%",
            position: "relative",
          }}
        >
          {virtualizer.getVirtualItems().map((vItem) => {
            const entry = entries[vItem.index];
            if (!entry) return null;

            if (entry.kind === "stack") {
              const { series, cover, shots, pickedCount, rejectedCount } = entry;
              const style = getSeriesStyle(series.kind);
              const overlayKinds = collectOverlayKinds(
                series,
                shots.map((s) => s.primaryPath),
                byId,
                membershipsByPath,
                dismissedIds,
              );
              const overlayText = overlayKinds
                .map((k) => getSeriesStyle(k).shortTag || t(getSeriesStyle(k).labelKey))
                .join("+");
              const badgeLabel = style.shortTag
                ? `${style.shortTag} ${shots.length}`
                : String(shots.length);
              const boundaryTip = formatBoundaryTooltip(series.nextBoundary, effectiveCut, t);
              const stackTitle = [
                `${t(style.labelKey)} (${shots.length})`,
                overlayKinds.length > 0 ? `${t("seriesOverlayTooltip")} ${overlayText}` : null,
                series.tooLong ? t("seriesTooLongHint") : null,
                boundaryTip,
              ]
                .filter(Boolean)
                .join(" · ");

              const isStackActive = shots.some((s) => s.id === activeId);

              return (
                <div
                  key={`stack::${series.id}::${cover.id}`}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: `${vItem.size}px`,
                    height: "100%",
                    transform: `translateX(${vItem.start}px)`,
                  }}
                  className="px-1.5 pt-2 pb-0.5"
                >
                  <div className="relative w-full h-full">
                    {/* Layered stack back cards */}
                    <div
                      className={`absolute inset-0 translate-x-1.5 -translate-y-1.5 rounded-lg bg-zinc-800/80 border ${style.stackBack1} pointer-events-none`}
                    />
                    <div
                      className={`absolute inset-0 translate-x-0.5 -translate-y-0.5 rounded-lg bg-zinc-800 border ${style.stackBack2} pointer-events-none`}
                    />

                    <button
                      type="button"
                      onClick={() => setActiveId(cover.id)}
                      onContextMenu={(e) => {
                        if (!seriesEnabled) return;
                        e.preventDefault();
                        const nextEntry = entries[vItem.index + 1];
                        const nextShot = nextEntry
                          ? nextEntry.kind === "single"
                            ? nextEntry.shot
                            : nextEntry.shots[0]
                          : undefined;
                        setCtxMenu({
                          x: Math.min(e.clientX, window.innerWidth - 230),
                          shot: cover,
                          series,
                          memberIdx: 0,
                          lastPath: shots[shots.length - 1].primaryPath,
                          nextShot,
                        });
                      }}
                      title={stackTitle}
                      aria-label={stackTitle}
                      aria-current={isStackActive ? "true" : undefined}
                      className={`relative w-full h-full rounded-lg overflow-hidden bg-zinc-900 border-2 ${style.border} ${
                        series.confirmed ? "border-solid" : "border-dashed"
                      } hover:brightness-110 transition-all cursor-pointer flex items-center justify-center`}
                    >
                      <StripImage key={cover.previewPath} path={cover.previewPath} alt={cover.displayName} />

                      {/* Top-left stack count & type badge */}
                      <span
                        className={`absolute top-1 left-1 inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded bg-black/80 text-[9px] font-semibold max-w-[calc(100%-1.5rem)] ${style.text}`}
                      >
                        <Layers className="w-2.5 h-2.5 shrink-0" />
                        <span className="tabular-nums truncate">{badgeLabel}</span>
                        {overlayKinds.length > 0 && (
                          <span
                            title={`${t("seriesOverlayTooltip")} ${overlayText}`}
                            className="text-sky-300 shrink-0"
                          >
                            +{overlayKinds.length === 1 ? overlayText : overlayKinds.length}
                          </span>
                        )}
                      </span>

                      {series.tooLong && (
                        <span
                          title={t("seriesTooLongHint")}
                          className="absolute top-1 right-1 p-0.5 rounded bg-amber-500/85 text-black"
                        >
                          <AlertTriangle className="w-2.5 h-2.5" />
                        </span>
                      )}

                      {/* Bottom progress summary */}
                      <div className="absolute bottom-1 left-1 right-1 flex items-center justify-between px-1.5 py-0.5 rounded bg-black/75 text-[9px] tabular-nums">
                        <span className="inline-flex items-center gap-0.5 text-emerald-400">
                          <Check className="w-2.5 h-2.5" />
                          {pickedCount}
                        </span>
                        <span className="inline-flex items-center gap-0.5 text-rose-400">
                          <Ban className="w-2.5 h-2.5" />
                          {rejectedCount}
                        </span>
                      </div>
                    </button>
                  </div>
                </div>
              );
            }

            const { shot, series, isOutlier, isSeriesStart, isSeriesEnd } = entry;
            const isActive = shot.id === activeId;
            const dotCls = colorDotClass(shot.colorLabel);
            const style = series ? getSeriesStyle(series.kind) : null;
            const singleOverlayKinds = series
              ? collectOverlayKinds(series, [shot.primaryPath], byId, membershipsByPath, dismissedIds)
              : [];
            const singleOverlayText = singleOverlayKinds
              .map((k) => getSeriesStyle(k).shortTag || t(getSeriesStyle(k).labelKey))
              .join("+");
            const pendingSize = !series ? pendingClusterSizes[shot.primaryPath] : undefined;
            const boundaryTip =
              series && isSeriesEnd
                ? formatBoundaryTooltip(series.nextBoundary, effectiveCut, t)
                : undefined;

            return (
              <div
                key={shot.id}
                style={{
                  position: "absolute",
                  top: 0,
                  left: 0,
                  width: `${vItem.size}px`,
                  height: "100%",
                  transform: `translateX(${vItem.start}px)`,
                }}
                className={`pt-2 pb-0.5 ${
                  series
                    ? `${isSeriesStart ? "pl-2" : "pl-0.5"} ${isSeriesEnd ? "pr-2" : "pr-0.5"}`
                    : "px-1"
                }`}
              >
                {/* Top series bracket indicator */}
                {series && style && (
                  <div
                    title={boundaryTip}
                    className={`absolute top-0.5 h-[3px] ${
                      isSeriesStart ? "left-2 rounded-l-full" : "left-0"
                    } ${isSeriesEnd ? "right-2 rounded-r-full" : "right-0"} ${
                      series.confirmed
                        ? style.bar
                        : `border-t-2 border-dashed ${style.border}`
                    }`}
                  />
                )}
                {!series && pendingSize && pendingSize >= 2 && (
                  <div
                    title={`≥ ${pendingSize} (${t("seriesPendingLabel")})`}
                    className="absolute top-0.5 left-1 right-1 h-[3px] rounded-full bg-teal-500/40 animate-pulse"
                  />
                )}

                <button
                  type="button"
                  onClick={() => setActiveId(shot.id)}
                  onContextMenu={(e) => {
                    if (!seriesEnabled) return;
                    e.preventDefault();
                    const nextEntry = entries[vItem.index + 1];
                    const nextShot = nextEntry
                      ? nextEntry.kind === "single"
                        ? nextEntry.shot
                        : nextEntry.shots[0]
                      : undefined;
                    const canMergeNext =
                      nextShot &&
                      (!series || !series.members.includes(nextShot.primaryPath));
                    const hasAction = Boolean(series || canMergeNext);
                    if (!hasAction) return;
                    setCtxMenu({
                      x: Math.min(e.clientX, window.innerWidth - 230),
                      shot,
                      series,
                      memberIdx: entry.memberIdx,
                      lastPath: shot.primaryPath,
                      nextShot: canMergeNext ? nextShot : undefined,
                    });
                  }}
                  title={boundaryTip ? `${shot.displayName} · ${boundaryTip}` : shot.displayName}
                  aria-label={boundaryTip ? `${shot.displayName} · ${boundaryTip}` : shot.displayName}
                  aria-current={isActive ? "true" : undefined}
                  className={`relative w-full h-full rounded-lg overflow-hidden bg-zinc-900 border-2 transition-all cursor-pointer flex items-center justify-center ${
                    isActive
                      ? "border-emerald-500 ring-2 ring-emerald-500/40"
                      : shot.flag === "pick"
                        ? "border-emerald-500/80"
                        : shot.flag === "reject"
                          ? "border-rose-500/50 opacity-50"
                          : isOutlier
                            ? "border-amber-500/45 opacity-60"
                            : "border-zinc-700/60 hover:border-zinc-500"
                  }`}
                >
                  <StripImage key={shot.previewPath} path={shot.previewPath} alt={shot.displayName} />

                  {/* Top-left pair/raw indicator */}
                  <div className="absolute top-1 left-1 flex items-center gap-0.5 max-w-[calc(100%-1.5rem)]">
                    <span className="px-1 py-0.2 rounded bg-black/70 text-[9px] font-semibold text-zinc-200 shrink-0">
                      {shot.isPair ? "R+J" : shot.rawFile ? shot.rawFile.ext : shot.jpgFile?.ext}
                    </span>
                    {singleOverlayKinds.length > 0 && (
                      <span
                        title={`${t("seriesOverlayTooltip")} ${singleOverlayText}`}
                        className="px-1 py-0.2 rounded bg-sky-500/30 border border-sky-400/50 text-[8px] font-semibold text-sky-200 truncate"
                      >
                        +{singleOverlayKinds.length === 1 ? singleOverlayText : singleOverlayKinds.length}
                      </span>
                    )}
                  </div>

                  {/* Top-right flag badge */}
                  {shot.flag === "pick" && (
                    <span className="absolute top-1 right-1 p-0.5 rounded bg-emerald-600 text-white shadow">
                      <Flag className="w-2.5 h-2.5" />
                    </span>
                  )}
                  {shot.flag === "reject" && (
                    <span className="absolute top-1 right-1 p-0.5 rounded bg-rose-600 text-white shadow">
                      <Ban className="w-2.5 h-2.5" />
                    </span>
                  )}

                  {/* Bottom bar: stars + sharpest + outlier marker + color dot */}
                  {(shot.rating > 0 ||
                    dotCls ||
                    isOutlier ||
                    series?.sharpestMember === shot.primaryPath) && (
                    <div className="absolute bottom-1 left-1 right-1 flex items-center justify-between px-1 py-0.5 rounded bg-black/65">
                      <div className="flex items-center gap-0.5">
                        {shot.rating > 0 && (
                          <>
                            <Star className="w-2.5 h-2.5 text-amber-400 fill-amber-400" />
                            <span className="text-[9px] text-amber-300 font-semibold">
                              {shot.rating}
                            </span>
                          </>
                        )}
                      </div>
                      <div className="flex items-center gap-1">
                        {series?.sharpestMember === shot.primaryPath && (
                          <span title={t("seriesSharpestTooltip")} className="text-emerald-400">
                            <Sparkles className="w-2.5 h-2.5" />
                          </span>
                        )}
                        {isOutlier && (
                          <span className="w-2 h-2 rounded-full border border-amber-400 bg-amber-400/30" />
                        )}
                        {dotCls && <span className={`w-2 h-2 rounded-full ${dotCls}`} />}
                      </div>
                    </div>
                  )}
                </button>
              </div>
            );
          })}
        </div>
      </div>

      {/* Right-click context menu for manual split / merge / set tagging */}
      {ctxMenu && (
        <div
          role="menu"
          aria-label={t("seriesMenuTitle")}
          onMouseDown={(e) => e.stopPropagation()}
          style={{ left: `${Math.max(8, ctxMenu.x)}px` }}
          className="fixed bottom-[118px] z-50 w-56 rounded-xl border border-[var(--ui-border)] bg-[var(--ui-panel)] shadow-2xl p-1.5 text-xs space-y-0.5"
        >
          {ctxMenu.series &&
            !ctxMenu.series.confirmed &&
            ctxMenu.memberIdx !== undefined &&
            ctxMenu.memberIdx > 0 && (
              <button
                type="button"
                role="menuitem"
                onClick={async () => {
                  const prevPath = ctxMenu.series!.members[ctxMenu.memberIdx! - 1];
                  setCtxMenu(null);
                  if (await splitSeriesAt(prevPath, ctxMenu.shot.primaryPath)) {
                    showToast(t("seriesSplitToast"));
                  } else {
                    const err = useSeriesStore.getState().lastError;
                    if (err) showToast(err);
                  }
                }}
                className="w-full flex items-center gap-2 px-2.5 py-1.5 rounded-lg text-left text-[var(--ui-text)] hover:bg-[var(--ui-active)] cursor-pointer"
              >
                <Scissors className="w-3.5 h-3.5 text-teal-400 shrink-0" />
                <span>{t("seriesSplitBefore")}</span>
              </button>
            )}

          {ctxMenu.nextShot && (
            <button
              type="button"
              role="menuitem"
              onClick={async () => {
                const { lastPath, nextShot } = ctxMenu;
                setCtxMenu(null);
                if (nextShot) {
                  if (await mergeSeriesPair(lastPath, nextShot.primaryPath)) {
                    showToast(t("seriesMergedToast"));
                  } else {
                    const err = useSeriesStore.getState().lastError;
                    if (err) showToast(err);
                  }
                }
              }}
              className="w-full flex items-center gap-2 px-2.5 py-1.5 rounded-lg text-left text-[var(--ui-text)] hover:bg-[var(--ui-active)] cursor-pointer"
            >
              <Link2 className="w-3.5 h-3.5 text-teal-400 shrink-0" />
              <span>{t("seriesMergeNext")}</span>
            </button>
          )}

          {ctxMenu.series && !ctxMenu.series.confirmed && ctxMenu.series.members.length >= 2 && (
            <>
              <div className="my-1 border-t border-[var(--ui-border)]" />
              <button
                type="button"
                role="menuitem"
                onClick={async () => {
                  const members = ctxMenu.series!.members;
                  setCtxMenu(null);
                  const tag = await confirmSeries("hdr", members);
                  const err = useSeriesStore.getState().lastError;
                  if (tag && err) showToast(`${t("seriesPartialWriteWarning")}: ${err}`);
                  else if (tag) showToast(t("seriesConfirmedToast"));
                  else if (err) showToast(err);
                }}
                className="w-full flex items-center gap-2 px-2.5 py-1.5 rounded-lg text-left text-amber-300 hover:bg-[var(--ui-active)] cursor-pointer"
              >
                <Layers className="w-3.5 h-3.5 shrink-0" />
                <span>{t("seriesMarkAsHdr")}</span>
              </button>
              <button
                type="button"
                role="menuitem"
                onClick={async () => {
                  const members = ctxMenu.series!.members;
                  setCtxMenu(null);
                  const tag = await confirmSeries("focusStack", members);
                  const err = useSeriesStore.getState().lastError;
                  if (tag && err) showToast(`${t("seriesPartialWriteWarning")}: ${err}`);
                  else if (tag) showToast(t("seriesConfirmedToast"));
                  else if (err) showToast(err);
                }}
                className="w-full flex items-center gap-2 px-2.5 py-1.5 rounded-lg text-left text-violet-300 hover:bg-[var(--ui-active)] cursor-pointer"
              >
                <Layers className="w-3.5 h-3.5 shrink-0" />
                <span>{t("seriesMarkAsStack")}</span>
              </button>
              <button
                type="button"
                role="menuitem"
                onClick={async () => {
                  const members = ctxMenu.series!.members;
                  setCtxMenu(null);
                  const tag = await confirmSeries("panorama", members);
                  const err = useSeriesStore.getState().lastError;
                  if (tag && err) showToast(`${t("seriesPartialWriteWarning")}: ${err}`);
                  else if (tag) showToast(t("seriesConfirmedToast"));
                  else if (err) showToast(err);
                }}
                className="w-full flex items-center gap-2 px-2.5 py-1.5 rounded-lg text-left text-sky-300 hover:bg-[var(--ui-active)] cursor-pointer"
              >
                <Layers className="w-3.5 h-3.5 shrink-0" />
                <span>{t("seriesMarkAsPanorama")}</span>
              </button>
            </>
          )}

          {ctxMenu.series && ctxMenu.series.confirmed && (
            <button
              type="button"
              role="menuitem"
              onClick={async () => {
                const tag = ctxMenu.series!.id;
                setCtxMenu(null);
                const ok = await dissolveSeries(tag);
                const err = useSeriesStore.getState().lastError;
                if (!ok) showToast(err ?? t("seriesPartialWriteWarning"));
                else if (err) showToast(`${t("seriesPartialWriteWarning")}: ${err}`);
                else showToast(t("seriesDissolvedToast"));
              }}
              className="w-full flex items-center gap-2 px-2.5 py-1.5 rounded-lg text-left text-rose-300 hover:bg-[var(--ui-active)] cursor-pointer"
            >
              <Unlink className="w-3.5 h-3.5 shrink-0" />
              <span>{t("seriesDissolveButton")}</span>
            </button>
          )}
        </div>
      )}
    </div>
  );
}
