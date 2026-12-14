import { useEffect, useId, useMemo, useRef, useState } from "react";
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
import {
  reconcileShotsAfterAlbumRemoval,
  type ReconcileAlbumRemovalResult,
} from "../store/galleryHelpers";
import { useT } from "../i18n";
import {
  pathsEqual,
  type ImmichAlbum,
  type ImmichAlbumActionResult,
  type Shot,
} from "../types/gallery";
import { ModalFrame } from "./ModalFrame";

export { reconcileShotsAfterAlbumRemoval, type ReconcileAlbumRemovalResult };

export interface MergeAlbumsResult {
  albums: ImmichAlbum[];
  selectedAlbumId: string;
}

export interface AlbumActionContextCheck {
  snapshotGen: number | null;
  currentGen: number | null;
  snapshotAlbumId: string | null;
  currentAlbumId: string | null;
}

export function mergeAlbumsPreservingSelection(
  existingAlbums: ImmichAlbum[],
  fetchedAlbums: ImmichAlbum[],
  currentSelectedAlbumId: string,
  userSelectedAlbum: boolean,
  createdAlbums: ImmichAlbum[] = [],
): MergeAlbumsResult {
  const byId = new Map<string, ImmichAlbum>();
  for (const album of existingAlbums) {
    byId.set(album.id, album);
  }
  for (const album of fetchedAlbums) {
    byId.set(album.id, album);
  }
  for (const album of createdAlbums) {
    if (!byId.has(album.id)) {
      byId.set(album.id, album);
    }
  }

  const albums = Array.from(byId.values()).sort((a, b) =>
    a.albumName.toLowerCase().localeCompare(b.albumName.toLowerCase()),
  );

  if (
    userSelectedAlbum &&
    currentSelectedAlbumId &&
    albums.some((a) => a.id === currentSelectedAlbumId)
  ) {
    return { albums, selectedAlbumId: currentSelectedAlbumId };
  }

  if (currentSelectedAlbumId && albums.some((a) => a.id === currentSelectedAlbumId)) {
    return { albums, selectedAlbumId: currentSelectedAlbumId };
  }

  return {
    albums,
    selectedAlbumId: albums[0]?.id ?? "",
  };
}

export function isAlbumActionCurrent(check: AlbumActionContextCheck): boolean {
  return (
    check.currentGen === check.snapshotGen &&
    check.currentAlbumId === check.snapshotAlbumId
  );
}

/** Collects all physical asset paths for the given shots (including both RAW and JPG for pairs), deduplicated in order. */
export function collectAlbumTargetPaths(shots: Shot[]): string[] {
  const result: string[] = [];
  const seen = new Set<string>();
  const pushUnique = (path: string | null | undefined) => {
    if (!path) return;
    if (seen.has(path) || result.some((existing) => pathsEqual(existing, path))) return;
    seen.add(path);
    result.push(path);
  };

  for (const shot of shots) {
    if (shot.rawFile?.path) {
      pushUnique(shot.rawFile.path);
    } else if (shot.isPair || !shot.jpgFile?.path) {
      pushUnique(shot.primaryPath);
    }
    if (shot.jpgFile?.path) {
      pushUnique(shot.jpgFile.path);
    }
  }
  return result;
}

/** Returns only shot IDs whose physical paths were all confirmed in `succeededPaths`. */
export function resolveRemovedShotIds(shots: Shot[], succeededPaths: string[]): string[] {
  if (succeededPaths.length === 0) return [];
  const exactSet = new Set(succeededPaths);
  const isConfirmed = (path: string) =>
    exactSet.has(path) || succeededPaths.some((sp) => pathsEqual(sp, path));

  return shots
    .filter((shot) => {
      const requiredPaths = collectAlbumTargetPaths([shot]);
      return requiredPaths.length > 0 && requiredPaths.every(isConfirmed);
    })
    .map((shot) => shot.id);
}

