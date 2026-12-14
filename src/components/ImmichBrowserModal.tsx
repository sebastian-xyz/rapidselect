import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  AlertTriangle,
  Calendar,
  Cloud,
  FolderOpen,
  Images,
  Inbox,
  Loader2,
  RefreshCw,
  Search,
  Settings,
  Users,
  X,
} from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import {
  IMMICH_PATH_PREFIX,
  mediaUrl,
  type ImmichAlbum,
  type ImmichTimelineBucket,
} from "../types/gallery";
import { ModalFrame } from "./ModalFrame";

type BrowserTab = "albums" | "timeline" | "notInAlbum";

function formatTimelineMonth(timeBucket: string, langPref: string): string {
  const match = /^(\d{4})-(\d{2})/.exec(timeBucket.trim());
  if (!match) return timeBucket;
  const year = Number(match[1]);
  const month = Number(match[2]);
  if (!Number.isFinite(year) || month < 1 || month > 12) return timeBucket;
  const date = new Date(Date.UTC(year, month - 1, 1));
  const locale =
    langPref === "de"
      ? "de-DE"
      : langPref === "en"
        ? "en-US"
        : typeof navigator !== "undefined"
          ? navigator.language
          : "de-DE";
  try {
    return new Intl.DateTimeFormat(locale, {
      year: "numeric",
      month: "long",
      timeZone: "UTC",
    }).format(date);
  } catch {
    return `${match[1]}-${match[2]}`;
  }
}

