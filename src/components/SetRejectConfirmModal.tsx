import { useEffect } from "react";
import { AlertTriangle, X } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useSeriesStore } from "../store/useSeriesStore";
import { useT } from "../i18n";

export function SetRejectConfirmModal() {
  const t = useT();
  const pending = useSeriesStore((s) => s.pendingSetReject);
  const setPending = useSeriesStore((s) => s.setPendingSetReject);
  const setFlagForShot = useGalleryStore((s) => s.setFlagForShot);
  const setFlagForPaths = useGalleryStore((s) => s.setFlagForPaths);

  useEffect(() => {
    if (!pending) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        setPending(null);
      } else if (e.key === "1") {
        e.preventDefault();
        e.stopPropagation();
        const id = pending.shotId;
        setPending(null);
        void setFlagForShot(id, "reject", { handleFilterFallback: true, autoAdvance: true });
      } else if (e.key === "2" || e.key === "Enter") {
        e.preventDefault();
        e.stopPropagation();
        const members = pending.series.members;
        setPending(null);
        void setFlagForPaths(members, "reject", { autoAdvance: true });
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [pending, setFlagForPaths, setFlagForShot, setPending]);

  if (!pending) return null;

  const kindLabel =
    pending.series.kind === "hdr"
      ? t("seriesKindHdr")
      : pending.series.kind === "focusStack"
        ? t("seriesKindFocusStack")
        : t("seriesKindPanorama");

  return (
    <div
      onClick={() => setPending(null)}
      className="fixed inset-0 z-50 bg-black/70 backdrop-blur-xs flex items-center justify-center p-4"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-md rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
      >
        <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between gap-2">
          <div className="flex items-center gap-2 font-semibold text-amber-400">
            <AlertTriangle className="w-4 h-4 shrink-0" />
            <span>{t("seriesSetRejectTitle")}</span>
          </div>
          <button
            type="button"
            onClick={() => setPending(null)}
            className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-2 text-xs text-[var(--ui-text-secondary)]">
          <p>{t("seriesSetRejectDesc")}</p>
          <div className="px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] flex items-center justify-between">
            <span className="font-semibold text-[var(--ui-text)]">{kindLabel}</span>
            <span className="text-[var(--ui-text-muted)] tabular-nums">
              {pending.series.members.length} {t("gridImagesCount")}
            </span>
          </div>
        </div>

        <div className="px-5 py-3.5 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex flex-wrap justify-end gap-2">
          <button
            type="button"
            onClick={() => setPending(null)}
            className="px-3 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:bg-[var(--ui-control)] cursor-pointer"
          >
            {t("cancel")}
          </button>
          <button
            type="button"
            onClick={() => {
              const id = pending.shotId;
              setPending(null);
              void setFlagForShot(id, "reject", {
                handleFilterFallback: true,
                autoAdvance: true,
              });
            }}
            className="px-3 py-1.5 rounded-lg text-xs font-medium bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] text-[var(--ui-text)] cursor-pointer"
          >
            {t("seriesSetRejectOnlyThis")} <span className="opacity-60 ml-0.5">(1)</span>
          </button>
          <button
            type="button"
            onClick={() => {
              const members = pending.series.members;
              setPending(null);
              void setFlagForPaths(members, "reject", { autoAdvance: true });
            }}
            className="px-3.5 py-1.5 rounded-lg text-xs font-medium bg-rose-600 hover:bg-rose-500 text-white cursor-pointer"
          >
            {t("seriesSetRejectWholeSet")} <span className="opacity-75 ml-0.5">(Enter)</span>
          </button>
        </div>
      </div>
    </div>
  );
}
