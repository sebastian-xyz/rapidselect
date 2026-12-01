import { useMemo } from "react";
import {
  Ban,
  CircleDashed,
  Cloud,
  Columns2,
  ExternalLink,
  EyeOff,
  FastForward,
  Flag,
  FolderOutput,
  FolderPlus,
  FolderTree,
  HelpCircle,
  Info,
  Layers,
  LayoutGrid,
  Maximize2,
  RefreshCw,
  Settings,
  Trash2,
} from "lucide-react";
import { useGalleryStore, useVisibleShots } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { Dropdown } from "./Dropdown";
import { RecentFoldersMenu } from "./RecentFoldersMenu";
import { AdvancedFilterMenu } from "./AdvancedFilterMenu";
import { SeriesMenu } from "./SeriesMenu";
import {
  splitFolderDisplay,
  type SortBy,
  type StatusFilter,
  type ViewMode,
} from "../types/gallery";

interface TopBarProps {
  onOpenFolder: () => void;
}

export function TopBar({ onOpenFolder }: TopBarProps) {
  const t = useT();
  const sourceMode = useGalleryStore((s) => s.sourceMode);
  const folderPath = useGalleryStore((s) => s.folderPath);
  const immichSourceLabel = useGalleryStore((s) => s.immichSourceLabel);
  const immichSyncingMetadata = useGalleryStore((s) => s.immichSyncingMetadata);
  const immichConfigured = useGalleryStore((s) => s.immichStatus?.configured ?? false);
  const shots = useGalleryStore((s) => s.shots);
  const viewMode = useGalleryStore((s) => s.viewMode);
  const sortBy = useGalleryStore((s) => s.sortBy);
  const statusFilter = useGalleryStore((s) => s.statusFilter);
  const layout = useGalleryStore((s) => s.layout);
  const showInfo = useGalleryStore((s) => s.showInfo);
  const autoAdvance = useGalleryStore((s) => s.settings.autoAdvance);
  const includeSubfolders = useGalleryStore((s) => s.settings.includeSubfolders);

  const toggleSubfolders = useGalleryStore((s) => s.toggleSubfolders);
  const setViewMode = useGalleryStore((s) => s.setViewMode);
  const setSortBy = useGalleryStore((s) => s.setSortBy);
  const setStatusFilter = useGalleryStore((s) => s.setStatusFilter);
  const setLayout = useGalleryStore((s) => s.setLayout);
  const toggleInfo = useGalleryStore((s) => s.toggleInfo);
  const toggleLightsOut = useGalleryStore((s) => s.toggleLightsOut);
  const setShowSettings = useGalleryStore((s) => s.setShowSettings);
  const setShowHelp = useGalleryStore((s) => s.setShowHelp);
  const setShowBatch = useGalleryStore((s) => s.setShowBatch);
  const setShowImmichBrowser = useGalleryStore((s) => s.setShowImmichBrowser);
  const refreshImmichSource = useGalleryStore((s) => s.refreshImmichSource);
  const requestDeleteAllRejected = useGalleryStore((s) => s.requestDeleteAllRejected);
  const saveSettings = useGalleryStore((s) => s.saveSettings);
  const openInRapidRaw = useGalleryStore((s) => s.openInRapidRaw);
  const showToast = useGalleryStore((s) => s.showToast);

  const isImmich = sourceMode === "immich";
  const hasSource = Boolean(folderPath || isImmich);

  const { pickedCount, rejectedCount, unflaggedCount } = useMemo(() => {
    let picked = 0;
    let rejected = 0;
    for (const s of shots) {
      if (s.flag === "pick") picked++;
      else if (s.flag === "reject") rejected++;
    }
    return {
      pickedCount: picked,
      rejectedCount: rejected,
      unflaggedCount: shots.length - picked - rejected,
    };
  }, [shots]);

  const visibleCount = useVisibleShots().length;
  const folderDisplay = folderPath ? splitFolderDisplay(folderPath) : null;

  const filters: { id: StatusFilter; label: string; count: number; accent?: string }[] = [
    { id: "all", label: t("all"), count: shots.length },
    { id: "picked", label: t("picked"), count: pickedCount, accent: "text-emerald-500" },
    { id: "unflagged", label: t("unflagged"), count: unflaggedCount },
    { id: "rejected", label: t("rejected"), count: rejectedCount, accent: "text-rose-500" },
  ];

  return (
    <header className="h-12 shrink-0 px-3 bg-[var(--ui-bar)] border-b border-[var(--ui-border)] flex items-center justify-between gap-2 text-xs text-[var(--ui-text)] relative z-30">
      {/* Left: Folder picker + Immich picker + Subfolders/Refresh + Source name */}
      <div className="flex items-center gap-1.5 min-w-0">
        <RecentFoldersMenu onOpenFolder={onOpenFolder} />

        <button
          onClick={() => setShowImmichBrowser(true)}
          title={t("immichOpenTooltip")}
          aria-label={t("immichOpen")}
          className={`p-1.5 rounded-md border transition-colors cursor-pointer shrink-0 ${
            isImmich
              ? "bg-sky-500/20 border-sky-500/60 text-sky-400"
              : immichConfigured
                ? "bg-[var(--ui-input)] border-[var(--ui-border)] text-sky-400 hover:border-sky-500/50"
                : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
          }`}
        >
          <Cloud className="w-3.5 h-3.5" />
        </button>

        {!isImmich ? (
          <button
            onClick={() => void toggleSubfolders()}
            title={includeSubfolders ? t("subfoldersOn") : t("subfoldersOff")}
            className={`p-1.5 rounded-md border transition-colors cursor-pointer shrink-0 ${
              includeSubfolders
                ? "bg-emerald-500/20 border-emerald-500/60 text-emerald-500"
                : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
            }`}
          >
            <FolderTree className="w-3.5 h-3.5" />
          </button>
        ) : (
          <button
            onClick={() => void refreshImmichSource()}
            title={immichSyncingMetadata ? t("immichSyncingMetadata") : t("immichRefreshTooltip")}
            className="p-1.5 rounded-md border bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] transition-colors cursor-pointer shrink-0"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${immichSyncingMetadata ? "animate-spin text-sky-400" : ""}`} />
          </button>
        )}

        {isImmich && immichSourceLabel ? (
          <button
            onClick={() => setShowImmichBrowser(true)}
            title={t("immichOpenTooltip")}
            className="flex items-center gap-1.5 min-w-0 ml-1 hover:text-sky-400 transition-colors cursor-pointer"
          >
            <span className="font-medium text-[var(--ui-text)] truncate max-w-[160px]">
              {immichSourceLabel}
            </span>
            <span className="text-[var(--ui-text-muted)] tabular-nums shrink-0">
              {visibleCount}/{shots.length}
            </span>
          </button>
        ) : (
          folderDisplay && (
            <div className="flex items-center gap-1.5 min-w-0 ml-1" title={folderPath ?? ""}>
              <span className="truncate max-w-[220px]">
                {folderDisplay.parent && (
                  <span className="text-[var(--ui-text-muted)] font-normal">
                    {folderDisplay.parent} /{" "}
                  </span>
                )}
                <span className="font-medium text-[var(--ui-text)]">{folderDisplay.name}</span>
              </span>
              <span className="text-[var(--ui-text-muted)] tabular-nums shrink-0">
                {visibleCount}/{shots.length}
              </span>
            </div>
          )
        )}
      </div>

      {/* Center: ViewMode + Icon Status Filter + Advanced Filter + Trash Rejected + Sort */}
      {hasSource && (
        <div className="flex items-center gap-1.5">
          <Dropdown<ViewMode>
            compact
            value={viewMode}
            onChange={(v) => void setViewMode(v)}
            title={t("settingsDefaultViewMode")}
            className="w-[92px]"
            options={[
              { value: "smartPair", label: "RAW+JPG", title: t("viewSmartPairTitle") },
              { value: "rawOnly", label: "RAW", title: t("viewRawOnlyTitle") },
              { value: "jpgOnly", label: "JPG", title: t("viewJpgOnlyTitle") },
              { value: "allSeparate", label: t("all"), title: t("viewAllSeparateTitle") },
            ]}
          />

          <div className="flex items-center bg-[var(--ui-bar-sub)] p-0.5 rounded-md border border-[var(--ui-border)]">
            {filters.map((f) => (
              <button
                key={f.id}
                onClick={() => setStatusFilter(f.id)}
                title={`${f.label} (${f.count})`}
                aria-label={`${f.label} (${f.count})`}
                className={`flex items-center gap-1 px-2 py-1 rounded text-[11px] font-medium transition-colors cursor-pointer ${
                  statusFilter === f.id
                    ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                    : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                {f.id === "all" && <Layers className="w-3.5 h-3.5" />}
                {f.id === "picked" && <Flag className="w-3.5 h-3.5 text-emerald-500" />}
                {f.id === "unflagged" && <CircleDashed className="w-3.5 h-3.5" />}
                {f.id === "rejected" && <Ban className="w-3.5 h-3.5 text-rose-500" />}
                <span className={`tabular-nums ${f.accent ?? "text-[var(--ui-text-subtle)]"}`}>
                  {f.count}
                </span>
              </button>
            ))}
          </div>

          <AdvancedFilterMenu />
          <SeriesMenu />

          {rejectedCount > 0 && (
            <button
              onClick={requestDeleteAllRejected}
              title={`${t("trashRejectedPrefix")} ${rejectedCount} ${t("trashRejectedSuffix")}`}
              aria-label={`${t("trashRejectedPrefix")} ${rejectedCount} ${t("trashRejectedSuffix")}`}
              className="flex items-center gap-1 px-2 py-1 rounded-md bg-rose-500/15 border border-rose-500/40 text-rose-500 hover:bg-rose-500/25 text-[11px] font-medium transition-colors cursor-pointer"
            >
              <Trash2 className="w-3.5 h-3.5" />
              <span className="tabular-nums">{rejectedCount}</span>
            </button>
          )}

          <Dropdown<SortBy>
            compact
            value={sortBy}
            onChange={(v) => void setSortBy(v)}
            title={t("sortTitle")}
            className="w-[100px]"
            options={[
              { value: "nameAsc", label: t("sortNameAsc") },
              { value: "nameDesc", label: t("sortNameDesc") },
              { value: "dateAsc", label: t("sortDateAsc") },
              { value: "dateDesc", label: t("sortDateDesc") },
              { value: "sizeDesc", label: t("sortSizeDesc") },
            ]}
          />
        </div>
      )}

      {/* Right: Layout, Auto-Advance, Lights-Out, Info, Batch, RapidRAW, Settings, Help */}
      <div className="flex items-center gap-1 shrink-0">
        {hasSource && (
          <>
            <div className="flex items-center bg-[var(--ui-bar-sub)] p-0.5 rounded-md border border-[var(--ui-border)]">
              <button
                onClick={() => setLayout("loupe")}
                title={t("layoutLoupeTitle")}
                className={`p-1.5 rounded transition-colors cursor-pointer ${
                  layout === "loupe"
                    ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                    : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <Maximize2 className="w-3.5 h-3.5" />
              </button>
              <button
                onClick={() => setLayout("grid")}
                title={t("layoutGridTitle")}
                className={`p-1.5 rounded transition-colors cursor-pointer ${
                  layout === "grid"
                    ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                    : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <LayoutGrid className="w-3.5 h-3.5" />
              </button>
              <button
                onClick={() => setLayout("compare")}
                title={t("layoutCompareTitle")}
                className={`p-1.5 rounded transition-colors cursor-pointer ${
                  layout === "compare"
                    ? "bg-[var(--ui-active)] text-[var(--ui-text)] shadow-xs"
                    : "text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                }`}
              >
                <Columns2 className="w-3.5 h-3.5" />
              </button>
            </div>

            <button
              onClick={() => {
                const next = !autoAdvance;
                void saveSettings({ autoAdvance: next });
                showToast(next ? t("autoAdvanceOn") : t("autoAdvanceOff"));
              }}
              title={t("autoAdvanceTitle")}
              className={`p-1.5 rounded-md border transition-colors cursor-pointer ${
                autoAdvance
                  ? "bg-emerald-500/20 border-emerald-500/50 text-emerald-500"
                  : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
              }`}
            >
              <FastForward className="w-3.5 h-3.5" />
            </button>

            <button
              onClick={toggleLightsOut}
              title={t("lightsOutTitle")}
              className="p-1.5 rounded-md border bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] transition-colors cursor-pointer"
            >
              <EyeOff className="w-3.5 h-3.5" />
            </button>

            <button
              onClick={toggleInfo}
              title={t("infoTitle")}
              className={`p-1.5 rounded-md border transition-colors cursor-pointer ${
                showInfo
                  ? "bg-[var(--ui-control-hover)] border-[var(--ui-border)] text-[var(--ui-text)]"
                  : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
              }`}
            >
              <Info className="w-3.5 h-3.5" />
            </button>

            <button
              onClick={() => setShowBatch(true)}
              disabled={pickedCount === 0 && !(isImmich && rejectedCount > 0)}
              title={isImmich ? t("immichBatchButtonTitle") : t("batchButtonTitle")}
              aria-label={t("batchSelection")}
              className="p-1.5 rounded-md bg-[var(--ui-input)] border border-[var(--ui-border)] text-[var(--ui-text-secondary)] hover:text-[var(--ui-text)] hover:border-emerald-500/50 disabled:opacity-40 transition-colors cursor-pointer"
            >
              {isImmich ? (
                <FolderPlus className="w-3.5 h-3.5 text-sky-400" />
              ) : (
                <FolderOutput className="w-3.5 h-3.5 text-emerald-500" />
              )}
            </button>

            <button
              onClick={(e) => void openInRapidRaw(e.shiftKey ? "folder" : "current")}
              title={isImmich ? t("immichRapidRawTooltip") : t("rapidrawButtonTitle")}
              className="flex items-center gap-1.5 px-2.5 py-1.5 rounded-md bg-emerald-600 hover:bg-emerald-500 text-white font-medium transition-colors cursor-pointer ml-0.5"
            >
              <ExternalLink className="w-3.5 h-3.5" />
              <span>RapidRAW</span>
              {pickedCount > 0 && (
                <span className="px-1.5 py-0.2 rounded bg-emerald-900/70 text-emerald-100 text-[10px] tabular-nums">
                  {pickedCount}
                </span>
              )}
            </button>
          </>
        )}

        <button
          onClick={() => setShowSettings(true)}
          title={t("settings")}
          className="p-1.5 rounded-md text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] transition-colors cursor-pointer"
        >
          <Settings className="w-4 h-4" />
        </button>

        <button
          onClick={() => setShowHelp(true)}
          title={`${t("shortcuts")} (?)`}
          className="p-1.5 rounded-md text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] transition-colors cursor-pointer"
        >
          <HelpCircle className="w-4 h-4" />
        </button>
      </div>
    </header>
  );
}