export function ImmichBrowserModal() {
  const t = useT();
  const headingId = useId();
  const immichStatus = useGalleryStore((s) => s.immichStatus);
  const langPref = useGalleryStore((s) => s.settings.language);
  const setShowImmichBrowser = useGalleryStore((s) => s.setShowImmichBrowser);
  const setShowSettings = useGalleryStore((s) => s.setShowSettings);
  const openImmichSource = useGalleryStore((s) => s.openImmichSource);

  const [tab, setTab] = useState<BrowserTab>("albums");
  const [albums, setAlbums] = useState<ImmichAlbum[]>([]);
  const [timeline, setTimeline] = useState<ImmichTimelineBucket[]>([]);
  const [search, setSearch] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mountedRef = useRef(true);
  const requestSeqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadData = useCallback(async () => {
    if (!immichStatus?.configured) return;
    const seq = ++requestSeqRef.current;
    setLoading(true);
    setError(null);
    try {
      const [albumList, buckets] = await Promise.all([
        invoke<ImmichAlbum[]>("immich_list_albums"),
        invoke<ImmichTimelineBucket[]>("immich_list_timeline"),
      ]);
      if (!mountedRef.current || seq !== requestSeqRef.current) return;
      setAlbums(albumList);
      setTimeline(buckets);
    } catch (err) {
      if (!mountedRef.current || seq !== requestSeqRef.current) return;
      setError(String(err));
    } finally {
      if (mountedRef.current && seq === requestSeqRef.current) {
        setLoading(false);
      }
    }
  }, [immichStatus?.configured]);

  useEffect(() => {
    void loadData();
  }, [loadData]);

  const filteredAlbums = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return albums;
    return albums.filter((a) => a.albumName.toLowerCase().includes(q));
  }, [albums, search]);

  const groupedTimeline = useMemo(() => {
    const map = new Map<string, ImmichTimelineBucket[]>();
    for (const b of timeline) {
      const year = b.timeBucket.slice(0, 4) || "—";
      const list = map.get(year) ?? [];
      list.push(b);
      map.set(year, list);
    }
    return Array.from(map.entries());
  }, [timeline]);

  const openAlbum = (album: ImmichAlbum) => {
    setShowImmichBrowser(false);
    void openImmichSource({
      kind: "album",
      albumId: album.id,
      albumName: album.albumName,
    });
  };

  const openMonth = (bucket: ImmichTimelineBucket) => {
    const label = formatTimelineMonth(bucket.timeBucket, langPref);
    setShowImmichBrowser(false);
    void openImmichSource({
      kind: "timelineMonth",
      timeBucket: bucket.timeBucket,
      label,
    });
  };

  const openNotInAlbum = () => {
    setShowImmichBrowser(false);
    void openImmichSource({ kind: "notInAlbum", label: t("immichTabNotInAlbum") });
  };

  return (
    <ModalFrame
      labelledBy={headingId}
      onClose={() => setShowImmichBrowser(false)}
      backdropClassName="fixed inset-0 z-50 bg-black/70 backdrop-blur-xs flex items-center justify-center p-4"
      className="w-full max-w-2xl max-h-[85vh] flex flex-col rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
    >
      {/* Header */}
      <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between gap-3 shrink-0">
        <div className="flex items-center gap-2 min-w-0">
          <Cloud className="w-4 h-4 text-sky-400 shrink-0" />
          <h2 id={headingId} className="font-semibold text-[var(--ui-text)] truncate">
            {t("immichBrowserTitle")}
          </h2>
          {immichStatus?.configured && immichStatus.serverUrl && (
            <span className="hidden sm:inline text-[11px] font-mono text-[var(--ui-text-muted)] truncate">
              · {immichStatus.serverUrl}
            </span>
          )}
        </div>
        <div className="flex items-center gap-1 shrink-0">
          {immichStatus?.configured && (
            <button
              type="button"
              onClick={() => void loadData()}
              disabled={loading}
              aria-label={t("immichRefreshTooltip")}
              title={t("immichRefreshTooltip")}
              className="p-1.5 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer disabled:opacity-50"
            >
              <RefreshCw className={`w-3.5 h-3.5 ${loading ? "animate-spin" : ""}`} />
            </button>
          )}
          <button
            type="button"
            onClick={() => {
              setShowImmichBrowser(false);
              setShowSettings(true);
            }}
            aria-label={t("settings")}
            title={t("settings")}
            className="p-1.5 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
          >
            <Settings className="w-3.5 h-3.5" />
          </button>
          <button
            type="button"
            aria-label={t("close")}
            title={t("close")}
            onClick={() => setShowImmichBrowser(false)}
            className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>
      </div>

      {/* Unconfigured guide */}
      {!immichStatus?.configured ? (
        <div className="p-8 flex flex-col items-center text-center gap-4">
          <div className="w-12 h-12 rounded-2xl bg-sky-500/15 border border-sky-500/30 flex items-center justify-center">
            <Cloud className="w-6 h-6 text-sky-400" />
          </div>
          <p className="text-xs text-[var(--ui-text-secondary)] max-w-md leading-relaxed">
            {t("immichNotConfiguredPrompt")}
          </p>
          <p className="text-[11px] text-[var(--ui-text-muted)] max-w-md leading-relaxed">
            {t("immichSchemaHint")}
          </p>
          <button
            type="button"
            onClick={() => {
              setShowImmichBrowser(false);
              setShowSettings(true);
            }}
            className="inline-flex items-center gap-2 px-4 py-2 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-medium cursor-pointer"
          >
            <Settings className="w-3.5 h-3.5" />
            <span>{t("immichOpenSettings")}</span>
          </button>
        </div>
      ) : (
        <>
          {/* Tabs */}
          <div className="px-5 pt-3 pb-2 border-b border-[var(--ui-border)] flex items-center justify-between gap-3 shrink-0">
            <div
              role="tablist"
              aria-label={t("immichBrowserTitle")}
              className="flex items-center gap-1 bg-[var(--ui-bar-sub)] p-0.5 rounded-lg border border-[var(--ui-border)]"
            >
              <button
                type="button"
                role="tab"
                aria-selected={tab === "albums"}
                onClick={() => setTab("albums")}
                className={`flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium transition-colors cursor-pointer ${
                  tab === "albums"
                    ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                    : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <Images className="w-3.5 h-3.5" />
                <span>{t("immichTabAlbums")}</span>
                <span className="text-[10px] opacity-70 tabular-nums">{albums.length}</span>
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={tab === "timeline"}
                onClick={() => setTab("timeline")}
                className={`flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium transition-colors cursor-pointer ${
                  tab === "timeline"
                    ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                    : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <Calendar className="w-3.5 h-3.5" />
                <span>{t("immichTabTimeline")}</span>
                <span className="text-[10px] opacity-70 tabular-nums">{timeline.length}</span>
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={tab === "notInAlbum"}
                onClick={() => setTab("notInAlbum")}
                className={`flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-medium transition-colors cursor-pointer ${
                  tab === "notInAlbum"
                    ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                    : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <Inbox className="w-3.5 h-3.5" />
                <span>{t("immichTabNotInAlbum")}</span>
              </button>
            </div>

            {tab === "albums" && (
              <div className="relative flex-1 max-w-[220px]">
                <Search className="w-3.5 h-3.5 text-[var(--ui-text-subtle)] absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
                <input
                  type="text"
                  value={search}
                  onChange={(e) => setSearch(e.target.value)}
                  aria-label={t("immichSearchAlbumsPlaceholder")}
                  placeholder={t("immichSearchAlbumsPlaceholder")}
                  className="w-full pl-8 pr-2.5 py-1.5 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] placeholder:text-[var(--ui-text-subtle)] focus:outline-none focus:border-emerald-500"
                />
              </div>
            )}
          </div>

          {error && (
            <div
              role="alert"
              className="mx-5 mt-3 flex items-start gap-2 px-3 py-2 rounded-lg text-xs border bg-rose-500/10 border-rose-500/40 text-rose-400"
            >
              <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
              <span className="break-words">{error}</span>
            </div>
          )}

          {/* Content */}
          <div className="p-5 overflow-y-auto flex-1 min-h-[280px]">
            {loading && albums.length === 0 && timeline.length === 0 ? (
              <div
                role="status"
                aria-live="polite"
                className="h-56 flex items-center justify-center gap-2 text-xs text-[var(--ui-text-muted)]"
              >
                <Loader2 className="w-4 h-4 animate-spin text-sky-400" />
                <span>{t("immichLoading")}</span>
              </div>
            ) : tab === "albums" ? (
              filteredAlbums.length === 0 ? (
                <div className="h-48 flex items-center justify-center text-xs text-[var(--ui-text-muted)]">
                  {t("immichNoAlbums")}
                </div>
              ) : (
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                  {filteredAlbums.map((album) => (
                    <button
                      key={album.id}
                      type="button"
                      onClick={() => openAlbum(album)}
                      className="flex items-center gap-3 p-2.5 rounded-xl bg-[var(--ui-input)]/70 hover:bg-[var(--ui-control)] border border-[var(--ui-border)] hover:border-emerald-500/50 text-left transition-colors cursor-pointer group"
                    >
                      <div className="w-12 h-12 rounded-lg bg-[#121214] overflow-hidden shrink-0 flex items-center justify-center border border-[var(--ui-border)]">
                        {album.albumThumbnailAssetId ? (
                          <img
                            src={mediaUrl(
                              "strip",
                              `${IMMICH_PATH_PREFIX}${album.albumThumbnailAssetId}`,
                            )}
                            alt=""
                            loading="lazy"
                            className="w-full h-full object-cover"
                          />
                        ) : (
                          <Images className="w-5 h-5 text-zinc-600" />
                        )}
                      </div>
                      <div className="min-w-0 flex-1">
                        <div className="font-medium text-xs text-[var(--ui-text)] truncate group-hover:text-emerald-400 transition-colors">
                          {album.albumName}
                        </div>
                        <div className="flex items-center gap-2 mt-0.5 text-[11px] text-[var(--ui-text-muted)]">
                          <span className="tabular-nums">
                            {album.assetCount} {t("immichAssetsCount")}
                          </span>
                          {album.shared && (
                            <span className="inline-flex items-center gap-0.5 text-sky-400">
                              <Users className="w-3 h-3" />
                              {t("immichSharedBadge")}
                            </span>
                          )}
                        </div>
                      </div>
                    </button>
                  ))}
                </div>
              )
            ) : tab === "timeline" ? (
              groupedTimeline.length === 0 ? (
                <div className="h-48 flex items-center justify-center text-xs text-[var(--ui-text-muted)]">
                  {t("immichNoTimeline")}
                </div>
              ) : (
                <div className="space-y-4">
                  {groupedTimeline.map(([year, buckets]) => (
                    <div key={year} className="space-y-2">
                      <div className="text-[11px] font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
                        {year}
                      </div>
                      <div className="grid grid-cols-2 sm:grid-cols-3 gap-2">
                        {buckets.map((bucket) => {
                          const label = formatTimelineMonth(bucket.timeBucket, langPref);
                          return (
                            <button
                              key={bucket.timeBucket}
                              type="button"
                              onClick={() => openMonth(bucket)}
                              className="flex items-center justify-between gap-2 px-3 py-2.5 rounded-xl bg-[var(--ui-input)]/70 hover:bg-[var(--ui-control)] border border-[var(--ui-border)] hover:border-emerald-500/50 text-left transition-colors cursor-pointer"
                            >
                              <span className="text-xs font-medium text-[var(--ui-text)] truncate">
                                {label}
                              </span>
                              <span className="text-[11px] text-[var(--ui-text-muted)] tabular-nums shrink-0">
                                {bucket.count}
                              </span>
                            </button>
                          );
                        })}
                      </div>
                    </div>
                  ))}
                </div>
              )
            ) : (
              <div className="p-6 rounded-xl bg-[var(--ui-input)]/60 border border-[var(--ui-border)] flex flex-col items-center text-center gap-3">
                <Inbox className="w-8 h-8 text-sky-400" />
                <h3 className="font-semibold text-sm text-[var(--ui-text)]">
                  {t("immichNotInAlbumTitle")}
                </h3>
                <p className="text-xs text-[var(--ui-text-muted)] max-w-md leading-relaxed">
                  {t("immichNotInAlbumDesc")}
                </p>
                <button
                  type="button"
                  onClick={openNotInAlbum}
                  className="mt-1 inline-flex items-center gap-2 px-4 py-2 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-medium cursor-pointer"
                >
                  <FolderOpen className="w-3.5 h-3.5" />
                  <span>{t("immichOpenNotInAlbum")}</span>
                </button>
              </div>
            )}
          </div>
        </>
      )}
    </ModalFrame>
  );
}
