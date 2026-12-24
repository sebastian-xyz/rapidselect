import React, { createElement, type ReactElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { AppSettings, SeriesDto, Shot } from "../types/gallery";
import type { OpenImmichResponse, ScanFolderResponse } from "../store/types";
import { getVisibleFromState, useGalleryStore } from "../store/useGalleryStore";
import { useSeriesStore } from "../store/useSeriesStore";
import { handleGlobalKeyDown, isAnyModalOpen } from "../hooks/useKeyboardNav";
import { DeleteConfirmModal } from "./DeleteConfirmModal";
import { EmptyState } from "./EmptyState";
import { SetRejectConfirmModal } from "./SetRejectConfirmModal";
import { ShortcutHelp } from "./ShortcutHelp";
import { TopBar } from "./TopBar";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);

let nextSourceGen = 100;
let nextImmichGen = 100;
const allocSourceGen = () => ++nextSourceGen;
const allocImmichGen = () => ++nextImmichGen;

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/**
 * Renders a component to static HTML while reading live Zustand v5 store state (`getState()`).
 * Zustand v5's `useStore` binds `getServerSnapshot` to `getInitialState()`, which would otherwise
 * ignore `setState()` mutations during `renderToStaticMarkup`.
 */
function renderStaticWithLiveZustand(element: ReactElement): string {
  const spy = vi
    .spyOn(React, "useSyncExternalStore")
    .mockImplementation((_subscribe, getSnapshot) => getSnapshot());
  try {
    return renderToStaticMarkup(element);
  } finally {
    spy.mockRestore();
  }
}

