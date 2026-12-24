import { ArrowDown, ArrowUp, Clock, Cloud, FolderOpen } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { splitFolderDisplay } from "../types/gallery";

interface EmptyStateProps {
  isDragging: boolean;
  onOpenFolder: () => void;
}

export function EmptyState({ isDragging, onOpenFolder }: EmptyStateProps) {
  const t = useT();
  const recentFolders = useGalleryStore((s) => s.settings.recentFolders);
  const openFolder = useGalleryStore((s) => s.openFolder);
  const setShowImmichBrowser = useGalleryStore((s) => s.setShowImmichBrowser);

  return (
    <main
      aria-label="RapidSelect"
      className="flex-1 flex flex-col items-center justify-center p-8 text-center bg-[#121214]"
    >
      <div
        className={`max-w-lg w-full rounded-2xl border-2 border-dashed p-9 transition-colors ${
          isDragging
            ? "border-emerald-400 bg-emerald-500/10"
            : "border-zinc-800 bg-[#16161a]/90"
        }`}
      >
        <img
          src="/icon.png"
          alt=""
          aria-hidden="true"
          draggable={false}
          className="w-16 h-16 rounded-2xl mx-auto mb-5 shadow-lg shadow-black/40 border border-zinc-700/50"
        />

        <h1 className="text-xl font-semibold tracking-tight text-zinc-100 mb-2">RapidSelect</h1>
        <p className="text-sm text-zinc-400 leading-relaxed mb-6">{t("emptySubtitle")}</p>

        <div className="flex flex-wrap items-center justify-center gap-2.5">
          <button
            type="button"
            onClick={onOpenFolder}
            title={t("openFolderShortcut")}
            aria-label={t("openFolderShortcut")}
            className="inline-flex items-center gap-2 px-5 py-2.5 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white text-sm font-medium transition-colors cursor-pointer shadow-lg shadow-emerald-950/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-emerald-400"
          >
            <FolderOpen className="w-4 h-4" />
            {t("openFolder")}
          </button>

          <button
            type="button"
            onClick={() => setShowImmichBrowser(true)}
            title={t("immichOpenTooltip")}
            aria-label={t("immichOpenTooltip")}
            className="inline-flex items-center gap-2 px-4 py-2.5 rounded-lg bg-zinc-800/90 hover:bg-zinc-700 border border-zinc-700 text-zinc-100 text-sm font-medium transition-colors cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-sky-400"
          >
            <Cloud className="w-4 h-4 text-sky-400" />
            {t("immichOpen")}
          </button>
        </div>

        {recentFolders.length > 0 && (
          <section
            aria-labelledby="recent-folders-heading"
            className="mt-6 pt-5 border-t border-zinc-800/80 text-left"
          >
            <h2
              id="recent-folders-heading"
              className="flex items-center gap-1.5 text-[11px] font-semibold uppercase tracking-wider text-zinc-500 mb-2"
            >
              <Clock className="w-3 h-3" aria-hidden="true" />
              <span>{t("recentFolders")}</span>
            </h2>
            <div className="space-y-1 max-h-40 overflow-y-auto">
              {recentFolders.map((rf) => {
                const { name, parentTrail } = splitFolderDisplay(rf.path);
                return (
                  <button
                    key={rf.path}
                    type="button"
                    onClick={() => void openFolder(rf.path)}
                    title={rf.path}
                    aria-label={rf.path}
                    className="w-full flex items-center justify-between gap-3 px-2.5 py-1.5 rounded-lg bg-zinc-900/70 hover:bg-zinc-800 border border-zinc-800/70 text-xs transition-colors cursor-pointer text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-emerald-400"
                  >
                    <div className="min-w-0 flex-1">
                      <div className="font-medium text-zinc-200 truncate">{name}</div>
                      {parentTrail && (
                        <div className="text-[10px] text-zinc-500 font-mono truncate">
                          {parentTrail}
                        </div>
                      )}
                    </div>
                    {rf.lastStem && (
                      <span className="text-[10px] text-zinc-500 font-mono shrink-0">
                        ↻ {rf.lastStem}
                      </span>
                    )}
                  </button>
                );
              })}
            </div>
          </section>
        )}

        <div className="mt-6 pt-5 border-t border-zinc-800/80 grid grid-cols-3 gap-2 text-[11px] text-zinc-500">
          <div className="flex flex-col items-center gap-1">
            <span className="px-2 py-0.5 rounded bg-zinc-800/90 text-zinc-300 font-mono">← / →</span>
            <span>{t("navBrowse")}</span>
          </div>
          <div className="flex flex-col items-center gap-1">
            <span className="inline-flex items-center gap-0.5 px-2 py-0.5 rounded bg-emerald-500/15 text-emerald-300 font-mono">
              <ArrowUp className="w-3 h-3" aria-hidden="true" /> / P
            </span>
            <span>{t("navPick")}</span>
          </div>
          <div className="flex flex-col items-center gap-1">
            <span className="inline-flex items-center gap-0.5 px-2 py-0.5 rounded bg-rose-500/15 text-rose-300 font-mono">
              <ArrowDown className="w-3 h-3" aria-hidden="true" /> / R
            </span>
            <span>{t("navReject")}</span>
          </div>
        </div>
      </div>
    </main>
  );
}
