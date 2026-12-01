import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import {
  CheckCircle2,
  ClipboardCopy,
  Copy,
  ExternalLink,
  FolderInput,
  FolderSearch,
  Link2,
  X,
} from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { isWindows, type BatchAction, type BatchResult } from "../types/gallery";

export function BatchExportModal() {
  const t = useT();
  const folderPath = useGalleryStore((s) => s.folderPath);
  const shots = useGalleryStore((s) => s.shots);
  const setShowBatch = useGalleryStore((s) => s.setShowBatch);
  const openFolder = useGalleryStore((s) => s.openFolder);
  const showToast = useGalleryStore((s) => s.showToast);

  const pickedShots = shots.filter((s) => s.flag === "pick");

  // Windows requires Developer Mode or Admin privileges for symlinks, so default to Copy there
  const [action, setAction] = useState<BatchAction>(isWindows ? "copy" : "symlink");
  const [targetDir, setTargetDir] = useState("_rapidselect");
  const [includeSidecars, setIncludeSidecars] = useState(true);
  const [includePairedJpg, setIncludePairedJpg] = useState(false);
  const [running, setRunning] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<BatchResult | null>(null);

  const collectPaths = () => {
    const out: string[] = [];
    for (const s of pickedShots) {
      out.push(s.primaryPath);
      if (includePairedJpg && s.isPair && s.jpgFile) {
        out.push(s.jpgFile.path);
      }
    }
    return out;
  };

  const browseTarget = async () => {
    const picked = await open({
      directory: true,
      multiple: false,
      title: t("batchTargetLabel"),
    });
    if (typeof picked === "string") {
      setTargetDir(picked);
    }
  };

  const handleCopyPaths = async () => {
    const paths = collectPaths();
    if (paths.length === 0) return;
    try {
      await navigator.clipboard.writeText(paths.join("\n"));
      showToast(`${paths.length} ${t("batchCopiedPathsSuffix")}`);
    } catch (err) {
      setError(String(err));
    }
  };

  const handleExecute = async () => {
    if (!folderPath || pickedShots.length === 0) return;
    setRunning(true);
    setError(null);
    try {
      const res = await invoke<BatchResult>("batch_process_picked", {
        paths: collectPaths(),
        targetDir,
        action,
        includeSidecars,
      });
      setResult(res);
      if (action === "move") {
        await openFolder(folderPath);
      }
    } catch (err) {
      setError(String(err));
    } finally {
      setRunning(false);
    }
  };

  const handleOpenTargetInRapidRaw = async () => {
    if (!result) return;
    try {
      await invoke("open_in_rapidraw", { targetPath: result.targetDir });
      showToast(t("batchOpeningTarget"));
    } catch (err) {
      setError(String(err));
    }
  };

  return (
    <div
      onClick={() => setShowBatch(false)}
      className="fixed inset-0 z-50 bg-black/70 backdrop-blur-xs flex items-center justify-center p-4"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-lg rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
      >
        <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between">
          <div className="flex items-center gap-2">
            <h2 className="font-semibold text-[var(--ui-text)]">{t("batchTitle")}</h2>
            <span className="px-2 py-0.5 rounded-full bg-emerald-500/20 text-emerald-500 text-xs font-semibold tabular-nums">
              {pickedShots.length}
            </span>
          </div>
          <button
            onClick={() => setShowBatch(false)}
            className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-4">
          {pickedShots.length === 0 ? (
            <p className="text-xs text-[var(--ui-text-muted)] py-4 text-center">{t("batchEmpty")}</p>
          ) : (
            <>
              {/* Action selector */}
              <div className="grid grid-cols-3 gap-2">
                {(
                  [
                    { id: "symlink", label: t("batchActionSymlink"), icon: Link2 },
                    { id: "copy", label: t("batchActionCopy"), icon: Copy },
                    { id: "move", label: t("batchActionMove"), icon: FolderInput },
                  ] as const
                ).map((item) => {
                  const Icon = item.icon;
                  return (
                    <button
                      key={item.id}
                      onClick={() => setAction(item.id)}
                      className={`flex flex-col items-center gap-1.5 px-3 py-2.5 rounded-xl border text-xs font-medium transition-colors cursor-pointer ${
                        action === item.id
                          ? "bg-emerald-500/15 border-emerald-500/60 text-emerald-500"
                          : "bg-[var(--ui-input)] border-[var(--ui-border)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)]"
                      }`}
                    >
                      <Icon className="w-4 h-4" />
                      <span>{item.label}</span>
                    </button>
                  );
                })}
              </div>

              {/* Target directory */}
              <div className="space-y-1.5">
                <label className="block text-xs font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
                  {t("batchTargetLabel")}
                </label>
                <div className="flex items-center gap-2">
                  <input
                    type="text"
                    value={targetDir}
                    onChange={(e) => setTargetDir(e.target.value)}
                    className="flex-1 px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] font-mono focus:outline-none focus:border-emerald-500"
                  />
                  <button
                    onClick={browseTarget}
                    className="px-2.5 py-2 rounded-lg bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] text-[var(--ui-text)] cursor-pointer"
                  >
                    <FolderSearch className="w-4 h-4" />
                  </button>
                </div>
              </div>

              {/* Options */}
              <div className="space-y-2.5">
                <label className="flex items-center gap-2.5 text-xs text-[var(--ui-text)] cursor-pointer">
                  <input
                    type="checkbox"
                    checked={includeSidecars}
                    onChange={(e) => setIncludeSidecars(e.target.checked)}
                    className="accent-emerald-500"
                  />
                  <span>{t("batchIncludeSidecars")}</span>
                </label>

                <label className="flex items-center gap-2.5 text-xs text-[var(--ui-text)] cursor-pointer">
                  <input
                    type="checkbox"
                    checked={includePairedJpg}
                    onChange={(e) => setIncludePairedJpg(e.target.checked)}
                    className="accent-emerald-500"
                  />
                  <span>{t("batchIncludePairedJpg")}</span>
                </label>
              </div>

              {error && (
                <div className="p-2.5 rounded-lg bg-rose-500/15 border border-rose-500/40 text-xs text-rose-500">
                  {error}
                </div>
              )}

              {result && (
                <div className="p-3 rounded-xl bg-emerald-500/10 border border-emerald-500/30 text-xs text-emerald-500 space-y-2">
                  <div className="flex items-center gap-2 font-medium">
                    <CheckCircle2 className="w-4 h-4 text-emerald-500 shrink-0" />
                    <span>
                      {result.processed} {t("batchResultImages")} (+ {result.sidecarsProcessed}{" "}
                      {t("batchResultSidecars")}) {t("batchResultProcessed")}
                      {result.skipped > 0
                        ? `, ${result.skipped} ${t("batchResultSkipped")}`
                        : ""}
                    </span>
                  </div>
                  <p className="font-mono text-[11px] opacity-80 break-all">
                    {result.targetDir}
                  </p>
                  <button
                    onClick={() => void handleOpenTargetInRapidRaw()}
                    className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white font-medium cursor-pointer"
                  >
                    <ExternalLink className="w-3.5 h-3.5" />
                    <span>{t("batchOpenInRapidRaw")}</span>
                  </button>
                </div>
              )}
            </>
          )}
        </div>

        <div className="px-5 py-3.5 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex items-center justify-between gap-2">
          <button
            disabled={pickedShots.length === 0}
            onClick={() => void handleCopyPaths()}
            className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs text-[var(--ui-text)] bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] disabled:opacity-40 cursor-pointer"
          >
            <ClipboardCopy className="w-3.5 h-3.5" />
            <span>{t("batchCopyPaths")}</span>
          </button>

          <div className="flex items-center gap-2">
            <button
              onClick={() => setShowBatch(false)}
              className="px-3.5 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] cursor-pointer"
            >
              {t("close")}
            </button>
            <button
              disabled={pickedShots.length === 0 || running}
              onClick={() => void handleExecute()}
              className="px-4 py-1.5 rounded-lg text-xs font-medium bg-emerald-600 hover:bg-emerald-500 disabled:opacity-40 text-white cursor-pointer"
            >
              {running ? "…" : t("batchRun")}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
