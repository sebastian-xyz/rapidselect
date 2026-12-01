import { useCallback, useEffect, useState } from "react";
import { Trash2, X } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";

export function DeleteConfirmModal() {
  const t = useT();
  const sourceMode = useGalleryStore((s) => s.sourceMode);
  const pendingDeleteShots = useGalleryStore((s) => s.pendingDeleteShots);
  const cancelPendingDelete = useGalleryStore((s) => s.cancelPendingDelete);
  const confirmPendingDelete = useGalleryStore((s) => s.confirmPendingDelete);
  const saveSettings = useGalleryStore((s) => s.saveSettings);
  const isImmich = sourceMode === "immich";

  const [dontAskAgain, setDontAskAgain] = useState(false);
  const [busy, setBusy] = useState(false);

  const handleConfirm = useCallback(async () => {
    if (busy) return;
    setBusy(true);
    if (dontAskAgain) {
      await saveSettings({ confirmDelete: false });
    }
    await confirmPendingDelete();
    setBusy(false);
  }, [busy, dontAskAgain, saveSettings, confirmPendingDelete]);

  useEffect(() => {
    if (pendingDeleteShots.length === 0) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Enter") {
        e.preventDefault();
        void handleConfirm();
      } else if (e.key === "Escape") {
        e.preventDefault();
        cancelPendingDelete();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [pendingDeleteShots.length, handleConfirm, cancelPendingDelete]);

  if (pendingDeleteShots.length === 0) return null;

  const fileList: string[] = [];
  for (const s of pendingDeleteShots) {
    if (s.isPair && s.rawFile && s.jpgFile) {
      fileList.push(`${s.rawFile.fileName} + ${s.jpgFile.fileName}`);
    } else {
      fileList.push(s.displayName);
    }
  }

  return (
    <div
      onClick={cancelPendingDelete}
      className="fixed inset-0 z-50 bg-black/70 backdrop-blur-xs flex items-center justify-center p-4"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-md rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
      >
        <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between">
          <div className="flex items-center gap-2 text-rose-500 font-semibold">
            <Trash2 className="w-4 h-4" />
            <span>{isImmich ? t("immichDeleteModalTitle") : t("deleteModalTitle")}</span>
          </div>
          <button
            onClick={cancelPendingDelete}
            className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-4 text-xs">
          <p className="text-[var(--ui-text-secondary)] leading-relaxed">
            {pendingDeleteShots.length === 1
              ? isImmich
                ? t("immichDeleteModalSingle")
                : t("deleteModalSingle")
              : `${pendingDeleteShots.length} ${isImmich ? t("immichDeleteModalMultiSuffix") : t("deleteModalMultiSuffix")}`}
          </p>

          <div className="max-h-36 overflow-y-auto rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] p-2.5 space-y-1 font-mono text-[11px] text-[var(--ui-text)]">
            {fileList.slice(0, 12).map((name) => (
              <div key={name} className="truncate">
                {name}
              </div>
            ))}
            {fileList.length > 12 && (
              <div className="text-[var(--ui-text-muted)]">
                {t("deleteModalMorePrefix")} {fileList.length - 12} {t("deleteModalMoreSuffix")}
              </div>
            )}
          </div>

          <label className="flex items-center gap-2.5 text-[var(--ui-text-muted)] cursor-pointer">
            <input
              type="checkbox"
              checked={dontAskAgain}
              onChange={(e) => setDontAskAgain(e.target.checked)}
              className="accent-rose-500"
            />
            <span>{t("deleteModalDontAsk")}</span>
          </label>
        </div>

        <div className="px-5 py-3.5 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex justify-end gap-2">
          <button
            onClick={cancelPendingDelete}
            className="px-3.5 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] cursor-pointer"
          >
            {t("cancelEsc")}
          </button>
          <button
            disabled={busy}
            onClick={() => void handleConfirm()}
            className="px-4 py-1.5 rounded-lg text-xs font-medium bg-rose-600 hover:bg-rose-500 disabled:opacity-50 text-white cursor-pointer"
          >
            {busy ? "…" : isImmich ? t("immichDeleteModalConfirm") : t("deleteModalConfirm")}
          </button>
        </div>
      </div>
    </div>
  );
}