function makeShot(overrides: Partial<Shot> & { id: string }): Shot {
  const stem = overrides.stem ?? overrides.id;
  const primaryPath = overrides.primaryPath ?? `/photos/${stem}.ARW`;
  const previewPath = overrides.previewPath ?? primaryPath;
  return {
    stem,
    displayName: `${stem}.ARW`,
    primaryPath,
    previewPath,
    rawFile: {
      path: primaryPath,
      fileName: `${stem}.ARW`,
      stem,
      ext: "ARW",
      kind: "raw",
      sizeBytes: 24_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    jpgFile: null,
    isPair: false,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 1_700_000_000_000,
    sizeBytes: 24_000_000,
    ...overrides,
  };
}

function makePairShot(
  stem: string,
  rawPath: string,
  jpgPath: string,
  overrides: Partial<Shot> = {},
): Shot {
  return {
    id: `pair::${rawPath}`,
    stem,
    displayName: `${stem}.ARW`,
    primaryPath: rawPath,
    previewPath: jpgPath,
    rawFile: {
      path: rawPath,
      fileName: `${stem}.ARW`,
      stem,
      ext: "ARW",
      kind: "raw",
      sizeBytes: 25_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    jpgFile: {
      path: jpgPath,
      fileName: `${stem}.JPG`,
      stem,
      ext: "JPG",
      kind: "standard",
      sizeBytes: 4_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    isPair: true,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 1_700_000_000_000,
    sizeBytes: 29_000_000,
    ...overrides,
  };
}

function makeSeries(overrides: Partial<SeriesDto> = {}): SeriesDto {
  return {
    id: "hdr-1",
    kind: "hdr",
    confidence: 0.94,
    members: ["/photos/DSC0001.ARW", "/photos/DSC0002.ARW", "/photos/DSC0003.ARW"],
    outliers: [],
    tooLong: false,
    confirmed: false,
    orphaned: false,
    nextBoundary: null,
    evOffsets: {},
    sharpestMember: null,
    ...overrides,
  };
}

function baseSettings(overrides: Partial<AppSettings> = {}): AppSettings {
  return {
    rapidrawCommand: null,
    defaultViewMode: "smartPair",
    syncJpgSidecar: false,
    enableXmpSync: false,
    autoAdvance: false,
    confirmDelete: true,
    includeSubfolders: false,
    language: "en",
    theme: "dark",
    recentFolders: [],
    immichUrl: null,
    immichAllowInvalidCerts: false,
    seriesEnabled: true,
    shootingProfile: "general",
    seriesOverrides: {},
    filmstripStackMode: "collapsed",
    shootingProfileAsked: true,
    ...overrides,
  };
}

function makeKeyEvent(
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
    matchesClosest?: boolean;
  } = {},
) {
  const preventDefault = vi.fn();
  const stopPropagation = vi.fn();
  const target = {
    tagName: opts.tagName ?? "DIV",
    isContentEditable: opts.isContentEditable ?? false,
    getAttribute: (attr: string) => (attr === "role" ? (opts.role ?? null) : null),
    closest: () => (opts.matchesClosest ? ({} as Element) : null),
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

function resetStores(
  shots: Shot[] = [],
  extraGallery: Partial<ReturnType<typeof useGalleryStore.getState>> = {},
) {
  useSeriesStore.setState({
    presets: [],
    generation: 0,
    blockedGeneration: 0,
    acceptingEvents: true,
    analyzing: false,
    byId: {},
    byPath: {},
    membershipsByPath: {},
    warnings: [],
    pendingClusterSizes: {},
    dismissedIds: {},
    sessionProfile: null,
    sessionOverrides: null,
    pendingSetReject: null,
    lastError: null,
  });

  useGalleryStore.setState({
    initialized: true,
    sourceMode: "local",
    folderPath: "/photos/default",
    immichSource: null,
    immichSourceLabel: null,
    immichAlbumId: null,
    immichGeneration: 0,
    sourceGeneration: allocSourceGen(),
    immichSyncingMetadata: false,
    shots,
    loading: false,
    deleting: false,
    error: null,
    toast: null,
    viewMode: "smartPair",
    sortBy: "nameAsc",
    statusFilter: "all",
    minRating: 0,
    colorFilter: null,
    editedOnly: false,
    seriesFilter: "all",
    layout: "loupe",
    zoomed: false,
    lightsOut: false,
    showClipping: false,
    showFocusPeaking: false,
    activeId: shots[0]?.id ?? null,
    selectedIds: shots[0] ? [shots[0].id] : [],
    compareSecondId: shots[1]?.id ?? null,
    showFilmstrip: true,
    showInfo: false,
    showSettings: false,
    showHelp: false,
    showBatch: false,
    showImmichBrowser: false,
    pendingDeleteShots: [],
    pendingDeleteExtraMembers: [],
    pendingDeleteResolvedPaths: [],
    pendingDeleteGeneration: null,
    pendingDeleteOpId: null,
    settings: baseSettings(),
    rapidrawInfo: null,
    immichStatus: null,
    undoStack: [],
    redoStack: [],
    ...extraGallery,
  });
}

describe("WP-08 RS-083 Frontend Deferred-IPC, Hooks, Modal Focus & Source-Switch Integration", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockedInvoke.mockReset();
    mockedInvoke.mockResolvedValue(undefined);
    resetStores();
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  describe("1. Out-of-order / stale deferred IPC responses", () => {
    it("keeps folder B active when openFolder(A) resolves after openFolder(B)", async () => {
      const a1 = makeShot({ id: "/photos/a/A01.ARW", stem: "A01", primaryPath: "/photos/a/A01.ARW" });
      const a2 = makeShot({ id: "/photos/a/A02.ARW", stem: "A02", primaryPath: "/photos/a/A02.ARW" });
      const b1 = makeShot({ id: "/photos/b/B01.ARW", stem: "B01", primaryPath: "/photos/b/B01.ARW" });
      const b2 = makeShot({ id: "/photos/b/B02.ARW", stem: "B02", primaryPath: "/photos/b/B02.ARW" });

      const genA = allocSourceGen();
      const genB = allocSourceGen();
      const openADeferred = createDeferred<ScanFolderResponse>();
      const openBDeferred = createDeferred<ScanFolderResponse>();

      mockedInvoke.mockImplementation((cmd, args: unknown) => {
        if (cmd === "scan_folder") {
          const folder = (args as { folderPath: string }).folderPath;
          if (folder === "/photos/a") return openADeferred.promise;
          if (folder === "/photos/b") return openBDeferred.promise;
        }
        if (cmd === "analyze_series") return Promise.resolve(1);
        return Promise.resolve(undefined);
      });

      const reqA = useGalleryStore.getState().openFolder("/photos/a");
      const reqB = useGalleryStore.getState().openFolder("/photos/b");
      expect(useGalleryStore.getState().loading).toBe(true);

      // Folder B finishes first and becomes active
      openBDeferred.resolve({ folderPath: "/photos/b", shots: [b1, b2], sourceGeneration: genB });
      await reqB;

      expect(useGalleryStore.getState().loading).toBe(false);
      expect(useGalleryStore.getState().folderPath).toBe("/photos/b");
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual([b1.id, b2.id]);
      expect(useGalleryStore.getState().activeId).toBe(b1.id);
      expect(useGalleryStore.getState().sourceGeneration).toBe(genB);

      // Stale Folder A finishes late -> must NOT overwrite any state
      openADeferred.resolve({ folderPath: "/photos/a", shots: [a1, a2], sourceGeneration: genA });
      await reqA;

      const finalState = useGalleryStore.getState();
      expect(finalState.folderPath).toBe("/photos/b");
      expect(finalState.shots.map((s) => s.id)).toEqual([b1.id, b2.id]);
      expect(finalState.activeId).toBe(b1.id);
      expect(finalState.selectedIds).toEqual([b1.id]);
      expect(finalState.sourceGeneration).toBe(genB);
      expect(finalState.loading).toBe(false);
    });

    it("discards refreshFolderSilently when it resolves after an explicit openFolder to another folder", async () => {
      const a1 = makeShot({ id: "/photos/a/A01.ARW", stem: "A01", primaryPath: "/photos/a/A01.ARW" });
      const a2 = makeShot({ id: "/photos/a/A02.ARW", stem: "A02", primaryPath: "/photos/a/A02.ARW" });
      const b1 = makeShot({ id: "/photos/b/B01.ARW", stem: "B01", primaryPath: "/photos/b/B01.ARW" });

      const genInitial = allocSourceGen();
      const genSilent = allocSourceGen();
      const genB = allocSourceGen();
      resetStores([a1], { folderPath: "/photos/a", sourceGeneration: genInitial });

      const silentDeferred = createDeferred<ScanFolderResponse>();
      const openBDeferred = createDeferred<ScanFolderResponse>();

      mockedInvoke.mockImplementation((cmd, args: unknown) => {
        if (cmd === "scan_folder") {
          const payload = args as { folderPath: string; isSilentRefresh?: boolean };
          if (payload.isSilentRefresh) return silentDeferred.promise;
          if (payload.folderPath === "/photos/b") return openBDeferred.promise;
        }
        if (cmd === "analyze_series") return Promise.resolve(2);
        return Promise.resolve(undefined);
      });

      const silentPromise = useGalleryStore.getState().refreshFolderSilently("/photos/a");
      const openBPromise = useGalleryStore.getState().openFolder("/photos/b");

      // Explicit openFolder(/photos/b) resolves first
      openBDeferred.resolve({ folderPath: "/photos/b", shots: [b1], sourceGeneration: genB });
      await openBPromise;
      expect(useGalleryStore.getState().folderPath).toBe("/photos/b");
      expect(useGalleryStore.getState().sourceGeneration).toBe(genB);

      // Stale silent refresh for /photos/a resolves afterward -> cleanly discarded
      silentDeferred.resolve({
        folderPath: "/photos/a",
        shots: [a1, a2],
        sourceGeneration: genSilent,
      });
      await silentPromise;

      const cur = useGalleryStore.getState();
      expect(cur.folderPath).toBe("/photos/b");
      expect(cur.shots.map((s) => s.id)).toEqual([b1.id]);
      expect(cur.activeId).toBe(b1.id);
      expect(cur.sourceGeneration).toBe(genB);
    });

    it("prevents openImmichSource vs openFolder races from clobbering the latest source in either direction", async () => {
      const localWin = makeShot({
        id: "/photos/local-win/L01.ARW",
        stem: "L01",
        primaryPath: "/photos/local-win/L01.ARW",
      });
      const immichLate = makeShot({
        id: "immich://asset-late",
        stem: "IMM01",
        primaryPath: "immich://asset-late",
      });

      const genLocalWin = allocSourceGen();
      const genImmichLate = allocSourceGen();
      const immichGen1 = allocImmichGen();

      const immichDeferred1 = createDeferred<OpenImmichResponse>();
      const localDeferred1 = createDeferred<ScanFolderResponse>();

      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "open_immich_source") return immichDeferred1.promise;
        if (cmd === "scan_folder") return localDeferred1.promise;
        if (cmd === "analyze_series") return Promise.resolve(3);
        return Promise.resolve(undefined);
      });

      // Direction 1: Immich starts first, then local openFolder starts and resolves first
      const immichReq1 = useGalleryStore
        .getState()
        .openImmichSource({ kind: "album", albumId: "alb-late", albumName: "Late Album" });
      const localReq1 = useGalleryStore.getState().openFolder("/photos/local-win");

      localDeferred1.resolve({
        folderPath: "/photos/local-win",
        shots: [localWin],
        sourceGeneration: genLocalWin,
      });
      await localReq1;

      immichDeferred1.resolve({
        sourceLabel: "Late Album",
        albumId: "alb-late",
        shots: [immichLate],
        generation: immichGen1,
        sourceGeneration: genImmichLate,
        totalMetadataTargets: 1,
      });
      await immichReq1;

      let state = useGalleryStore.getState();
      expect(state.sourceMode).toBe("local");
      expect(state.folderPath).toBe("/photos/local-win");
      expect(state.immichSource).toBeNull();
      expect(state.shots.map((s) => s.id)).toEqual([localWin.id]);
      expect(state.activeId).toBe(localWin.id);
      expect(state.sourceGeneration).toBe(genLocalWin);

      // Direction 2: Local openFolder starts first, then openImmichSource starts and resolves first
      const localLate = makeShot({
        id: "/photos/local-late/L99.ARW",
        stem: "L99",
        primaryPath: "/photos/local-late/L99.ARW",
      });
      const immichWin = makeShot({
        id: "immich://asset-win",
        stem: "IMM02",
        primaryPath: "immich://asset-win",
      });

      const genLocalLate = allocSourceGen();
      const genImmichWin = allocSourceGen();
      const immichGen2 = allocImmichGen();

      const localDeferred2 = createDeferred<ScanFolderResponse>();
      const immichDeferred2 = createDeferred<OpenImmichResponse>();

      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "scan_folder") return localDeferred2.promise;
        if (cmd === "open_immich_source") return immichDeferred2.promise;
        if (cmd === "analyze_series") return Promise.resolve(4);
        return Promise.resolve(undefined);
      });

      const localReq2 = useGalleryStore.getState().openFolder("/photos/local-late");
      const immichReq2 = useGalleryStore
        .getState()
        .openImmichSource({ kind: "album", albumId: "alb-win", albumName: "Winning Album" });

      immichDeferred2.resolve({
        sourceLabel: "Winning Album",
        albumId: "alb-win",
        shots: [immichWin],
        generation: immichGen2,
        sourceGeneration: genImmichWin,
        totalMetadataTargets: 0,
      });
      await immichReq2;

      localDeferred2.resolve({
        folderPath: "/photos/local-late",
        shots: [localLate],
        sourceGeneration: genLocalLate,
      });
      await localReq2;

      state = useGalleryStore.getState();
      expect(state.sourceMode).toBe("immich");
      expect(state.folderPath).toBeNull();
      expect(state.immichAlbumId).toBe("alb-win");
      expect(state.immichGeneration).toBe(immichGen2);
      expect(state.shots.map((s) => s.id)).toEqual([immichWin.id]);
      expect(state.activeId).toBe(immichWin.id);
      expect(state.sourceGeneration).toBe(genImmichWin);
    });
  });

  describe("2. Loading & deleting locks + keyboard isolation", () => {
    it("blocks culling, navigation, delete, and undo/redo shortcuts while openFolder is pending", async () => {
      const s1 = makeShot({ id: "/photos/d1/S1.ARW", stem: "S1", primaryPath: "/photos/d1/S1.ARW" });
      const s2 = makeShot({ id: "/photos/d1/S2.ARW", stem: "S2", primaryPath: "/photos/d1/S2.ARW" });
      const next1 = makeShot({ id: "/photos/d2/N1.ARW", stem: "N1", primaryPath: "/photos/d2/N1.ARW" });
      const next2 = makeShot({ id: "/photos/d2/N2.ARW", stem: "N2", primaryPath: "/photos/d2/N2.ARW" });

      resetStores([s1, s2], {
        folderPath: "/photos/d1",
        undoStack: [
          {
            kind: "flag",
            items: [
              {
                shotId: s1.id,
                primaryPath: s1.primaryPath,
                paths: [s1.primaryPath],
                prevFlag: null,
                nextFlag: "pick",
                prevRating: 0,
                nextRating: 0,
                prevColor: null,
                nextColor: null,
              },
            ],
          },
        ],
        redoStack: [
          {
            kind: "flag",
            items: [
              {
                shotId: s2.id,
                primaryPath: s2.primaryPath,
                paths: [s2.primaryPath],
                prevFlag: null,
                nextFlag: "reject",
                prevRating: 0,
                nextRating: 0,
                prevColor: null,
                nextColor: null,
              },
            ],
          },
        ],
      });

      const hdr = makeSeries({ members: [s1.primaryPath, s2.primaryPath], confirmed: false });
      useSeriesStore.setState({
        byId: { [hdr.id]: hdr },
        byPath: { [s1.primaryPath]: { seriesId: hdr.id, index: 0, isOutlier: false } },
      });

      const openDeferred = createDeferred<ScanFolderResponse>();
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "scan_folder") return openDeferred.promise;
        if (cmd === "analyze_series") return Promise.resolve(5);
        return Promise.resolve(undefined);
      });

      const toggleFlagSpy = vi.spyOn(useGalleryStore.getState(), "toggleFlagForActive");
      const clearFlagSpy = vi.spyOn(useGalleryStore.getState(), "clearFlagForActive");
      const setRatingSpy = vi.spyOn(useGalleryStore.getState(), "setRatingForActive");
      const stepActiveSpy = vi.spyOn(useGalleryStore.getState(), "stepActive");
      const stepSeriesSpy = vi.spyOn(useGalleryStore.getState(), "stepSeriesUnit");
      const deleteSpy = vi.spyOn(useGalleryStore.getState(), "requestDeleteForActive");
      const undoSpy = vi.spyOn(useGalleryStore.getState(), "undo");
      const redoSpy = vi.spyOn(useGalleryStore.getState(), "redo");
      const confirmSeriesSpy = vi.spyOn(useSeriesStore.getState(), "confirmSeries");

      const openPromise = useGalleryStore.getState().openFolder("/photos/d2");
      expect(useGalleryStore.getState().loading).toBe(true);

      const onOpenFolder = vi.fn();
      const blockedEvents = [
        makeKeyEvent("z", { ctrlKey: true }),
        makeKeyEvent("z", { ctrlKey: true, shiftKey: true }),
        makeKeyEvent("y", { ctrlKey: true }),
        makeKeyEvent("Delete"),
        makeKeyEvent("x"),
        makeKeyEvent("p"),
        makeKeyEvent(" "),
        makeKeyEvent("r"),
        makeKeyEvent("u"),
        makeKeyEvent("4"),
        makeKeyEvent("ArrowLeft"),
        makeKeyEvent("ArrowRight"),
        makeKeyEvent("ArrowUp"),
        makeKeyEvent("ArrowDown"),
        makeKeyEvent("ArrowRight", { ctrlKey: true }),
        makeKeyEvent("Enter"),
      ];

      for (const { event } of blockedEvents) {
        handleGlobalKeyDown(event, onOpenFolder, false);
      }

      expect(toggleFlagSpy).not.toHaveBeenCalled();
      expect(clearFlagSpy).not.toHaveBeenCalled();
      expect(setRatingSpy).not.toHaveBeenCalled();
      expect(stepActiveSpy).not.toHaveBeenCalled();
      expect(stepSeriesSpy).not.toHaveBeenCalled();
      expect(deleteSpy).not.toHaveBeenCalled();
      expect(undoSpy).not.toHaveBeenCalled();
      expect(redoSpy).not.toHaveBeenCalled();
      expect(confirmSeriesSpy).not.toHaveBeenCalled();

      // Once openFolder settles, keyboard navigation resumes normally
      openDeferred.resolve({
        folderPath: "/photos/d2",
        shots: [next1, next2],
        sourceGeneration: allocSourceGen(),
      });
      await openPromise;
      expect(useGalleryStore.getState().loading).toBe(false);

      handleGlobalKeyDown(makeKeyEvent("ArrowRight").event, onOpenFolder, false);
      expect(stepActiveSpy).toHaveBeenCalledWith(1);
      expect(useGalleryStore.getState().activeId).toBe(next2.id);
    });

    it("blocks Ctrl+Z, Ctrl+Y, Delete, x, p, r, and ArrowLeft/ArrowRight while deleting is in flight", async () => {
      const s1 = makeShot({ id: "/photos/del/S1.ARW", stem: "S1", primaryPath: "/photos/del/S1.ARW" });
      const s2 = makeShot({ id: "/photos/del/S2.ARW", stem: "S2", primaryPath: "/photos/del/S2.ARW" });
      const gen = allocSourceGen();

      resetStores([s1, s2], {
        folderPath: "/photos/del",
        sourceGeneration: gen,
        pendingDeleteShots: [s1],
        pendingDeleteResolvedPaths: [s1.primaryPath],
        pendingDeleteGeneration: gen,
        pendingDeleteOpId: 42,
      });

      const trashDeferred = createDeferred<{ trashed: string[]; failed: string[] }>();
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "trash_files") return trashDeferred.promise;
        return Promise.resolve(undefined);
      });

      const undoSpy = vi.spyOn(useGalleryStore.getState(), "undo");
      const redoSpy = vi.spyOn(useGalleryStore.getState(), "redo");
      const deleteSpy = vi.spyOn(useGalleryStore.getState(), "requestDeleteForActive");
      const toggleFlagSpy = vi.spyOn(useGalleryStore.getState(), "toggleFlagForActive");
      const stepActiveSpy = vi.spyOn(useGalleryStore.getState(), "stepActive");

      // Kick off real confirmPendingDelete -> enters deleting: true while trash_files is pending
      const confirmPromise = useGalleryStore.getState().confirmPendingDelete(42);
      expect(useGalleryStore.getState().deleting).toBe(true);
      expect(useGalleryStore.getState().pendingDeleteShots).toHaveLength(0);

      const onOpenFolder = vi.fn();
      const blockedKeys = [
        makeKeyEvent("z", { ctrlKey: true }),
        makeKeyEvent("y", { ctrlKey: true }),
        makeKeyEvent("Delete"),
        makeKeyEvent("x"),
        makeKeyEvent("p"),
        makeKeyEvent("r"),
        makeKeyEvent("ArrowLeft"),
        makeKeyEvent("ArrowRight"),
      ];

      for (const { event } of blockedKeys) {
        handleGlobalKeyDown(event, onOpenFolder, false);
      }

      expect(undoSpy).not.toHaveBeenCalled();
      expect(redoSpy).not.toHaveBeenCalled();
      expect(deleteSpy).not.toHaveBeenCalled();
      expect(toggleFlagSpy).not.toHaveBeenCalled();
      expect(stepActiveSpy).not.toHaveBeenCalled();

      trashDeferred.resolve({ trashed: [s1.primaryPath], failed: [] });
      await confirmPromise;

      expect(useGalleryStore.getState().deleting).toBe(false);
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual([s2.id]);
      expect(useGalleryStore.getState().activeId).toBe(s2.id);
    });
  });

  describe("3. Filter reconciliation, view/sort projections & Immich album removals", () => {
    it("reconciles activeId, selectedIds, and compareSecondId cleanly across setStatusFilter", () => {
      const s1 = makeShot({ id: "s1", flag: null });
      const s2 = makeShot({ id: "s2", flag: "pick" });
      const s3 = makeShot({ id: "s3", flag: "pick" });
      resetStores([s1, s2, s3], {
        activeId: "s1",
        selectedIds: ["s1", "s2"],
        compareSecondId: "s2",
      });

      // Filtering out unflagged active shot moves activeId to first picked shot
      useGalleryStore.getState().setStatusFilter("picked");
      let cur = useGalleryStore.getState();
      expect(cur.activeId).toBe("s2");
      expect(cur.selectedIds).toEqual(["s2"]);
      expect(cur.compareSecondId).toBe("s3");
      expect(getVisibleFromState(cur).map((s) => s.id)).toEqual(["s2", "s3"]);

      // Filtering to an empty bucket clears activeId, selectedIds, and compareSecondId
      useGalleryStore.getState().setStatusFilter("rejected");
      cur = useGalleryStore.getState();
      expect(cur.activeId).toBeNull();
      expect(cur.selectedIds).toEqual([]);
      expect(cur.compareSecondId).toBeNull();

      // Returning to "all" restores activeId to first valid shot
      useGalleryStore.getState().setStatusFilter("all");
      cur = useGalleryStore.getState();
      expect(cur.activeId).toBe("s1");
      expect(cur.selectedIds).toEqual(["s1"]);
      expect(cur.compareSecondId).toBe("s2");
    });

    it("reconciles activeId, selectedIds, and compareSecondId across deferred setViewMode and setSortBy", async () => {
      const pair1 = makePairShot("DSC0001", "/photos/DSC0001.ARW", "/photos/DSC0001.JPG");
      const pair2 = makePairShot("DSC0002", "/photos/DSC0002.ARW", "/photos/DSC0002.JPG");
      const raw1 = makeShot({ id: "/photos/DSC0001.ARW", stem: "DSC0001", primaryPath: "/photos/DSC0001.ARW" });
      const raw2 = makeShot({ id: "/photos/DSC0002.ARW", stem: "DSC0002", primaryPath: "/photos/DSC0002.ARW" });

      resetStores([pair1, pair2], {
        viewMode: "smartPair",
        sortBy: "nameAsc",
        activeId: pair2.id,
        selectedIds: [pair2.id],
        compareSecondId: pair1.id,
      });

      const viewRawDeferred = createDeferred<Shot[]>();
      const viewJpgDeferred = createDeferred<Shot[]>();
      const sortDeferred = createDeferred<Shot[]>();
      let projCall = 0;

      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "project_shots") {
          projCall += 1;
          if (projCall === 1) return viewRawDeferred.promise;
          if (projCall === 2) return viewJpgDeferred.promise;
          return sortDeferred.promise;
        }
        if (cmd === "analyze_series") return Promise.resolve(6);
        return Promise.resolve(undefined);
      });

      // Switch smartPair -> rawOnly: stem matching keeps DSC0002 active
      const viewRawPromise = useGalleryStore.getState().setViewMode("rawOnly");
      viewRawDeferred.resolve([raw1, raw2]);
      await viewRawPromise;

      let cur = useGalleryStore.getState();
      expect(cur.activeId).toBe(raw2.id);
      expect(cur.selectedIds).toEqual([raw2.id]);
      expect(cur.compareSecondId).toBe(raw1.id);

      // Switch rawOnly -> jpgOnly where projection returns empty list -> activeId becomes null
      const viewJpgPromise = useGalleryStore.getState().setViewMode("jpgOnly");
      viewJpgDeferred.resolve([]);
      await viewJpgPromise;

      cur = useGalleryStore.getState();
      expect(cur.activeId).toBeNull();
      expect(cur.selectedIds).toEqual([]);
      expect(cur.compareSecondId).toBeNull();

      // Re-seed shots and sort with activeId dropped from projected list -> falls back to next valid shot
      const s1 = makeShot({ id: "s1", flag: "pick" });
      const s2 = makeShot({ id: "s2", flag: "pick" });
      const s3 = makeShot({ id: "s3", flag: null });
      useGalleryStore.setState({
        shots: [s1, s2, s3],
        statusFilter: "picked",
        activeId: "s1",
        selectedIds: ["s1", "s3"],
        compareSecondId: "s2",
      });

      const sortPromise = useGalleryStore.getState().setSortBy("dateDesc");
      // Return list in new order without s1 -> activeId reconciles to visible s2, compareSecondId becomes null
      sortDeferred.resolve([s3, s2]);
      await sortPromise;

      cur = useGalleryStore.getState();
      expect(cur.sortBy).toBe("dateDesc");
      expect(cur.activeId).toBe("s2");
      expect(cur.selectedIds).toEqual(["s2"]);
      expect(cur.compareSecondId).toBeNull();
    });

    it("reconciles paired RAW+JPG demotions and removals in applyImmichAlbumRemovals", () => {
      const pairKeepRaw = makePairShot("IMG_1001", "immich://raw-1", "immich://jpg-1", {
        flag: "pick",
        rating: 4,
        rawSummary: { flag: "pick", rating: 4, colorLabel: "green", hasEdits: true },
        jpgSummary: { flag: "reject", rating: 1, colorLabel: "red", hasEdits: false },
      });
      const pairKeepJpg = makePairShot("IMG_1002", "immich://raw-2", "immich://jpg-2", {
        flag: "pick",
        rating: 5,
        rawSummary: { flag: "pick", rating: 5, colorLabel: "blue", hasEdits: true },
        jpgSummary: { flag: null, rating: 2, colorLabel: "yellow", hasEdits: false },
      });
      const singleShot = makeShot({
        id: "immich://single-3",
        stem: "IMG_1003",
        primaryPath: "immich://single-3",
        previewPath: "immich://single-3",
      });

      resetStores([pairKeepRaw, pairKeepJpg, singleShot], {
        sourceMode: "immich",
        folderPath: null,
        immichAlbumId: "alb-1",
        immichGeneration: allocImmichGen(),
        activeId: pairKeepRaw.id,
        selectedIds: [pairKeepRaw.id, pairKeepJpg.id],
        compareSecondId: pairKeepJpg.id,
      });

      // 1) Partial removal: JPG removed from pairKeepRaw, RAW removed from pairKeepJpg
      useGalleryStore
        .getState()
        .applyImmichAlbumRemovals(["immich://jpg-1", "immich://raw-2"]);

      let cur = useGalleryStore.getState();
      expect(cur.shots).toHaveLength(3);
      expect(cur.shots[0]).toMatchObject({
        id: "immich://raw-1",
        isPair: false,
        jpgFile: null,
        flag: "pick",
        rating: 4,
        colorLabel: "green",
      });
      expect(cur.shots[1]).toMatchObject({
        id: "immich://jpg-2",
        isPair: false,
        rawFile: null,
        flag: null,
        rating: 2,
        colorLabel: "yellow",
      });
      expect(cur.activeId).toBe("immich://raw-1");
      expect(cur.selectedIds).toEqual(["immich://raw-1", "immich://jpg-2"]);
      expect(cur.compareSecondId).toBe("immich://jpg-2");

      // 2) Removing active shot moves activeId to next valid shot
      useGalleryStore.getState().applyImmichAlbumRemovals(["immich://raw-1"]);
      cur = useGalleryStore.getState();
      expect(cur.shots.map((s) => s.id)).toEqual(["immich://jpg-2", "immich://single-3"]);
      expect(cur.activeId).toBe("immich://jpg-2");
      expect(cur.selectedIds).toEqual(["immich://jpg-2"]);
      expect(cur.compareSecondId).toBe("immich://single-3");

      // 3) Removing all remaining shots reconciles activeId to null
      useGalleryStore
        .getState()
        .applyImmichAlbumRemovals(["immich://jpg-2", "immich://single-3"]);
      cur = useGalleryStore.getState();
      expect(cur.shots).toEqual([]);
      expect(cur.activeId).toBeNull();
      expect(cur.selectedIds).toEqual([]);
      expect(cur.compareSecondId).toBeNull();
    });
  });

  describe("4. Modal focus & keyboard guards across all modals", () => {
    it("reports isAnyModalOpen and blocks global shortcuts across every modal and [data-modal-root]", () => {
      const s1 = makeShot({ id: "/photos/m/M1.ARW", stem: "M1", primaryPath: "/photos/m/M1.ARW" });
      const s2 = makeShot({ id: "/photos/m/M2.ARW", stem: "M2", primaryPath: "/photos/m/M2.ARW" });
      const series = makeSeries({ members: [s1.primaryPath, s2.primaryPath], confirmed: true });

      const modalCases: Array<{
        name: string;
        activate: () => void;
        hasDomModal: boolean;
      }> = [
        {
          name: "SettingsModal (showSettings)",
          activate: () => useGalleryStore.setState({ showSettings: true }),
          hasDomModal: false,
        },
        {
          name: "ShortcutHelp (showHelp)",
          activate: () => useGalleryStore.setState({ showHelp: true }),
          hasDomModal: false,
        },
        {
          name: "BatchExportModal (showBatch)",
          activate: () => useGalleryStore.setState({ showBatch: true }),
          hasDomModal: false,
        },
        {
          name: "ImmichBrowserModal (showImmichBrowser)",
          activate: () => useGalleryStore.setState({ showImmichBrowser: true }),
          hasDomModal: false,
        },
        {
          name: "DeleteConfirmModal (pendingDeleteShots)",
          activate: () => useGalleryStore.setState({ pendingDeleteShots: [s1] }),
          hasDomModal: false,
        },
        {
          name: "SetRejectConfirmModal (pendingSetReject)",
          activate: () => useSeriesStore.setState({ pendingSetReject: { shotId: s1.id, series } }),
          hasDomModal: false,
        },
        {
          name: "ShootingProfileModal (shootingProfileAsked === false)",
          activate: () =>
            useGalleryStore.setState({
              settings: { ...useGalleryStore.getState().settings, shootingProfileAsked: false },
            }),
          hasDomModal: false,
        },
        {
          name: "DOM [data-modal-root]",
          activate: () => {},
          hasDomModal: true,
        },
      ];

      for (const tc of modalCases) {
        resetStores([s1, s2]);
        tc.activate();

        expect(
          isAnyModalOpen(
            useGalleryStore.getState(),
            useSeriesStore.getState().pendingSetReject,
            tc.hasDomModal,
          ),
          tc.name,
        ).toBe(true);

        const onOpenFolder = vi.fn();
        const undoSpy = vi.spyOn(useGalleryStore.getState(), "undo");
        const redoSpy = vi.spyOn(useGalleryStore.getState(), "redo");
        const helpSpy = vi.spyOn(useGalleryStore.getState(), "setShowHelp");
        const flagSpy = vi.spyOn(useGalleryStore.getState(), "toggleFlagForActive");
        const deleteSpy = vi.spyOn(useGalleryStore.getState(), "requestDeleteForActive");
        const stepSpy = vi.spyOn(useGalleryStore.getState(), "stepActive");

        const keys = [
          makeKeyEvent("o", { ctrlKey: true }),
          makeKeyEvent("z", { ctrlKey: true }),
          makeKeyEvent("y", { ctrlKey: true }),
          makeKeyEvent("?"),
          makeKeyEvent("p"),
          makeKeyEvent(" "),
          makeKeyEvent("r"),
          makeKeyEvent("x"),
          makeKeyEvent("Delete"),
          makeKeyEvent("ArrowRight"),
        ];
        for (const { event } of keys) {
          handleGlobalKeyDown(event, onOpenFolder, tc.hasDomModal);
        }

        expect(onOpenFolder, tc.name).not.toHaveBeenCalled();
        expect(undoSpy, tc.name).not.toHaveBeenCalled();
        expect(redoSpy, tc.name).not.toHaveBeenCalled();
        expect(helpSpy, tc.name).not.toHaveBeenCalled();
        expect(flagSpy, tc.name).not.toHaveBeenCalled();
        expect(deleteSpy, tc.name).not.toHaveBeenCalled();
        expect(stepSpy, tc.name).not.toHaveBeenCalled();

        undoSpy.mockRestore();
        redoSpy.mockRestore();
        helpSpy.mockRestore();
        flagSpy.mockRestore();
        deleteSpy.mockRestore();
        stepSpy.mockRestore();
      }

      // Also verify default DOM querySelector("[data-modal-root]") path when hasDomModal is omitted
      resetStores([s1, s2]);
      const origDocument = globalThis.document;
      try {
        Object.defineProperty(globalThis, "document", {
          configurable: true,
          value: {
            querySelector: (selector: string) =>
              selector === "[data-modal-root]" ? ({ tagName: "DIV" } as unknown as Element) : null,
          },
        });
        const onOpenFolder = vi.fn();
        const flagSpy = vi.spyOn(useGalleryStore.getState(), "toggleFlagForActive");
        handleGlobalKeyDown(makeKeyEvent("o", { ctrlKey: true }).event, onOpenFolder);
        handleGlobalKeyDown(makeKeyEvent("p").event, onOpenFolder);
        expect(onOpenFolder).not.toHaveBeenCalled();
        expect(flagSpy).not.toHaveBeenCalled();
      } finally {
        if (origDocument === undefined) {
          delete (globalThis as { document?: Document }).document;
        } else {
          Object.defineProperty(globalThis, "document", {
            configurable: true,
            value: origDocument,
          });
        }
      }
    });

    it("does not hijack Space or Enter on <button> or role='button' for pick or series confirm", () => {
      const s1 = makeShot({ id: "/photos/b/B1.ARW", stem: "B1", primaryPath: "/photos/b/B1.ARW" });
      const s2 = makeShot({ id: "/photos/b/B2.ARW", stem: "B2", primaryPath: "/photos/b/B2.ARW" });
      const hdr = makeSeries({ members: [s1.primaryPath, s2.primaryPath], confirmed: false });
      resetStores([s1, s2]);
      useSeriesStore.setState({
        byId: { [hdr.id]: hdr },
        byPath: { [s1.primaryPath]: { seriesId: hdr.id, index: 0, isOutlier: false } },
      });

      const flagSpy = vi.spyOn(useGalleryStore.getState(), "toggleFlagForActive");
      const confirmSpy = vi.spyOn(useSeriesStore.getState(), "confirmSeries");
      const onOpenFolder = vi.fn();

      const interactiveCases = [
        makeKeyEvent(" ", { tagName: "BUTTON" }),
        makeKeyEvent("Enter", { tagName: "BUTTON" }),
        makeKeyEvent(" ", { tagName: "DIV", role: "button" }),
        makeKeyEvent("Enter", { tagName: "DIV", role: "button" }),
        makeKeyEvent(" ", { tagName: "SPAN", matchesClosest: true }),
        makeKeyEvent("Enter", { tagName: "SPAN", matchesClosest: true }),
      ];

      for (const { event, preventDefault } of interactiveCases) {
        handleGlobalKeyDown(event, onOpenFolder, false);
        expect(preventDefault).not.toHaveBeenCalled();
      }
      expect(flagSpy).not.toHaveBeenCalled();
      expect(confirmSpy).not.toHaveBeenCalled();

      // Plain non-interactive container still triggers pick on Space and series confirm on Enter
      const plainSpace = makeKeyEvent(" ", { tagName: "DIV" });
      handleGlobalKeyDown(plainSpace.event, onOpenFolder, false);
      expect(plainSpace.preventDefault).toHaveBeenCalled();
      expect(flagSpy).toHaveBeenCalledWith("pick");

      const plainEnter = makeKeyEvent("Enter", { tagName: "DIV" });
      handleGlobalKeyDown(plainEnter.event, onOpenFolder, false);
      expect(plainEnter.preventDefault).toHaveBeenCalled();
      expect(confirmSpy).toHaveBeenCalledWith("hdr", hdr.members);
    });

    it("lets Escape inside <input> close non-busy modals while leaving non-Escape keys untouched", () => {
      const s1 = makeShot({ id: "/photos/i/I1.ARW", stem: "I1", primaryPath: "/photos/i/I1.ARW" });
      const series = makeSeries({ members: [s1.primaryPath, "/photos/i/I2.ARW"], confirmed: true });
      const onOpenFolder = vi.fn();

      // Escape inside <input> closes each non-busy modal cleanly
      resetStores([s1], { showSettings: true });
      handleGlobalKeyDown(makeKeyEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, true);
      expect(useGalleryStore.getState().showSettings).toBe(false);

      resetStores([s1], { showHelp: true });
      handleGlobalKeyDown(makeKeyEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, true);
      expect(useGalleryStore.getState().showHelp).toBe(false);

      resetStores([s1], { showBatch: true });
      handleGlobalKeyDown(makeKeyEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, true);
      expect(useGalleryStore.getState().showBatch).toBe(false);

      resetStores([s1], { showImmichBrowser: true });
      handleGlobalKeyDown(makeKeyEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, true);
      expect(useGalleryStore.getState().showImmichBrowser).toBe(false);

      resetStores([s1], { pendingDeleteShots: [s1] });
      handleGlobalKeyDown(makeKeyEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, true);
      expect(useGalleryStore.getState().pendingDeleteShots).toEqual([]);

      resetStores([s1]);
      useSeriesStore.setState({ pendingSetReject: { shotId: s1.id, series } });
      handleGlobalKeyDown(makeKeyEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, true);
      expect(useSeriesStore.getState().pendingSetReject).toBeNull();

      // Escape inside <input> when no modal is open does NOT leak to zoomed/lightsOut/layout
      resetStores([s1], { zoomed: true, lightsOut: true, layout: "compare" });
      handleGlobalKeyDown(makeKeyEvent("Escape", { tagName: "INPUT" }).event, onOpenFolder, false);
      expect(useGalleryStore.getState().zoomed).toBe(true);
      expect(useGalleryStore.getState().lightsOut).toBe(true);
      expect(useGalleryStore.getState().layout).toBe("compare");

      // Non-Escape keys inside <input> (including Ctrl+Z) are left completely untouched
      resetStores([s1]);
      const undoSpy = vi.spyOn(useGalleryStore.getState(), "undo");
      const redoSpy = vi.spyOn(useGalleryStore.getState(), "redo");
      const flagSpy = vi.spyOn(useGalleryStore.getState(), "toggleFlagForActive");
      const deleteSpy = vi.spyOn(useGalleryStore.getState(), "requestDeleteForActive");

      const inputNonEsc = [
        makeKeyEvent("z", { ctrlKey: true, tagName: "INPUT" }),
        makeKeyEvent("y", { ctrlKey: true, tagName: "INPUT" }),
        makeKeyEvent("o", { ctrlKey: true, tagName: "INPUT" }),
        makeKeyEvent("p", { tagName: "INPUT" }),
        makeKeyEvent("Delete", { tagName: "INPUT" }),
      ];
      for (const { event, preventDefault } of inputNonEsc) {
        handleGlobalKeyDown(event, onOpenFolder, false);
        expect(preventDefault).not.toHaveBeenCalled();
      }
      expect(undoSpy).not.toHaveBeenCalled();
      expect(redoSpy).not.toHaveBeenCalled();
      expect(onOpenFolder).not.toHaveBeenCalled();
      expect(flagSpy).not.toHaveBeenCalled();
      expect(deleteSpy).not.toHaveBeenCalled();
    });
  });

  describe("5. Source switching (local -> immich -> local) fencing", () => {
    it("clears pending modals, fences series generation/acceptingEvents, and blocks stale metadata batches", async () => {
      const localA = makeShot({
        id: "/photos/trip1/L1.ARW",
        stem: "L1",
        primaryPath: "/photos/trip1/L1.ARW",
      });
      const localB = makeShot({
        id: "/photos/trip1/L2.ARW",
        stem: "L2",
        primaryPath: "/photos/trip1/L2.ARW",
      });
      const immich1 = makeShot({
        id: "immich://im-1",
        stem: "IM1",
        primaryPath: "immich://im-1",
        previewPath: "immich://im-1",
      });
      const immich2 = makeShot({
        id: "immich://im-2",
        stem: "IM2",
        primaryPath: "immich://im-2",
        previewPath: "immich://im-2",
      });
      const localNext = makeShot({
        id: "/photos/trip2/N1.ARW",
        stem: "N1",
        primaryPath: "/photos/trip2/N1.ARW",
      });

      const localSeries = makeSeries({
        id: "local-hdr",
        members: [localA.primaryPath, localB.primaryPath],
        confirmed: true,
      });
      const immichSeries = makeSeries({
        id: "immich-hdr",
        members: [immich1.primaryPath, immich2.primaryPath],
        confirmed: true,
      });

      resetStores([localA, localB], {
        folderPath: "/photos/trip1",
        sourceGeneration: allocSourceGen(),
        pendingDeleteShots: [localA],
        pendingDeleteResolvedPaths: [localA.primaryPath],
      });
      useSeriesStore.getState().applyUpdatedEvent({
        generation: 10,
        replaceAll: true,
        clusterPaths: localSeries.members,
        series: [localSeries],
        done: true,
      });
      useSeriesStore.getState().setPendingSetReject({ shotId: localA.id, series: localSeries });
      expect(useSeriesStore.getState().byId["local-hdr"]).toBeDefined();

      // Step 1: Switch local -> immich
      const immichGen = allocImmichGen();
      const immichSourceGen = allocSourceGen();
      const openImmichDef = createDeferred<OpenImmichResponse>();

      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "open_immich_source") return openImmichDef.promise;
        if (cmd === "analyze_series") return Promise.resolve(20);
        return Promise.resolve(undefined);
      });

      const immichPromise = useGalleryStore
        .getState()
        .openImmichSource({ kind: "album", albumId: "alb-trip", albumName: "Trip" });

      // Pending delete & pending set-reject are cleared immediately upon initiating source switch
      expect(useGalleryStore.getState().pendingDeleteShots).toEqual([]);
      expect(useSeriesStore.getState().pendingSetReject).toBeNull();

      openImmichDef.resolve({
        sourceLabel: "Trip",
        albumId: "alb-trip",
        shots: [immich1, immich2],
        generation: immichGen,
        sourceGeneration: immichSourceGen,
        totalMetadataTargets: 2,
      });
      await immichPromise;

      expect(useGalleryStore.getState().sourceMode).toBe("immich");
      expect(useGalleryStore.getState().folderPath).toBeNull();
      expect(useGalleryStore.getState().immichSyncingMetadata).toBe(true);
      expect(useSeriesStore.getState().blockedGeneration).toBeGreaterThanOrEqual(10);
      expect(useSeriesStore.getState().byId).toEqual({});

      // Stale local series event (gen 10) is blocked from polluting Immich session
      useSeriesStore.getState().applyUpdatedEvent({
        generation: 10,
        replaceAll: true,
        clusterPaths: localSeries.members,
        series: [localSeries],
        done: true,
      });
      expect(useSeriesStore.getState().byId).toEqual({});

      // Current Immich series (gen 20) & metadata batch apply cleanly
      useSeriesStore.getState().applyUpdatedEvent({
        generation: 20,
        replaceAll: true,
        clusterPaths: immichSeries.members,
        series: [immichSeries],
        done: true,
      });
      expect(useSeriesStore.getState().byId["immich-hdr"]).toBeDefined();

      useGalleryStore.getState().applyImmichMetadataBatch(
        immichGen,
        [
          {
            path: immich1.primaryPath,
            summary: { flag: "pick", rating: 5, colorLabel: "green", hasEdits: true },
          },
        ],
        true,
      );
      expect(useGalleryStore.getState().shots[0].flag).toBe("pick");
      expect(useGalleryStore.getState().immichSyncingMetadata).toBe(false);

      // Arm pending modals in Immich before switching immich -> local (with seriesEnabled: false so reset() runs)
      useGalleryStore.setState({
        pendingDeleteShots: [immich1],
        settings: { ...useGalleryStore.getState().settings, seriesEnabled: false },
      });
      useSeriesStore.getState().setPendingSetReject({ shotId: immich1.id, series: immichSeries });

      // Step 2: Switch immich -> local
      const openLocalDef = createDeferred<ScanFolderResponse>();
      const localNextGen = allocSourceGen();
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "scan_folder") return openLocalDef.promise;
        return Promise.resolve(undefined);
      });

      const localPromise = useGalleryStore.getState().openFolder("/photos/trip2");
      expect(useGalleryStore.getState().pendingDeleteShots).toEqual([]);
      expect(useSeriesStore.getState().pendingSetReject).toBeNull();

      openLocalDef.resolve({
        folderPath: "/photos/trip2",
        shots: [localNext],
        sourceGeneration: localNextGen,
      });
      await localPromise;

      expect(useGalleryStore.getState().sourceMode).toBe("local");
      expect(useGalleryStore.getState().folderPath).toBe("/photos/trip2");
      expect(useGalleryStore.getState().immichSource).toBeNull();
      expect(useSeriesStore.getState().acceptingEvents).toBe(false);
      expect(useSeriesStore.getState().blockedGeneration).toBeGreaterThanOrEqual(20);
      expect(useSeriesStore.getState().byId).toEqual({});

      // Stale Immich series update AND even higher-generation events are blocked while acceptingEvents === false
      useSeriesStore.getState().applyUpdatedEvent({
        generation: 20,
        replaceAll: true,
        clusterPaths: immichSeries.members,
        series: [immichSeries],
        done: true,
      });
      useSeriesStore.getState().applyUpdatedEvent({
        generation: 99,
        replaceAll: true,
        clusterPaths: immichSeries.members,
        series: [immichSeries],
        done: true,
      });
      expect(useSeriesStore.getState().byId).toEqual({});

      // Stale Immich metadata batch cannot pollute newly opened local folder
      useGalleryStore.getState().applyImmichMetadataBatch(
        immichGen,
        [
          {
            path: localNext.primaryPath,
            summary: { flag: "reject", rating: 1, colorLabel: "red", hasEdits: true },
          },
        ],
        true,
      );
      expect(useGalleryStore.getState().shots[0].flag).toBeNull();
      expect(useGalleryStore.getState().shots[0].rating).toBe(0);

      // Step 3: closeImmichSession also resets series acceptingEvents and blocks stale events
      const closedGen = allocImmichGen();
      useGalleryStore.setState({
        sourceMode: "immich",
        folderPath: null,
        immichGeneration: closedGen,
        shots: [immich1],
        pendingDeleteShots: [immich1],
      });
      useSeriesStore.setState({
        acceptingEvents: true,
        generation: 30,
        byId: { [immichSeries.id]: immichSeries },
        pendingSetReject: { shotId: immich1.id, series: immichSeries },
      });

      useGalleryStore.getState().closeImmichSession();
      expect(useGalleryStore.getState().pendingDeleteShots).toEqual([]);
      expect(useSeriesStore.getState().pendingSetReject).toBeNull();
      expect(useSeriesStore.getState().acceptingEvents).toBe(false);
      expect(useSeriesStore.getState().blockedGeneration).toBeGreaterThanOrEqual(30);

      useSeriesStore.getState().applyUpdatedEvent({
        generation: 31,
        replaceAll: true,
        clusterPaths: immichSeries.members,
        series: [immichSeries],
        done: true,
      });
      expect(useSeriesStore.getState().byId).toEqual({});
    });
  });

  describe("6. Static rendered component ARIA & structural contracts (renderToStaticMarkup)", () => {
    it("renders EmptyState with landmark aria-label and recent folders section aria-labelledby", () => {
      resetStores([], {
        folderPath: null,
        settings: baseSettings({
          recentFolders: [
            { path: "/photos/2026/iceland", lastStem: "DSC0100", lastOpenedMs: 1_700_000_000_000 },
            { path: "/photos/2026/alps", lastStem: null, lastOpenedMs: 1_699_000_000_000 },
          ],
        }),
      });

      const html = renderStaticWithLiveZustand(
        createElement(EmptyState, { isDragging: false, onOpenFolder: () => {} }),
      );

      expect(html).toContain('<main aria-label="RapidSelect"');
      expect(html).toContain('aria-labelledby="recent-folders-heading"');
      expect(html).toContain('id="recent-folders-heading"');
      expect(html).toContain('aria-label="/photos/2026/iceland"');
      expect(html).toContain('aria-label="/photos/2026/alps"');
      expect(html).toContain("DSC0100");
    });

    it("renders ShortcutHelp with accessible dialog ARIA attributes and data-modal-root", () => {
      resetStores();
      const html = renderStaticWithLiveZustand(createElement(ShortcutHelp));

      expect(html).toContain('data-modal-root=""');
      expect(html).toContain('role="dialog"');
      expect(html).toContain('aria-modal="true"');
      const labelledByMatch = html.match(/aria-labelledby="([^"]+)"/);
      expect(labelledByMatch).not.toBeNull();
      expect(html).toContain(`id="${labelledByMatch![1]}"`);
      expect(html).toContain('aria-label="Close"');
    });

    it("renders DeleteConfirmModal with alertdialog ARIA contract and ALL 15 full paths without truncation", () => {
      const fifteenShots: Shot[] = Array.from({ length: 15 }, (_, idx) => {
        const num = String(idx + 1).padStart(4, "0");
        if (idx === 0 || idx === 14) {
          return makePairShot(
            `IMG_${num}`,
            `/photos/session/sub/IMG_${num}.ARW`,
            `/photos/session/sub/IMG_${num}.JPG`,
          );
        }
        return makeShot({
          id: `/photos/session/sub/IMG_${num}.ARW`,
          stem: `IMG_${num}`,
          primaryPath: `/photos/session/sub/IMG_${num}.ARW`,
        });
      });

      resetStores(fifteenShots, {
        pendingDeleteShots: fifteenShots,
      });

      const html = renderStaticWithLiveZustand(createElement(DeleteConfirmModal));

      expect(html).toContain('data-modal-root=""');
      expect(html).toContain('role="alertdialog"');
      expect(html).toContain('aria-modal="true"');

      const labelledByMatch = html.match(/aria-labelledby="([^"]+)"/);
      const describedByMatch = html.match(/aria-describedby="([^"]+)"/);
      expect(labelledByMatch).not.toBeNull();
      expect(describedByMatch).not.toBeNull();
      expect(html).toContain(`id="${labelledByMatch![1]}"`);
      expect(html).toContain(`id="${describedByMatch![1]}"`);

      // Prove zero .slice(0, 12) truncation: all 15 full paths must appear
      for (const shot of fifteenShots) {
        const expectedLabel =
          shot.isPair && shot.rawFile && shot.jpgFile
            ? `${shot.rawFile.path} + ${shot.jpgFile.path}`
            : shot.primaryPath;
        expect(html).toContain(expectedLabel);
      }
      expect(html).not.toContain("… and 3 more");

      // Empty pendingDeleteShots renders nothing
      useGalleryStore.setState({ pendingDeleteShots: [] });
      expect(renderStaticWithLiveZustand(createElement(DeleteConfirmModal))).toBe("");
    });

    it("renders SetRejectConfirmModal with alertdialog ARIA contract and all member paths", () => {
      const members = [
        "/photos/hdr/DSC_0101.ARW",
        "/photos/hdr/DSC_0102.ARW",
        "/photos/hdr/DSC_0103.ARW",
        "/photos/hdr/DSC_0104.ARW",
      ];
      const confirmedHdr = makeSeries({
        id: "hdr-confirmed-1",
        kind: "hdr",
        confirmed: true,
        members,
      });

      resetStores([makeShot({ id: members[0], stem: "DSC_0101", primaryPath: members[0] })]);
      useSeriesStore.setState({
        pendingSetReject: { shotId: members[0], series: confirmedHdr },
      });

      const html = renderStaticWithLiveZustand(createElement(SetRejectConfirmModal));

      expect(html).toContain('data-modal-root=""');
      expect(html).toContain('role="alertdialog"');
      expect(html).toContain('aria-modal="true"');

      const labelledByMatch = html.match(/aria-labelledby="([^"]+)"/);
      const describedByMatch = html.match(/aria-describedby="([^"]+)"/);
      expect(labelledByMatch).not.toBeNull();
      expect(describedByMatch).not.toBeNull();
      expect(html).toContain(`id="${labelledByMatch![1]}"`);
      expect(html).toContain(`id="${describedByMatch![1]}"`);

      for (const memberPath of members) {
        expect(html).toContain(memberPath);
      }

      // Null pendingSetReject renders nothing
      useSeriesStore.setState({ pendingSetReject: null });
      expect(renderStaticWithLiveZustand(createElement(SetRejectConfirmModal))).toBe("");
    });

    it("renders TopBar with flex-wrap, aria-label, aria-pressed, and no overflow-x-auto clipping", () => {
      const s1 = makeShot({ id: "s1", flag: "pick" });
      const s2 = makeShot({ id: "s2", flag: "reject" });
      const s3 = makeShot({ id: "s3", flag: null });

      resetStores([s1, s2, s3], {
        initialized: true,
        sourceMode: "local",
        folderPath: "/photos/iceland-trip",
        statusFilter: "all",
        layout: "loupe",
      });

      const localHtml = renderStaticWithLiveZustand(
        createElement(TopBar, { onOpenFolder: () => {} }),
      );

      expect(localHtml).toMatch(/<header[^>]*flex-wrap/);
      expect(localHtml).toContain('aria-label="');
      expect(localHtml).toContain('aria-pressed="true"');
      expect(localHtml).toContain('aria-pressed="false"');
      expect(localHtml).toContain('role="group"');
      expect(localHtml).toContain("3/3");
      expect(localHtml).not.toContain("overflow-x-auto");

      // Also verify Immich source TopBar rendering & aria-busy contract
      resetStores([s1, s2], {
        initialized: true,
        sourceMode: "immich",
        folderPath: null,
        immichSourceLabel: "Iceland Album",
        immichSyncingMetadata: true,
        layout: "compare",
      });
      const immichHtml = renderStaticWithLiveZustand(
        createElement(TopBar, { onOpenFolder: () => {} }),
      );
      expect(immichHtml).toMatch(/<header[^>]*flex-wrap/);
      expect(immichHtml).toContain("Iceland Album");
      expect(immichHtml).toContain('aria-busy="true"');
      expect(immichHtml).toContain('aria-pressed="true"');
      expect(immichHtml).not.toContain("overflow-x-auto");
    });
  });
});
