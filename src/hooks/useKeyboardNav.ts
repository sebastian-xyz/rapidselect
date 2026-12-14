import { useEffect } from "react";
import { useGalleryStore } from "../store/useGalleryStore";
import { resolveSeriesForShot, useSeriesStore } from "../store/useSeriesStore";
import { translate } from "../i18n";
import { isMac } from "../types/gallery";
import { isFormControlTarget, isInteractiveKeyboardTarget } from "../utils/keyboard";

interface KeyboardOptions {
  onOpenFolder: () => void;
}

export function isAnyModalOpen(
  state: Pick<
    ReturnType<typeof useGalleryStore.getState>,
    | "showSettings"
    | "showHelp"
    | "showBatch"
    | "showImmichBrowser"
    | "pendingDeleteShots"
    | "settings"
  >,
  pendingSetReject: unknown,
  hasDomModal: boolean,
): boolean {
  return (
    state.showSettings ||
    state.showHelp ||
    state.showBatch ||
    state.showImmichBrowser ||
    state.pendingDeleteShots.length > 0 ||
    pendingSetReject !== null ||
    state.settings.shootingProfileAsked === false ||
    hasDomModal
  );
}

export function handleGlobalKeyDown(
  e: KeyboardEvent,
  onOpenFolder: () => void,
  hasDomModal = typeof document !== "undefined" && Boolean(document.querySelector("[data-modal-root]")),
): void {
  const state = useGalleryStore.getState();
  const seriesState = useSeriesStore.getState();
  const key = e.key.toLowerCase();

  // Escape always runs even when focus is inside a form control so overlays/modals close cleanly (RS-064, RS-066).
  // Capture-phase handlers on ModalFrame or open popups call stopPropagation() so this fallback won't fire twice.
  if (e.key === "Escape") {
    if (seriesState.pendingSetReject) {
      seriesState.setPendingSetReject(null);
      return;
    }
    if (state.pendingDeleteShots.length > 0) {
      state.cancelPendingDelete();
      return;
    }
    if (state.showImmichBrowser) {
      state.setShowImmichBrowser(false);
      return;
    }
    if (state.showBatch) {
      state.setShowBatch(false);
      return;
    }
    if (state.showHelp) {
      state.setShowHelp(false);
      return;
    }
    if (state.showSettings) {
      state.setShowSettings(false);
      return;
    }
    if (
      state.settings.shootingProfileAsked === false ||
      (typeof document !== "undefined" && Boolean(document.querySelector("[data-modal-root]")))
    ) {
      return;
    }
    if (isFormControlTarget(e.target)) {
      return;
    }
    if (state.zoomed) {
      state.setZoomed(false);
      return;
    }
    if (state.lightsOut) {
      state.toggleLightsOut();
      return;
    }
    if (state.layout !== "loupe") {
      state.setLayout("loupe");
      return;
    }
    return;
  }

  // Let form controls handle all non-Escape keys natively (including Ctrl/Cmd+Z undo inside text inputs).
  if (isFormControlTarget(e.target)) {
    return;
  }

  const modalOpen = isAnyModalOpen(state, seriesState.pendingSetReject, hasDomModal);

  // Block global shortcuts (including Ctrl/Cmd+O, Ctrl/Cmd+Z/Y, and ?) while any modal/overlay is open.
  if (modalOpen) {
    return;
  }

  // Open folder shortcut works everywhere when no modal is open (layout-aware via e.key)
  if ((e.ctrlKey || e.metaKey) && key === "o") {
    e.preventDefault();
    seriesState.setPendingSetReject(null);
    state.cancelPendingDelete();
    onOpenFolder();
    return;
  }

  // Undo / Redo (layout-aware so Ctrl+Z / Ctrl+Y match QWERTZ & QWERTY)
  if ((e.ctrlKey || e.metaKey) && key === "z") {
    e.preventDefault();
    if (state.loading || state.deleting) return;
    if (e.shiftKey) {
      void state.redo();
    } else {
      void state.undo();
    }
    return;
  }
  if ((e.ctrlKey || e.metaKey) && key === "y") {
    e.preventDefault();
    if (state.loading || state.deleting) return;
    void state.redo();
    return;
  }

  // F11 (Linux/Windows) or Ctrl+Cmd+F (macOS standard) toggles native window fullscreen
  if (e.key === "F11" || (isMac && e.ctrlKey && e.metaKey && key === "f")) {
    e.preventDefault();
    void state.toggleFullscreen();
    return;
  }

  // Help modal toggle (?)
  if (e.key === "?") {
    e.preventDefault();
    state.setShowHelp(!state.showHelp);
    return;
  }

  // Don't process gallery shortcuts while source is loading, delete is in flight, or no source is open (RS-016, RS-017)
  if (state.loading || state.deleting || (!state.folderPath && state.sourceMode !== "immich")) {
    return;
  }

  const seriesEnabled = state.settings.seriesEnabled ?? true;

  // Ctrl/Cmd + ArrowLeft/ArrowRight -> jump by series/stack unit
  if ((e.ctrlKey || e.metaKey) && !e.altKey && seriesEnabled) {
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      state.stepSeriesUnit(-1);
      return;
    }
    if (e.key === "ArrowRight") {
      e.preventDefault();
      state.stepSeriesUnit(1);
      return;
    }
  }

  // Ignore unmodified shortcuts if Ctrl/Alt/Meta pressed
  if (e.ctrlKey || e.metaKey || e.altKey) {
    return;
  }

  // Let focused interactive controls handle native Space / Enter activation (RS-064)
  if ((e.key === " " || e.key === "Enter") && isInteractiveKeyboardTarget(e.target)) {
    return;
  }

  // Confirm active HDR / Focus-Stack suggestion with Enter (ignore key-repeat: RS-016)
  if (e.key === "Enter" && !e.shiftKey && !e.repeat && state.layout === "loupe" && seriesEnabled) {
    const activeShot = state.shots.find((s) => s.id === state.activeId);
    const hit = resolveSeriesForShot(activeShot, seriesState.byId, seriesState.byPath, seriesState.dismissedIds);
    if (hit && !hit.series.confirmed && hit.series.kind !== "similar") {
      e.preventDefault();
      void seriesState.confirmSeries(hit.series.kind, hit.series.members).then((tag) => {
        const err = useSeriesStore.getState().lastError;
        if (tag && err) state.showToast(`${translate("seriesPartialWriteWarning")}: ${err}`);
        else if (tag) state.showToast(translate("seriesConfirmedToast"));
        else if (err) state.showToast(err);
      });
      return;
    }
  }

  // Physical/navigation keys
  if (e.key === "ArrowLeft" || key === "j") {
    e.preventDefault();
    if (e.shiftKey) {
      state.stepPicked(-1);
    } else {
      state.stepActive(-1);
    }
    return;
  }
  if (e.key === "ArrowRight" || key === "k") {
    e.preventDefault();
    if (e.shiftKey) {
      state.stepPicked(1);
    } else {
      state.stepActive(1);
    }
    return;
  }

  // One-hand culling in Loupe & Compare: ArrowUp = Pick, ArrowDown = Reject
  if (e.key === "ArrowUp") {
    if (state.layout !== "grid") {
      e.preventDefault();
      void state.toggleFlagForActive("pick");
    }
    return;
  }
  if (e.key === "ArrowDown") {
    if (state.layout !== "grid") {
      e.preventDefault();
      void state.toggleFlagForActive("reject");
    }
    return;
  }

  if (e.key === " " || key === "p") {
    e.preventDefault();
    void state.toggleFlagForActive("pick");
    return;
  }
  if (e.key === "Delete" || (isMac && e.key === "Backspace") || key === "x") {
    e.preventDefault();
    if (e.repeat) return;
    void state.requestDeleteForActive();
    return;
  }

  switch (key) {
    case "r":
      e.preventDefault();
      if (e.shiftKey) {
        if (e.repeat) return;
        if (seriesEnabled) {
          void state.rejectRestOfSeries();
        }
      } else {
        void state.toggleFlagForActive("reject");
      }
      break;
    case "s": {
      e.preventDefault();
      const curMode = state.settings.filmstripStackMode ?? "collapsed";
      const nextMode = curMode === "collapsed" ? "expanded" : "collapsed";
      void state.saveSettings({ filmstripStackMode: nextMode }).then((ok) => {
        if (ok) {
          state.showToast(
            translate(
              nextMode === "collapsed"
                ? "seriesStackModeCollapsedToast"
                : "seriesStackModeExpandedToast",
            ),
          );
        }
      });
      break;
    }
    case "u":
      e.preventDefault();
      void state.clearFlagForActive();
      break;

    case "0":
      e.preventDefault();
      void state.setRatingForActive(0);
      break;
    case "1":
    case "2":
    case "3":
    case "4":
    case "5":
      e.preventDefault();
      void state.setRatingForActive(Number(key));
      break;

    case "6":
      e.preventDefault();
      void state.toggleColorForActive("red");
      break;
    case "7":
      e.preventDefault();
      void state.toggleColorForActive("yellow");
      break;
    case "8":
      e.preventDefault();
      void state.toggleColorForActive("green");
      break;
    case "9":
      e.preventDefault();
      void state.toggleColorForActive("blue");
      break;

    case "z":
      if (state.layout === "loupe" || state.layout === "compare") {
        e.preventDefault();
        state.toggleZoom();
      }
      break;
    case "g":
      e.preventDefault();
      state.setLayout(state.layout === "grid" ? "loupe" : "grid");
      break;
    case "c":
      e.preventDefault();
      state.setLayout(state.layout === "compare" ? "loupe" : "compare");
      break;
    case "f":
      e.preventDefault();
      state.togglePickFilter();
      break;
    case "i":
      e.preventDefault();
      state.toggleInfo();
      break;
    case "t":
      e.preventDefault();
      state.toggleFilmstrip();
      break;
    case "l":
      e.preventDefault();
      state.toggleLightsOut();
      break;
    case "h":
      if (state.layout === "loupe") {
        e.preventDefault();
        state.toggleClipping();
      }
      break;
    case "o":
      if (state.layout === "loupe") {
        e.preventDefault();
        state.toggleFocusPeaking();
      }
      break;
    case "a": {
      e.preventDefault();
      const next = !state.settings.autoAdvance;
      void state.saveSettings({ autoAdvance: next }).then((ok) => {
        if (ok) {
          state.showToast(translate(next ? "autoAdvanceOn" : "autoAdvanceOff"));
        }
      });
      break;
    }
    case "e":
      e.preventDefault();
      void state.openInRapidRaw(e.shiftKey ? "folder" : "current");
      break;
  }
}

export function useKeyboardNav({ onOpenFolder }: KeyboardOptions) {
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => handleGlobalKeyDown(e, onOpenFolder);

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onOpenFolder]);
}