export function normalizeAlbumActionResult(
  raw: ImmichAlbumActionResult | number,
  requestedPaths: string[],
): ImmichAlbumActionResult {
  if (typeof raw === "number") {
    const count = Math.max(0, raw);
    return {
      succeededPaths:
        count >= requestedPaths.length ? [...requestedPaths] : requestedPaths.slice(0, count),
      failedPaths: [],
      succeededCount: count,
      failedCount: 0,
      errors: [],
    };
  }
  const succeededPaths = Array.isArray(raw.succeededPaths) ? raw.succeededPaths : [];
  const failedPaths = Array.isArray(raw.failedPaths) ? raw.failedPaths : [];
  const errors = Array.isArray(raw.errors) ? raw.errors : [];
  const succeededCount =
    typeof raw.succeededCount === "number" ? raw.succeededCount : succeededPaths.length;
  const failedCount =
    typeof raw.failedCount === "number" ? raw.failedCount : failedPaths.length;
  return {
    succeededPaths,
    failedPaths,
    succeededCount,
    failedCount,
    errors,
  };
}

export function formatAlbumActionError(res: ImmichAlbumActionResult): string | null {
  if (res.failedCount <= 0 && res.errors.length === 0) return null;
  const count =
    res.failedCount > 0 ? res.failedCount : res.failedPaths.length || res.errors.length;
  if (res.errors.length > 0) {
    return `${count} asset(s) failed: ${res.errors.join("; ")}`;
  }
  if (res.failedPaths.length > 0) {
    return `${count} asset(s) failed: ${res.failedPaths.join(", ")}`;
  }
  return `${count} asset(s) failed.`;
}

export interface AlbumActionUiOutcome {
  removedShotIds: string[];
  doneMessage: string | null;
  errorMessage: string | null;
  toastMessage: string | null;
}

export function evaluateAlbumAddResult(
  requestedPaths: string[],
  rawRes: ImmichAlbumActionResult | number,
  albumName: string,
  addedToastPrefix: string,
): Omit<AlbumActionUiOutcome, "removedShotIds"> {
  const res = normalizeAlbumActionResult(rawRes, requestedPaths);
  const errorMessage = formatAlbumActionError(res);
  const doneMessage =
    res.succeededCount > 0 || !errorMessage
      ? `${res.succeededCount} ${addedToastPrefix} "${albumName}"`
      : null;
  const toastMessage = !errorMessage ? doneMessage : null;
  return { doneMessage, errorMessage, toastMessage };
}

export function evaluateAlbumRemoveResult(
  rejectedShots: Shot[],
  requestedPaths: string[],
  rawRes: ImmichAlbumActionResult | number,
  removedToastPrefix: string,
): AlbumActionUiOutcome {
  const res = normalizeAlbumActionResult(rawRes, requestedPaths);
  const removedShotIds = resolveRemovedShotIds(rejectedShots, res.succeededPaths);
  const errorMessage = formatAlbumActionError(res);
  const doneMessage =
    res.succeededCount > 0 || !errorMessage
      ? `${res.succeededCount} ${removedToastPrefix}`
      : null;
  const toastMessage = !errorMessage ? doneMessage : null;
  return { removedShotIds, doneMessage, errorMessage, toastMessage };
}

