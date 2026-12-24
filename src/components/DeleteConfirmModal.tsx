import { useCallback, useEffect, useId, useRef, useState } from "react";
import { Trash2, X } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { isInteractiveKeyboardTargetWithin } from "../utils/keyboard";
import { ModalFrame } from "./ModalFrame";

export function DeleteConfirmModal() {
  const t = useT();
  const idPrefix = useId();
  const headingId = `${idPrefix}-title`;
  const descId = `${idPrefix}-desc`;
  const sourceMode = useGalleryStore((s) => s.sourceMode);
  const pendingDeleteShots = useGalleryStore((s) => s.pendingDeleteShots);
  const pendingDeleteExtraMembers = useGalleryStore((s) => s.pendingDeleteExtraMembers);
  const pendingDeleteOpId = useGalleryStore((s) => s.pendingDeleteOpId);
  const deleting = useGalleryStore((s) => s.deleting);
  const cancelPendingDelete = useGalleryStore((s) => s.cancelPendingDelete);
  const confirmPendingDelete = useGalleryStore((s) => s.confirmPendingDelete);
  const saveSettings = useGalleryStore((s) => s.saveSettings);
  const isImmich = sourceMode === "immich";

  const [dontAskAgain, setDontAskAgain] = useState(false);
  const [busy, setBusy] = useState(false);
  const dialogRef = useRef<HTMLDivElement>(null);
  const isBusy = busy || deleting;

  // Reset local checkbox state whenever modal closes so it never bleeds into a future delete (RS-016)
  useEffect(() => {
    if (pendingDeleteShots.length === 0) {
      setDontAskAgain(false);
    }
  }, [pendingDeleteShots.length]);

  const handleConfirm = useCallback(async () => {
    if (isBusy) return;
    const opId = pendingDeleteOpId;
    setBusy(true);
    try {
      if (dontAskAgain) {
        await saveSettings({ confirmDelete: false });
      }
      await confirmPendingDelete(opId);
    } finally {
      setBusy(false);
    }
  }, [isBusy, pendingDeleteOpId, dontAskAgain, saveSettings, confirmPendingDelete]);

  useEffect(() => {
    if (pendingDeleteShots.length === 0) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Enter") {
        if (e.repeat || isBusy) {
          e.preventDefault();
          e.stopImmediatePropagation();
          return;
        }
        if (isInteractiveKeyboardTargetWithin(e.target, dialogRef.current)) return;
        e.preventDefault();
        e.stopImmediatePropagation();
        void handleConfirm();
      } else if (e.key === "Escape" && isBusy) {
        e.preventDefault();
        e.stopImmediatePropagation();
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [pendingDeleteShots.length, isBusy, handleConfirm]);

  if (pendingDeleteShots.length === 0) return null;

  const fileList = pendingDeleteShots.map((s) => {
    const label =
      s.isPair && s.rawFile && s.jpgFile
        ? `${s.rawFile.path} + ${s.jpgFile.path}`
        : s.primaryPath;
    return { id: s.id, label };
  });

  return (
    <ModalFrame
      role="alertdialog"
      labelledBy={headingId}
      describedBy={descId}
      onClose={isBusy ? undefined : cancelPendingDelete}
      disableEscape={isBusy}
      disableBackdropClose={isBusy}
      backdropClassName="fixed inset-0 z-50 bg-black/70 backdrop-blur-xs flex items-center justify-center p-4"
      className="w-full max-w-md rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
    >
      <div ref={dialogRef}>
        <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between">
          <div className="flex items-center gap-2 text-rose-500 font-semibold">
            <Trash2 className="w-4 h-4" />
            <span id={headingId}>{isImmich ? t("immichDeleteModalTitle") : t("deleteModalTitle")}</span>
          </div>
          <button
            type="button"
            disabled={isBusy}
            aria-label={t("close")}
            title={t("close")}
            onClick={() => {
              if (!isBusy) cancelPendingDelete();
            }}
            className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] disabled:opacity-40 cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-4 text-xs">
          <p id={descId} className="text-[var(--ui-text-secondary)] leading-relaxed">
            {pendingDeleteShots.length === 1
              ? isImmich
                ? t("immichDeleteModalSingle")
                : t("deleteModalSingle")
              : `${pendingDeleteShots.length} ${isImmich ? t("immichDeleteModalMultiSuffix") : t("deleteModalMultiSuffix")}`}
          </p>

          <div className="max-h-44 overflow-y-auto rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] p-2.5 space-y-1 font-mono text-[11px] text-[var(--ui-text)]">
            {fileList.map((item) => (
              <div key={item.id} title={item.label} className="break-all">
                {item.label}
              </div>
            ))}
          </div>

          {pendingDeleteExtraMembers.length > 0 && (
            <div className="rounded-lg bg-amber-500/10 border border-amber-500/40 p-2.5 space-y-1 text-[11px]">
              <div className="font-semibold text-amber-500">
                {t("immichDeleteStackWarningPrefix")} ({pendingDeleteExtraMembers.length}):
              </div>
              <div className="max-h-32 overflow-y-auto font-mono text-[var(--ui-text)] space-y-0.5">
                {pendingDeleteExtraMembers.map((member) => (
                  <div key={member.path} title={member.path} className="break-all">
                    + {member.path}
                  </div>
                ))}
              </div>
            </div>
          )}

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
            type="button"
            disabled={isBusy}
            onClick={cancelPendingDelete}
            className="px-3.5 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] disabled:opacity-50 cursor-pointer"
          >
            {t("cancelEsc")}
          </button>
          <button
            type="button"
            disabled={isBusy}
            onClick={() => void handleConfirm()}
            className="px-4 py-1.5 rounded-lg text-xs font-medium bg-rose-600 hover:bg-rose-500 disabled:opacity-50 text-white cursor-pointer"
          >
            {isBusy ? "…" : isImmich ? t("immichDeleteModalConfirm") : t("deleteModalConfirm")}
          </button>
        </div>
      </div>
    </ModalFrame>
  );
}
