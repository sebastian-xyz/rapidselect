import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  AlertTriangle,
  CheckCircle2,
  Cloud,
  FolderMinus,
  FolderPlus,
  Loader2,
  Plus,
  X,
} from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useT } from "../i18n";
import type { ImmichAlbum } from "../types/gallery";

export function ImmichAlbumModal() {
  const t = useT();
  const shots = useGalleryStore((s) => s.shots);
  const immichAlbumId = useGalleryStore((s) => s.immichAlbumId);
  const setShowBatch = useGalleryStore((s) => s.setShowBatch);
  const removeShotsLocally = useGalleryStore((s) => s.removeShotsLocally);
  const showToast = useGalleryStore((s) => s.showToast);

  const pickedShots = useMemo(() => shots.filter((s) => s.flag === "pick"), [shots]);
  const rejectedShots = useMemo(() => shots.filter((s) => s.flag === "reject"), [shots]);

  const [albums, setAlbums] = useState<ImmichAlbum[]>([]);
  const [selectedAlbumId, setSelectedAlbumId] = useState<string>("");
  const [newAlbumName, setNewAlbumName] = useState("");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [creating, setCreating] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [doneMessage, setDoneMessage] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    invoke<ImmichAlbum[]>("immich_list_albums")
      .then((list) => {
        if (cancelled) return;
        setAlbums(list);
        if (list.length > 0) {
          setSelectedAlbumId(list[0].id);
        }
      })
      .catch((err) => {
        if (!cancelled) setError(String(err));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const handleCreateAlbum = async () => {
    const trimmed = newAlbumName.trim();
    if (!trimmed || creating) return;
    setCreating(true);
    setError(null);
    try {
      const created = await invoke<ImmichAlbum>("immich_create_album", { name: trimmed });
      setAlbums((prev) =>
        [created, ...prev].sort((a, b) =>
          a.albumName.toLowerCase().localeCompare(b.albumName.toLowerCase()),
        ),
      );
      setSelectedAlbumId(created.id);
      setNewAlbumName("");
    } catch (err) {
      setError(String(err));
    } finally {
      setCreating(false);
    }
  };

  const handleAddPicked = async () => {
    if (!selectedAlbumId || pickedShots.length === 0 || busy) return;
    setBusy(true);
    setError(null);
    setDoneMessage(null);
    try {
      const paths = pickedShots.map((s) => s.primaryPath);
      const added = await invoke<number>("immich_add_to_album", {
        albumId: selectedAlbumId,
        paths,
      });
      const albumName =
        albums.find((a) => a.id === selectedAlbumId)?.albumName ?? selectedAlbumId;
      const msg = `${added} ${t("immichAlbumAddedToastPrefix")} "${albumName}"`;
      setDoneMessage(msg);
      showToast(msg);
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRemoveRejectedFromAlbum = async () => {
    if (!immichAlbumId || rejectedShots.length === 0 || busy) return;
    setBusy(true);
    setError(null);
    setDoneMessage(null);
    try {
      const paths = rejectedShots.map((s) => s.primaryPath);
      const removed = await invoke<number>("immich_remove_from_album", {
        albumId: immichAlbumId,
        paths,
      });
      removeShotsLocally(rejectedShots.map((s) => s.id));
      const msg = `${removed} ${t("immichAlbumRemovedToastPrefix")}`;
      setDoneMessage(msg);
      showToast(msg);
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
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
          <div className="flex items-center gap-2 font-semibold text-[var(--ui-text)]">
            <Cloud className="w-4 h-4 text-sky-400" />
            <span>
              {t("immichAlbumModalTitle")} ({pickedShots.length})
            </span>
          </div>
          <button
            type="button"
            onClick={() => setShowBatch(false)}
            className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-4 text-xs">
          {pickedShots.length === 0 ? (
            <p className="text-[var(--ui-text-muted)]">{t("batchEmpty")}</p>
          ) : (
            <>
              {/* Create new album inline */}
              <div className="flex items-center gap-2">
                <input
                  type="text"
                  value={newAlbumName}
                  onChange={(e) => setNewAlbumName(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") {
                      e.preventDefault();
                      void handleCreateAlbum();
                    }
                  }}
                  placeholder={t("immichAlbumCreatePlaceholder")}
                  className="flex-1 px-3 py-2 rounded-lg bg-[var(--ui-input)] border border-[var(--ui-border)] text-xs text-[var(--ui-text)] placeholder:text-[var(--ui-text-subtle)] focus:outline-none focus:border-emerald-500"
                />
                <button
                  type="button"
                  disabled={!newAlbumName.trim() || creating}
                  onClick={() => void handleCreateAlbum()}
                  className="inline-flex items-center gap-1 px-3 py-2 rounded-lg bg-[var(--ui-control)] hover:bg-[var(--ui-control-hover)] disabled:opacity-50 text-xs font-medium text-[var(--ui-text)] cursor-pointer"
                >
                  {creating ? (
                    <Loader2 className="w-3.5 h-3.5 animate-spin" />
                  ) : (
                    <Plus className="w-3.5 h-3.5" />
                  )}
                  <span>{t("immichAlbumCreateButton")}</span>
                </button>
              </div>

              {/* Existing album selector */}
              <div className="space-y-1.5">
                <label className="block text-[11px] font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]">
                  {t("immichAlbumSelectLabel")}
                </label>
                {loading ? (
                  <div className="py-6 flex items-center justify-center gap-2 text-[var(--ui-text-muted)]">
                    <Loader2 className="w-4 h-4 animate-spin text-sky-400" />
                    <span>{t("immichLoading")}</span>
                  </div>
                ) : albums.length === 0 ? (
                  <div className="py-4 text-center text-[var(--ui-text-muted)]">
                    {t("immichNoAlbums")}
                  </div>
                ) : (
                  <div className="max-h-48 overflow-y-auto rounded-lg border border-[var(--ui-border)] divide-y divide-[var(--ui-border)] bg-[var(--ui-input)]">
                    {albums.map((album) => {
                      const active = album.id === selectedAlbumId;
                      return (
                        <button
                          key={album.id}
                          type="button"
                          onClick={() => setSelectedAlbumId(album.id)}
                          className={`w-full px-3 py-2 flex items-center justify-between gap-2 text-left transition-colors cursor-pointer ${
                            active
                              ? "bg-emerald-500/15 text-emerald-400 font-medium"
                              : "text-[var(--ui-text)] hover:bg-[var(--ui-control)]"
                          }`}
                        >
                          <span className="truncate">{album.albumName}</span>
                          <span className="text-[10px] opacity-75 tabular-nums shrink-0">
                            {album.assetCount}
                          </span>
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>
            </>
          )}

          {/* Optional non-destructive removal of rejected photos from currently open album */}
          {immichAlbumId && rejectedShots.length > 0 && (
            <div className="pt-2 border-t border-[var(--ui-border)]">
              <button
                type="button"
                disabled={busy}
                onClick={() => void handleRemoveRejectedFromAlbum()}
                className="w-full flex items-center justify-center gap-1.5 px-3 py-2 rounded-lg bg-amber-500/15 hover:bg-amber-500/25 border border-amber-500/40 text-amber-400 font-medium transition-colors cursor-pointer disabled:opacity-50"
              >
                <FolderMinus className="w-3.5 h-3.5" />
                <span>
                  {t("immichAlbumRemoveRejected")} ({rejectedShots.length})
                </span>
              </button>
            </div>
          )}

          {doneMessage && (
            <div className="flex items-center gap-2 px-3 py-2 rounded-lg bg-emerald-500/10 border border-emerald-500/40 text-emerald-500">
              <CheckCircle2 className="w-4 h-4 shrink-0" />
              <span>{doneMessage}</span>
            </div>
          )}

          {error && (
            <div className="flex items-start gap-2 px-3 py-2 rounded-lg bg-rose-500/10 border border-rose-500/40 text-rose-400">
              <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
              <span className="break-words">{error}</span>
            </div>
          )}
        </div>

        <div className="px-5 py-3.5 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex justify-end gap-2">
          <button
            type="button"
            onClick={() => setShowBatch(false)}
            className="px-3.5 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] cursor-pointer"
          >
            {t("close")}
          </button>
          {pickedShots.length > 0 && (
            <button
              type="button"
              disabled={!selectedAlbumId || busy}
              onClick={() => void handleAddPicked()}
              className="inline-flex items-center gap-1.5 px-4 py-1.5 rounded-lg text-xs font-medium bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 text-white cursor-pointer"
            >
              {busy ? (
                <Loader2 className="w-3.5 h-3.5 animate-spin" />
              ) : (
                <FolderPlus className="w-3.5 h-3.5" />
              )}
              <span>{t("immichAlbumAddButton")}</span>
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
