import { beforeEach, describe, expect, it, vi } from "vitest";
import type { SeriesDto, Shot } from "../types/gallery";
import { handleGlobalKeyDown, isAnyModalOpen } from "../hooks/useKeyboardNav";
import {
  mergeRecentFoldersLastShotIds,
  resolveResumedShot,
  useGalleryStore,
} from "../store/useGalleryStore";
import { useSeriesStore } from "../store/useSeriesStore";
import { clampSeriesNumber } from "./SettingsModal";

function makeShot(id: string, stem: string, path: string): Shot {
  return {
    id,
    stem,
    displayName: `${stem}.ARW`,
    primaryPath: path,
    previewPath: path,
    rawFile: null,
    jpgFile: null,
    isPair: false,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 0,
    sizeBytes: 1024,
  };
}

function makeEvent(
  key: string,
  opts: {
    ctrlKey?: boolean;
    metaKey?: boolean;
    shiftKey?: boolean;
    altKey?: boolean;
    repeat?: boolean;
    tagName?: string;
    isContentEditable?: boolean;
    role?: string;
  } = {},
) {
  const preventDefault = vi.fn();
  const stopPropagation = vi.fn();
  const target = {
    tagName: opts.tagName ?? "DIV",
    isContentEditable: opts.isContentEditable ?? false,
    getAttribute: (attr: string) => (attr === "role" ? (opts.role ?? null) : null),
    closest: () => null,
  } as unknown as EventTarget;

  const event = {
    key,
    ctrlKey: opts.ctrlKey ?? false,
    metaKey: opts.metaKey ?? false,
    shiftKey: opts.shiftKey ?? false,
    altKey: opts.altKey ?? false,
    repeat: opts.repeat ?? false,
    target,
    preventDefault,
    stopPropagation,
  } as unknown as KeyboardEvent;

  return { event, preventDefault, stopPropagation };
}

function makeHdrSeries(): SeriesDto {
  return {
    id: "hdr-1",
    kind: "hdr",
    confidence: 0.9,
    members: ["/photos/day1/DSC0001.ARW", "/photos/day1/DSC0002.ARW"],
    outliers: [],
    tooLong: false,
    confirmed: false,
    orphaned: false,
    nextBoundary: null,
    evOffsets: {},
  };
}

