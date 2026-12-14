import { useId } from "react";
import { X } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { isMac } from "../types/gallery";
import { ModalFrame } from "./ModalFrame";

export function ShortcutHelp() {
  const t = useT();
  const headingId = useId();
  const setShowHelp = useGalleryStore((s) => s.setShowHelp);

  const mod = isMac ? "⌘" : "Ctrl+";
  const delKey = isMac ? "⌫" : "Del";
  const fsKey = isMac ? "⌃⌘F" : "F11";

  const sections: { title: string; rows: [string, string][] }[] = [
    {
      title: t("shortcutsNavHeading"),
      rows: [
        ["← / →  /  J / K", t("shortcutsPrevNext")],
        ["Shift + ← / →", t("shortcutsPrevNextPicked")],
        [`${mod}← / →`, t("shortcutsSeriesNavDesc")],
        ["↑  /  P  /  Space", t("shortcutsPickDesc")],
        ["↓  /  R", t("shortcutsRejectDesc")],
        ["Shift + R", t("shortcutsSeriesRejectRestDesc")],
        [`${delKey}  /  X`, t("shortcutsTrashDesc")],
        ["U", t("shortcutsClearFlagDesc")],
        ["1 – 5  /  0", t("shortcutsRatingDesc")],
        ["6 – 9", t("shortcutsColorDesc")],
        ["A", t("shortcutsAutoAdvanceDesc")],
        [`${mod}Z / ${mod}Y`, t("shortcutsUndoRedoDesc")],
      ],
    },
    {
      title: t("shortcutsInspectHeading"),
      rows: [
        ["Z  /  Click  /  Wheel", t("shortcutsZoomDesc")],
        ["H", t("shortcutsClippingDesc")],
        ["O", t("shortcutsPeakingDesc")],
        ["G", t("shortcutsGridDesc")],
        ["C", t("shortcutsCompareDesc")],
        ["S", t("shortcutsSeriesStackDesc")],
        ["Enter", t("shortcutsSeriesConfirmDesc")],
        ["F", t("shortcutsFilterDesc")],
        ["I", t("shortcutsInfoDesc")],
        [`L  /  ${fsKey}`, t("shortcutsLightsOutDesc")],
        ["T", t("shortcutsFilmstripDesc")],
        ["E / Shift+E", t("shortcutsRapidRawDesc")],
        [`${mod}O`, t("shortcutsOpenFolderDesc")],
      ],
    },
  ];

  return (
    <ModalFrame
      labelledBy={headingId}
      onClose={() => setShowHelp(false)}
      backdropClassName="fixed inset-0 z-50 bg-black/65 backdrop-blur-xs flex items-center justify-center p-4"
      className="w-full max-w-2xl rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-[var(--ui-text)]"
    >
      <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between">
        <h2 id={headingId} className="font-semibold text-sm">{t("shortcuts")}</h2>
        <button
          type="button"
          aria-label={t("close")}
          title={t("close")}
          onClick={() => setShowHelp(false)}
          className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
        >
          <X className="w-4 h-4" />
        </button>
      </div>

      <div className="p-5 grid grid-cols-1 md:grid-cols-2 gap-6 text-xs">
        {sections.map((sec) => (
          <div key={sec.title} className="space-y-2.5">
            <h3 className="text-[11px] font-semibold uppercase tracking-wider text-emerald-500">
              {sec.title}
            </h3>
            <div className="space-y-1.5">
              {sec.rows.map(([keys, desc]) => (
                <div
                  key={keys}
                  className="flex items-center justify-between gap-3 py-1 border-b border-[var(--ui-border)] last:border-b-0"
                >
                  <kbd className="px-2 py-0.5 rounded bg-[var(--ui-input)] border border-[var(--ui-border)] font-mono text-[11px] text-[var(--ui-text)] shrink-0">
                    {keys}
                  </kbd>
                  <span className="text-[var(--ui-text-muted)] text-right">{desc}</span>
                </div>
              ))}
            </div>
          </div>
        ))}
      </div>

      <div className="px-5 py-3 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] text-[11px] text-[var(--ui-text-muted)]">
        {t("shortcutsGridHint")}
      </div>
    </ModalFrame>
  );
}
