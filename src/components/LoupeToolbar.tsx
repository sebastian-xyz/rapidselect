import { Ban, Flag, Star, Trash2 } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { COLOR_LABELS, baseName, isImmichPath, type Shot } from "../types/gallery";

interface LoupeToolbarProps {
  shot: Shot;
}

export function LoupeToolbar({ shot }: LoupeToolbarProps) {
  const t = useT();
  const syncJpgSidecar = useGalleryStore((s) => s.settings.syncJpgSidecar);
  const toggleFlagForActive = useGalleryStore((s) => s.toggleFlagForActive);
  const setRatingForActive = useGalleryStore((s) => s.setRatingForActive);
  const toggleColorForActive = useGalleryStore((s) => s.toggleColorForActive);
  const requestDeleteForActive = useGalleryStore((s) => s.requestDeleteForActive);

  const isImmich = isImmichPath(shot.primaryPath);
  const primaryName = isImmich ? shot.displayName : baseName(shot.primaryPath);
  const sidecarLabel = isImmich
    ? `Immich · rapidraw (${primaryName})`
    : `${primaryName}.rrdata${shot.isPair && syncJpgSidecar ? " +JPG" : ""}`;

  return (
    <div
      onClick={(e) => e.stopPropagation()}
      className="absolute bottom-3 left-1/2 -translate-x-1/2 flex items-center gap-2.5 px-3 py-1.5 rounded-xl bg-[#16161b]/90 backdrop-blur-md border border-zinc-800/90 shadow-2xl text-zinc-100"
    >
      <button
        type="button"
        onClick={() => void toggleFlagForActive("pick")}
        title={t("pickTooltip")}
        aria-label={t("pickTooltip")}
        aria-pressed={shot.flag === "pick"}
        className={`flex items-center gap-1.5 px-2.5 py-1 rounded-lg text-xs font-medium transition-colors cursor-pointer ${
          shot.flag === "pick"
            ? "bg-emerald-600 text-white"
            : "bg-zinc-800/80 text-zinc-300 hover:bg-emerald-600/30 hover:text-emerald-200"
        }`}
      >
        <Flag className="w-3.5 h-3.5" />
        <span>{t("navPick")}</span>
        <kbd className="text-[10px] opacity-70 font-mono">↑</kbd>
      </button>

      <button
        type="button"
        onClick={() => void toggleFlagForActive("reject")}
        title={t("rejectTooltip")}
        aria-label={t("rejectTooltip")}
        aria-pressed={shot.flag === "reject"}
        className={`flex items-center gap-1.5 px-2.5 py-1 rounded-lg text-xs font-medium transition-colors cursor-pointer ${
          shot.flag === "reject"
            ? "bg-rose-600 text-white"
            : "bg-zinc-800/80 text-zinc-300 hover:bg-rose-600/30 hover:text-rose-200"
        }`}
      >
        <Ban className="w-3.5 h-3.5" />
        <span>{t("navReject")}</span>
        <kbd className="text-[10px] opacity-70 font-mono">↓</kbd>
      </button>

      <button
        type="button"
        onClick={() => void requestDeleteForActive()}
        title={t("trashTooltip")}
        aria-label={t("trashTooltip")}
        className="flex items-center gap-1 px-2 py-1 rounded-lg text-xs font-medium bg-zinc-800/80 text-zinc-400 hover:bg-rose-600/30 hover:text-rose-200 transition-colors cursor-pointer"
      >
        <Trash2 className="w-3.5 h-3.5" />
        <kbd className="text-[10px] opacity-70 font-mono">X</kbd>
      </button>

      <div className="h-4 w-px bg-zinc-800" />

      {/* 5-star rating */}
      <div
        role="group"
        aria-label={t("ratingTooltip")}
        className="flex items-center gap-0.5"
        title={t("ratingTooltip")}
      >
        <button
          type="button"
          onClick={() => void setRatingForActive(0)}
          aria-label={`0 — ${t("ratingTooltip")}`}
          aria-pressed={shot.rating === 0}
          className={`px-1 py-0.5 rounded text-[10px] font-mono leading-none transition-colors cursor-pointer ${
            shot.rating === 0
              ? "text-zinc-500"
              : "text-zinc-400 hover:text-white hover:bg-zinc-800"
          }`}
        >
          0
        </button>
        {[1, 2, 3, 4, 5].map((star) => (
          <button
            key={star}
            type="button"
            onClick={() => void setRatingForActive(star)}
            aria-label={`${star} / 5 — ${t("ratingTooltip")}`}
            aria-pressed={shot.rating === star}
            className="p-0.5 hover:scale-110 transition-transform cursor-pointer"
          >
            <Star
              className={`w-3.5 h-3.5 ${
                star <= shot.rating
                  ? "text-amber-400 fill-amber-400"
                  : "text-zinc-600 hover:text-zinc-400"
              }`}
            />
          </button>
        ))}
      </div>

      <div className="h-4 w-px bg-zinc-800" />

      {/* Color labels */}
      <div
        role="group"
        aria-label={t("colorLabelTooltip")}
        className="flex items-center gap-1.5"
        title={t("colorLabelTooltip")}
      >
        {COLOR_LABELS.map((c) => {
          const label = `${t(c.labelKey)}${c.shortcut ? ` (${c.shortcut})` : ""}`;
          return (
            <button
              key={c.id}
              type="button"
              onClick={() => void toggleColorForActive(c.id)}
              title={label}
              aria-label={label}
              aria-pressed={shot.colorLabel === c.id}
              className={`w-3 h-3 rounded-full transition-transform cursor-pointer ${c.dotClass} ${
                shot.colorLabel === c.id
                  ? "ring-2 ring-white ring-offset-1 ring-offset-[#16161b] scale-110"
                  : "opacity-40 hover:opacity-90"
              }`}
            />
          );
        })}
      </div>

      <div className="h-4 w-px bg-zinc-800 hidden md:block" />

      {/* Sidecar target transparency */}
      <span
        title={`${t("sidecarTarget")}: ${sidecarLabel}`}
        className="text-[10px] text-zinc-500 font-mono hidden md:inline max-w-[180px] truncate"
      >
        → {sidecarLabel}
      </span>
    </div>
  );
}