describe("WP-06 RS-064 useKeyboardNav guards", () => {
  const baseShot = makeShot("/photos/day1/DSC0001.ARW", "DSC0001", "/photos/day1/DSC0001.ARW");

  beforeEach(() => {
    useSeriesStore.setState({
      pendingSetReject: null,
      byId: {},
      byPath: {},
      dismissedIds: {},
    });
    useGalleryStore.setState({
      sourceMode: "local",
      folderPath: "/photos/day1",
      loading: false,
      deleting: false,
      layout: "loupe",
      shots: [baseShot],
      activeId: baseShot.id,
      selectedIds: [baseShot.id],
      showSettings: false,
      showHelp: false,
      showBatch: false,
      showImmichBrowser: false,
      pendingDeleteShots: [],
      settings: {
        ...useGalleryStore.getState().settings,
        shootingProfileAsked: true,
        seriesEnabled: true,
      },
    });
  });

  it("lets focused buttons handle Space and Enter natively without hijacking pick or series confirm", () => {
    const toggleFlagSpy = vi.spyOn(useGalleryStore.getState(), "toggleFlagForActive");
    const confirmSeriesSpy = vi.spyOn(useSeriesStore.getState(), "confirmSeries");
    const series = makeHdrSeries();
    useSeriesStore.setState({
      byId: { [series.id]: series },
      byPath: {
        [baseShot.primaryPath]: { seriesId: series.id, index: 0, isOutlier: false },
      },
    });

    const onOpenFolder = vi.fn();
    const space = makeEvent(" ", { tagName: "BUTTON" });
    handleGlobalKeyDown(space.event, onOpenFolder, false);
    expect(space.preventDefault).not.toHaveBeenCalled();
    expect(toggleFlagSpy).not.toHaveBeenCalled();

    const enter = makeEvent("Enter", { tagName: "BUTTON" });
    handleGlobalKeyDown(enter.event, onOpenFolder, false);
    expect(enter.preventDefault).not.toHaveBeenCalled();
    expect(confirmSeriesSpy).not.toHaveBeenCalled();

    const roleButtonSpace = makeEvent(" ", { tagName: "DIV", role: "button" });
    handleGlobalKeyDown(roleButtonSpace.event, onOpenFolder, false);
    expect(roleButtonSpace.preventDefault).not.toHaveBeenCalled();
    expect(toggleFlagSpy).not.toHaveBeenCalled();

    toggleFlagSpy.mockRestore();
    confirmSeriesSpy.mockRestore();
  });

  it("blocks Ctrl+O, Ctrl+Z, Ctrl+Y, and ? while any modal is open", () => {
    const onOpenFolder = vi.fn();
    const undoSpy = vi.spyOn(useGalleryStore.getState(), "undo");
    const redoSpy = vi.spyOn(useGalleryStore.getState(), "redo");
    const setShowHelpSpy = vi.spyOn(useGalleryStore.getState(), "setShowHelp");

    const modalStates: Array<() => void> = [
      () => useGalleryStore.setState({ showSettings: true }),
      () => useSeriesStore.setState({ pendingSetReject: { shotId: baseShot.id, series: makeHdrSeries() } }),
      () =>
        useGalleryStore.setState({
          settings: { ...useGalleryStore.getState().settings, shootingProfileAsked: false },
        }),
    ];

    for (const openModal of modalStates) {
      useGalleryStore.setState({
        showSettings: false,
        showHelp: false,
        showBatch: false,
        showImmichBrowser: false,
        pendingDeleteShots: [],
        settings: { ...useGalleryStore.getState().settings, shootingProfileAsked: true },
      });
      useSeriesStore.setState({ pendingSetReject: null });
      openModal();

      expect(
        isAnyModalOpen(
          useGalleryStore.getState(),
          useSeriesStore.getState().pendingSetReject,
          false,
        ),
      ).toBe(true);

      handleGlobalKeyDown(makeEvent("o", { ctrlKey: true }).event, onOpenFolder, false);
      handleGlobalKeyDown(makeEvent("z", { ctrlKey: true }).event, onOpenFolder, false);
      handleGlobalKeyDown(makeEvent("y", { ctrlKey: true }).event, onOpenFolder, false);
      handleGlobalKeyDown(makeEvent("?").event, onOpenFolder, false);

      expect(onOpenFolder).not.toHaveBeenCalled();
      expect(undoSpy).not.toHaveBeenCalled();
      expect(redoSpy).not.toHaveBeenCalled();
      expect(setShowHelpSpy).not.toHaveBeenCalled();
    }

    // Also blocks when a DOM [data-modal-root] overlay is open
    useGalleryStore.setState({
      showSettings: false,
      settings: { ...useGalleryStore.getState().settings, shootingProfileAsked: true },
    });
    useSeriesStore.setState({ pendingSetReject: null });
    handleGlobalKeyDown(makeEvent("o", { ctrlKey: true }).event, onOpenFolder, true);
    handleGlobalKeyDown(makeEvent("?").event, onOpenFolder, true);
    expect(onOpenFolder).not.toHaveBeenCalled();
    expect(setShowHelpSpy).not.toHaveBeenCalled();

    undoSpy.mockRestore();
    redoSpy.mockRestore();
    setShowHelpSpy.mockRestore();
  });

  it("allows Escape to close overlays even when focus is inside an input control", () => {
    useGalleryStore.setState({ showSettings: true });
    const onOpenFolder = vi.fn();

    handleGlobalKeyDown(makeEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, true);
    expect(useGalleryStore.getState().showSettings).toBe(false);

    // Non-Escape keys inside form controls are left untouched (e.g. native Ctrl+Z undo)
    const undoSpy = vi.spyOn(useGalleryStore.getState(), "undo");
    const ctrlZ = makeEvent("z", { ctrlKey: true, tagName: "INPUT" });
    handleGlobalKeyDown(ctrlZ.event, onOpenFolder, false);
    expect(ctrlZ.preventDefault).not.toHaveBeenCalled();
    expect(undoSpy).not.toHaveBeenCalled();
    undoSpy.mockRestore();

    // Also closes pendingSetReject from inside a textarea
    useSeriesStore.setState({ pendingSetReject: { shotId: baseShot.id, series: makeHdrSeries() } });
    handleGlobalKeyDown(makeEvent("Escape", { tagName: "TEXTAREA" }).event, onOpenFolder, true);
    expect(useSeriesStore.getState().pendingSetReject).toBeNull();
  });

  it("does not leak Escape into background zoomed/lightsOut/layout state during ShootingProfileModal", () => {
    useGalleryStore.setState({
      zoomed: true,
      lightsOut: true,
      layout: "compare",
      settings: { ...useGalleryStore.getState().settings, shootingProfileAsked: false },
    });
    handleGlobalKeyDown(makeEvent("Escape").event, vi.fn(), true);
    expect(useGalleryStore.getState().zoomed).toBe(true);
    expect(useGalleryStore.getState().lightsOut).toBe(true);
    expect(useGalleryStore.getState().layout).toBe("compare");
  });
});