export function ImmichAlbumModal() {
  const t = useT();
  const idPrefix = useId();
  const headingId = `${idPrefix}-title`;
  const selectLabelId = `${idPrefix}-select-label`;
  const shots = useGalleryStore((s) => s.shots);
  const immichAlbumId = useGalleryStore((s) => s.immichAlbumId);
  const setShowBatch = useGalleryStore((s) => s.setShowBatch);
  const applyImmichAlbumRemovals = useGalleryStore((s) => s.applyImmichAlbumRemovals);
  const showToast = useGalleryStore((s) => s.showToast);

  const pickedShots = useMemo(() => shots.filter((s) => s.flag === "pick"), [shots]);
  const rejectedShots = useMemo(() => shots.filter((s) => s.flag === "reject"), [shots]);

  const [albumState, setAlbumState] = useState<MergeAlbumsResult>({
    albums: [],
    selectedAlbumId: "",
  });
  const { albums, selectedAlbumId } = albumState;
  const [newAlbumName, setNewAlbumName] = useState("");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [creating, setCreating] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [doneMessage, setDoneMessage] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const listSeqRef = useRef(0);
  const createdAlbumsRef = useRef<ImmichAlbum[]>([]);
  const userSelectedAlbumRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    const listSeq = ++listSeqRef.current;
    setLoading(true);
    invoke<ImmichAlbum[]>("immich_list_albums")
      .then((list) => {
        if (!mountedRef.current || listSeq !== listSeqRef.current) return;
        setAlbumState((prev) =>
          mergeAlbumsPreservingSelection(
            prev.albums,
            list,
            prev.selectedAlbumId,
            userSelectedAlbumRef.current,
            createdAlbumsRef.current,
          ),
        );
      })
      .catch((err) => {
        if (mountedRef.current && listSeq === listSeqRef.current) {
          setError(String(err));
        }
      })
      .finally(() => {
        if (mountedRef.current && listSeq === listSeqRef.current) {
          setLoading(false);
        }
      });
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const handleSelectAlbum = (albumId: string) => {
    userSelectedAlbumRef.current = true;
    setAlbumState((prev) => ({ ...prev, selectedAlbumId: albumId }));
  };

  const handleCreateAlbum = async () => {
    const trimmed = newAlbumName.trim();
    if (!trimmed || creating) return;
    setCreating(true);
    setError(null);
    try {
      const created = await invoke<ImmichAlbum>("immich_create_album", { name: trimmed });
      if (!mountedRef.current) return;
      createdAlbumsRef.current = [
        created,
        ...createdAlbumsRef.current.filter((a) => a.id !== created.id),
      ];
      userSelectedAlbumRef.current = true;
      setAlbumState((prev) =>
        mergeAlbumsPreservingSelection(
          prev.albums,
          [],
          created.id,
          true,
          createdAlbumsRef.current,
        ),
      );
      setNewAlbumName("");
    } catch (err) {
      if (mountedRef.current) {
        setError(String(err));
      }
    } finally {
      if (mountedRef.current) {
        setCreating(false);
      }
    }
  };

  const handleAddPicked = async () => {
    const storeState = useGalleryStore.getState();
    const snapshotGen = storeState.sourceGeneration;
    const snapshotAlbumId = storeState.immichAlbumId;
    const targetAlbumId = selectedAlbumId;
    if (!targetAlbumId || pickedShots.length === 0 || busy || storeState.loading || storeState.deleting) return;
    const paths = collectAlbumTargetPaths(pickedShots);
    const albumName =
      albums.find((a) => a.id === targetAlbumId)?.albumName ?? targetAlbumId;
    setBusy(true);
    setError(null);
    setDoneMessage(null);
    try {
      const payload: Record<string, unknown> = {
        albumId: targetAlbumId,
        paths,
      };
      if (snapshotGen !== null) {
        payload.expectedSourceGeneration = snapshotGen;
      }
      const rawRes = await invoke<ImmichAlbumActionResult | number>(
        "immich_add_to_album",
        payload,
      );
      const latest = useGalleryStore.getState();
      const stillCurrent = isAlbumActionCurrent({
        snapshotGen,
        currentGen: latest.sourceGeneration,
        snapshotAlbumId,
        currentAlbumId: latest.immichAlbumId,
      });
      if (stillCurrent) {
        const outcome = evaluateAlbumAddResult(
          paths,
          rawRes,
          albumName,
          t("immichAlbumAddedToastPrefix"),
        );
        if (mountedRef.current && outcome.doneMessage) {
          setDoneMessage(outcome.doneMessage);
        }
        if (mountedRef.current && outcome.errorMessage) {
          setError(outcome.errorMessage);
        }
        if (outcome.toastMessage) {
          showToast(outcome.toastMessage);
        }
      }
    } catch (err) {
      const latest = useGalleryStore.getState();
      const stillCurrent = isAlbumActionCurrent({
        snapshotGen,
        currentGen: latest.sourceGeneration,
        snapshotAlbumId,
        currentAlbumId: latest.immichAlbumId,
      });
      if (mountedRef.current && stillCurrent) {
        setError(String(err));
      }
    } finally {
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  const handleRemoveRejectedFromAlbum = async () => {
    const storeState = useGalleryStore.getState();
    const snapshotGen = storeState.sourceGeneration;
    const snapshotAlbumId = storeState.immichAlbumId;
    if (!snapshotAlbumId || rejectedShots.length === 0 || busy || storeState.loading || storeState.deleting) return;
    const paths = collectAlbumTargetPaths(rejectedShots);
    setBusy(true);
    setError(null);
    setDoneMessage(null);
    try {
      const payload: Record<string, unknown> = {
        albumId: snapshotAlbumId,
        paths,
      };
      if (snapshotGen !== null) {
        payload.expectedSourceGeneration = snapshotGen;
      }
      const rawRes = await invoke<ImmichAlbumActionResult | number>(
        "immich_remove_from_album",
        payload,
      );
      const latest = useGalleryStore.getState();
      const stillCurrent = isAlbumActionCurrent({
        snapshotGen,
        currentGen: latest.sourceGeneration,
        snapshotAlbumId,
        currentAlbumId: latest.immichAlbumId,
      });
      if (stillCurrent) {
        const res = normalizeAlbumActionResult(rawRes, paths);
        const outcome = evaluateAlbumRemoveResult(
          rejectedShots,
          paths,
          res,
          t("immichAlbumRemovedToastPrefix"),
        );
        if (res.succeededPaths.length > 0) {
          applyImmichAlbumRemovals(res.succeededPaths);
        }
        if (mountedRef.current && outcome.doneMessage) {
          setDoneMessage(outcome.doneMessage);
        }
        if (mountedRef.current && outcome.errorMessage) {
          setError(outcome.errorMessage);
        }
        if (outcome.toastMessage) {
          showToast(outcome.toastMessage);
        }
      }
    } catch (err) {
      const latest = useGalleryStore.getState();
      const stillCurrent = isAlbumActionCurrent({
        snapshotGen,
        currentGen: latest.sourceGeneration,
        snapshotAlbumId,
        currentAlbumId: latest.immichAlbumId,
      });
      if (mountedRef.current && stillCurrent) {
        setError(String(err));
      }
    } finally {
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  return (
    <ModalFrame
      labelledBy={headingId}
      onClose={busy ? undefined : () => setShowBatch(false)}
      disableEscape={busy}
      disableBackdropClose={busy}
      backdropClassName="fixed inset-0 z-50 bg-black/70 backdrop-blur-xs flex items-center justify-center p-4"
      className="w-full max-w-lg rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
    >
      <div className="px-5 py-4 border-b border-[var(--ui-border)] flex items-center justify-between">
        <div className="flex items-center gap-2 font-semibold text-[var(--ui-text)]">
          <Cloud className="w-4 h-4 text-sky-400" />
          <h2 id={headingId}>
            {t("immichAlbumModalTitle")} ({pickedShots.length})
          </h2>
        </div>
        <button
          type="button"
          disabled={busy}
          aria-label={t("close")}
          title={t("close")}
          onClick={() => setShowBatch(false)}
          className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] disabled:opacity-40 cursor-pointer"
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
                aria-label={t("immichAlbumCreatePlaceholder")}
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
              <label
                id={selectLabelId}
                className="block text-[11px] font-semibold uppercase tracking-wider text-[var(--ui-text-muted)]"
              >
                {t("immichAlbumSelectLabel")}
              </label>
              {loading && albums.length === 0 ? (
                <div
                  role="status"
                  aria-live="polite"
                  className="py-6 flex items-center justify-center gap-2 text-[var(--ui-text-muted)]"
                >
                  <Loader2 className="w-4 h-4 animate-spin text-sky-400" />
                  <span>{t("immichLoading")}</span>
                </div>
              ) : albums.length === 0 ? (
                <div className="py-4 text-center text-[var(--ui-text-muted)]">
                  {t("immichNoAlbums")}
                </div>
              ) : (
                <div
                  role="listbox"
                  aria-labelledby={selectLabelId}
                  className="max-h-48 overflow-y-auto rounded-lg border border-[var(--ui-border)] divide-y divide-[var(--ui-border)] bg-[var(--ui-input)]"
                >
                  {albums.map((album) => {
                    const active = album.id === selectedAlbumId;
                    return (
                      <button
                        key={album.id}
                        type="button"
                        role="option"
                        aria-selected={active}
                        onClick={() => handleSelectAlbum(album.id)}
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
          <div
            role="status"
            className="flex items-center gap-2 px-3 py-2 rounded-lg bg-emerald-500/10 border border-emerald-500/40 text-emerald-500"
          >
            <CheckCircle2 className="w-4 h-4 shrink-0" />
            <span>{doneMessage}</span>
          </div>
        )}

        {error && (
          <div
            role="alert"
            className="flex items-start gap-2 px-3 py-2 rounded-lg bg-rose-500/10 border border-rose-500/40 text-rose-400"
          >
            <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
            <span className="break-words">{error}</span>
          </div>
        )}
      </div>

      <div className="px-5 py-3.5 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex justify-end gap-2">
        <button
          type="button"
          disabled={busy}
          onClick={() => setShowBatch(false)}
          className="px-3.5 py-1.5 rounded-lg text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:bg-[var(--ui-control)] disabled:opacity-40 cursor-pointer"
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
    </ModalFrame>
  );
}