describe("WP-06 RS-071 RecentFolder resume & SettingsModal clamps", () => {
  it("prefers exact lastShotId over duplicate lastStem across subfolders", () => {
    const day1 = makeShot("/trip/day1/IMG_0001.ARW", "IMG_0001", "/trip/day1/IMG_0001.ARW");
    const day2 = makeShot("/trip/day2/IMG_0001.ARW", "IMG_0001", "/trip/day2/IMG_0001.ARW");
    const shots = [day1, day2];

    // Exact ID selects day2 despite duplicate stem matching day1 first
    expect(resolveResumedShot(shots, { lastShotId: day2.id, lastStem: "IMG_0001" })).toBe(day2);

    // Missing or stale lastShotId falls back to case-insensitive lastStem
    expect(resolveResumedShot(shots, { lastShotId: "/trip/deleted.ARW", lastStem: "img_0001" })).toBe(
      day1,
    );
    expect(resolveResumedShot(shots, { lastStem: "IMG_0001" })).toBe(day1);
    expect(resolveResumedShot(shots, undefined)).toBeUndefined();
  });

  it("preserves lastShotId on all other recent folders when merging backend positions", () => {
    const previous = [
      { path: "/trip/a", lastStem: "IMG_0001", lastShotId: "/trip/a/sub2/IMG_0001.ARW", lastOpenedMs: 10 },
      { path: "/trip/b", lastStem: "IMG_0002", lastShotId: "/trip/b/sub1/IMG_0002.ARW", lastOpenedMs: 20 },
    ];
    const incomingFromBackend = [
      { path: "/trip/b", lastStem: "IMG_0002", lastOpenedMs: 30 },
      { path: "/trip/a", lastStem: "IMG_0001", lastOpenedMs: 10 },
      { path: "/trip/c", lastStem: "IMG_0003", lastOpenedMs: 40 },
    ];
    const merged = mergeRecentFoldersLastShotIds(
      incomingFromBackend,
      previous,
      "/trip/c",
      "/trip/c/IMG_0003.ARW",
    );
    expect(merged.find((rf) => rf.path === "/trip/a")?.lastShotId).toBe(
      "/trip/a/sub2/IMG_0001.ARW",
    );
    expect(merged.find((rf) => rf.path === "/trip/b")?.lastShotId).toBe(
      "/trip/b/sub1/IMG_0002.ARW",
    );
    expect(merged.find((rf) => rf.path === "/trip/c")?.lastShotId).toBe(
      "/trip/c/IMG_0003.ARW",
    );
  });

  it("clamps maxGapS strictly between min and max bounds", () => {
    expect(clampSeriesNumber("0", 1, 3600, 10)).toBe(10);
    expect(clampSeriesNumber("-5", 1, 3600, 10)).toBe(1);
    expect(clampSeriesNumber("99999", 1, 3600, 10)).toBe(3600);
    expect(clampSeriesNumber("45", 1, 3600, 10)).toBe(45);
    expect(clampSeriesNumber("abc", 1, 3600, 10)).toBe(10);
  });
});
