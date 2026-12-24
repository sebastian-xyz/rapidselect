import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { AppSettings, SeriesDto, Shot } from "../types/gallery";
import type { ScanFolderResponse } from "./types";
import { useGalleryStore } from "./useGalleryStore";
import { useSeriesStore } from "./useSeriesStore";
import { getVisibleFromState } from "./galleryHelpers";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeShot(overrides: Partial<Shot> & { id: string }): Shot {
  return {
    stem: overrides.id,
    displayName: `${overrides.id}.ARW`,
    primaryPath: `/photos/${overrides.id}.ARW`,
    previewPath: `/photos/${overrides.id}.JPG`,
    rawFile: {
      path: `/photos/${overrides.id}.ARW`,
      fileName: `${overrides.id}.ARW`,
      stem: overrides.id,
      ext: "ARW",
      kind: "raw",
      sizeBytes: 25_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    jpgFile: null,
    isPair: false,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 1_700_000_000_000,
    sizeBytes: 25_000_000,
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

function resetStore(shots: Shot[], extra: Partial<ReturnType<typeof useGalleryStore.getState>> = {}) {
  useSeriesStore.getState().reset();
  useGalleryStore.setState({
    initialized: true,
    sourceMode: "local",
    folderPath: "/photos",
    immichSource: null,
    immichSourceLabel: null,
    immichAlbumId: null,
    immichGeneration: 0,
    sourceGeneration: 1,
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
    activeId: shots[0]?.id ?? null,
    selectedIds: shots[0] ? [shots[0].id] : [],
    compareSecondId: shots[1]?.id ?? null,
    pendingDeleteShots: [],
    pendingDeleteExtraMembers: [],
    pendingDeleteResolvedPaths: [],
    pendingDeleteGeneration: null,
    pendingDeleteOpId: null,
    undoStack: [],
    redoStack: [],
    settings: baseSettings(),
    ...extra,
  });
}

function assertCompareInvariant() {
  const state = useGalleryStore.getState();
  const visible = getVisibleFromState(state);
  if (visible.length <= 1 || !state.activeId) {
    expect(state.compareSecondId).toBeNull();
  } else if (state.compareSecondId !== null) {
    expect(state.compareSecondId).not.toBe(state.activeId);
    expect(visible.some((s) => s.id === state.compareSecondId)).toBe(true);
  }
}

describe("WP-02 store invariants (RS-019, RS-020, RS-021, RS-022, RS-025, RS-026)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockedInvoke.mockReset();
    mockedInvoke.mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("sets initialized=true in init() on success and on failure while preserving error", async () => {
    useGalleryStore.setState({ initialized: false, error: null });

    mockedInvoke.mockImplementation(async (cmd) => {
      if (cmd === "get_settings") return baseSettings({ theme: "light", defaultViewMode: "rawOnly" });
      if (cmd === "check_rapidraw") return { available: false, command: null };
      if (cmd === "get_immich_status") {
        return { configured: false, serverUrl: null, hasApiKey: false, allowInvalidCerts: false };
      }
      if (cmd === "get_initial_folder") return null;
      return undefined;
    });

    await useGalleryStore.getState().init();
    expect(useGalleryStore.getState().initialized).toBe(true);
    expect(useGalleryStore.getState().viewMode).toBe("rawOnly");
    expect(useGalleryStore.getState().error).toBeNull();

    // Even when init() fails, initialized must still become true with error visible
    useGalleryStore.setState({ initialized: false, error: null });
    mockedInvoke.mockRejectedValueOnce(new Error("settings corrupt"));
    await useGalleryStore.getState().init();
    expect(useGalleryStore.getState().initialized).toBe(true);
    expect(useGalleryStore.getState().error).toContain("settings corrupt");
  });

  describe("RS-019: silent refresh vs explicit open", () => {
    it("never supersedes an in-flight explicit openFolder and discards stale refresh results", async () => {
      const a1 = makeShot({ id: "a1", primaryPath: "/a/a1.ARW" });
      const b1 = makeShot({ id: "b1", primaryPath: "/b/b1.ARW" });
      resetStore([a1], { folderPath: "/a", sourceGeneration: 1 });

      const refreshDeferred = deferred<{ folderPath: string; shots: Shot[]; sourceGeneration: number }>();
      const openBDeferred = deferred<{ folderPath: string; shots: Shot[]; sourceGeneration: number }>();

      mockedInvoke.mockImplementation((cmd, args: unknown) => {
        if (cmd === "scan_folder") {
          const payload = args as { folderPath: string; isSilentRefresh?: boolean };
          if (payload.isSilentRefresh) return refreshDeferred.promise;
          if (payload.folderPath === "/b") return openBDeferred.promise;
        }
        return Promise.resolve(undefined);
      });

      // Start silent refresh on /a
      const refreshPromise = useGalleryStore.getState().refreshFolderSilently("/a");
      expect(useGalleryStore.getState().loading).toBe(false);

      // Start explicit openFolder(/b) while refresh is still in flight
      const openBPromise = useGalleryStore.getState().openFolder("/b");
      expect(useGalleryStore.getState().loading).toBe(true);

      // A second debounced silent refresh while loading=true must skip completely
      await useGalleryStore.getState().refreshFolderSilently("/a");
      const scanCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "scan_folder");
      expect(scanCalls).toHaveLength(2);
      expect(scanCalls[0][1]).toMatchObject({ folderPath: "/a", isSilentRefresh: true, clearCache: false });

      // Stale silent refresh for /a finishes BEFORE /b finishes -> must NOT clear loading or overwrite state
      refreshDeferred.resolve({
        folderPath: "/a",
        shots: [a1, makeShot({ id: "a2", primaryPath: "/a/a2.ARW" })],
        sourceGeneration: 2,
      });
      await refreshPromise;
      expect(useGalleryStore.getState().loading).toBe(true);
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["a1"]);

      // Explicit openFolder(/b) resolves and commits cleanly
      openBDeferred.resolve({ folderPath: "/b", shots: [b1], sourceGeneration: 3 });
      await openBPromise;
      expect(useGalleryStore.getState().loading).toBe(false);
      expect(useGalleryStore.getState().folderPath).toBe("/b");
      expect(useGalleryStore.getState().sourceGeneration).toBe(3);
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["b1"]);
    });

    it("preserves LIVE activeId when user navigates during silent refresh", async () => {
      const s1 = makeShot({ id: "s1" });
      const s2 = makeShot({ id: "s2" });
      const s3 = makeShot({ id: "s3" });
      resetStore([s1, s2, s3], { activeId: "s1", selectedIds: ["s1"], sourceGeneration: 5 });

      const refreshDeferred = deferred<{ folderPath: string; shots: Shot[]; sourceGeneration: number }>();
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "scan_folder") return refreshDeferred.promise;
        return Promise.resolve(undefined);
      });

      const refreshPromise = useGalleryStore.getState().refreshFolderSilently("/photos");

      // User navigates forward while silent refresh is in flight
      useGalleryStore.getState().stepActive(1);
      useGalleryStore.getState().stepActive(1);
      expect(useGalleryStore.getState().activeId).toBe("s3");

      // Silent refresh returns with a new 4th shot added
      const s4 = makeShot({ id: "s4" });
      refreshDeferred.resolve({
        folderPath: "/photos",
        shots: [s1, s2, s3, s4],
        sourceGeneration: 6,
      });
      await refreshPromise;

      // Must keep LIVE activeId ("s3"), NOT jump back to pre-await "s1"
      expect(useGalleryStore.getState().activeId).toBe("s3");
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["s1", "s2", "s3", "s4"]);
      expect(useGalleryStore.getState().sourceGeneration).toBe(6);
    });
  });

  describe("RS-020: sequenced view/sort projections", () => {
    it("discards stale out-of-order project_shots responses and rolls back on failure when latest", async () => {
      const s1 = makeShot({ id: "s1" });
      const rawOnlyShot = makeShot({ id: "raw1" });
      const jpgOnlyShot = makeShot({ id: "jpg1" });
      resetStore([s1], { viewMode: "smartPair", sortBy: "nameAsc", sourceGeneration: 2 });

      const p1 = deferred<Shot[]>();
      const p2 = deferred<Shot[]>();
      let call = 0;
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "project_shots") {
          call += 1;
          return call === 1 ? p1.promise : p2.promise;
        }
        return Promise.resolve(undefined);
      });

      const req1 = useGalleryStore.getState().setViewMode("rawOnly");
      const req2 = useGalleryStore.getState().setViewMode("jpgOnly");

      // Second request resolves first
      p2.resolve([jpgOnlyShot]);
      await req2;
      expect(useGalleryStore.getState().viewMode).toBe("jpgOnly");
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["jpg1"]);

      // Slower first request resolves later -> MUST be discarded
      p1.resolve([rawOnlyShot]);
      await req1;
      expect(useGalleryStore.getState().viewMode).toBe("jpgOnly");
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["jpg1"]);

      // Failed projection rolls back viewMode when it is still the latest request
      mockedInvoke.mockRejectedValueOnce(new Error("projection failed"));
      await useGalleryStore.getState().setViewMode("allSeparate");
      expect(useGalleryStore.getState().viewMode).toBe("jpgOnly");
      expect(useGalleryStore.getState().error).toContain("projection failed");

      // Failed sortBy rolls back sortBy when it is still the latest request
      mockedInvoke.mockRejectedValueOnce(new Error("sort failed"));
      await useGalleryStore.getState().setSortBy("dateDesc");
      expect(useGalleryStore.getState().sortBy).toBe("nameAsc");
      expect(useGalleryStore.getState().error).toContain("sort failed");
    });

    it("re-projects when viewMode or sortBy changes while openFolder or openImmichSource is in flight", async () => {
      const pairedShots = [makeShot({ id: "pair1" })];
      const rawOnlyShots = [makeShot({ id: "raw_only_1" })];
      resetStore([], { folderPath: null, viewMode: "smartPair", sortBy: "nameAsc" });

      const scanDef = deferred<{ folderPath: string; shots: Shot[]; sourceGeneration: number }>();
      mockedInvoke.mockImplementation((cmd, args: unknown) => {
        if (cmd === "scan_folder") return scanDef.promise;
        if (cmd === "project_shots") {
          const a = args as { viewMode: string; sortBy: string; expectedSourceGeneration?: number };
          expect(a).toEqual({
            viewMode: "rawOnly",
            sortBy: "dateDesc",
            expectedSourceGeneration: 10,
          });
          return Promise.resolve(rawOnlyShots);
        }
        return Promise.resolve(undefined);
      });

      const openPromise = useGalleryStore.getState().openFolder("/shoot");
      // User changes viewMode & sortBy while scan_folder is still in flight
      await useGalleryStore.getState().setViewMode("rawOnly");
      await useGalleryStore.getState().setSortBy("dateDesc");

      scanDef.resolve({ folderPath: "/shoot", shots: pairedShots, sourceGeneration: 10 });
      await openPromise;

      expect(useGalleryStore.getState().viewMode).toBe("rawOnly");
      expect(useGalleryStore.getState().sortBy).toBe("dateDesc");
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["raw_only_1"]);

      // Same behavior for openImmichSource
      const immichInitial = [makeShot({ id: "im1", primaryPath: "immich://1" })];
      const immichReprojected = [makeShot({ id: "im_reproj", primaryPath: "immich://2" })];
      const immichDef = deferred<{
        sourceLabel: string;
        albumId: string | null;
        shots: Shot[];
        generation: number;
        sourceGeneration: number;
        totalMetadataTargets: number;
      }>();

      mockedInvoke.mockImplementation((cmd, args: unknown) => {
        if (cmd === "open_immich_source") return immichDef.promise;
        if (cmd === "project_shots") {
          const a = args as { viewMode: string; sortBy: string; expectedSourceGeneration?: number };
          expect(a).toEqual({
            viewMode: "jpgOnly",
            sortBy: "dateDesc",
            expectedSourceGeneration: 11,
          });
          return Promise.resolve(immichReprojected);
        }
        return Promise.resolve(undefined);
      });

      const immichPromise = useGalleryStore
        .getState()
        .openImmichSource({ kind: "album", albumId: "alb-1", albumName: "Trip" });
      await useGalleryStore.getState().setViewMode("jpgOnly");

      immichDef.resolve({
        sourceLabel: "Trip",
        albumId: "alb-1",
        shots: immichInitial,
        generation: 1,
        sourceGeneration: 11,
        totalMetadataTargets: 0,
      });
      await immichPromise;

      expect(useGalleryStore.getState().sourceMode).toBe("immich");
      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["im_reproj"]);
    });
  });

  describe("RS-021 & RS-025: seriesFilter & pendingSetReject resets", () => {
    it("resets seriesFilter and pendingSetReject on openFolder, openImmichSource, and closeImmichSession", async () => {
      const dummySeries: SeriesDto = {
        id: "ser-1",
        kind: "hdr",
        confidence: 0.95,
        members: ["/photos/s1.ARW", "/photos/s2.ARW"],
        outliers: [],
        tooLong: false,
        confirmed: true,
        orphaned: false,
        nextBoundary: null,
        evOffsets: {},
        sharpestMember: null,
      };
      resetStore([makeShot({ id: "s1" })], { seriesFilter: "hdr" });
      useSeriesStore.getState().setPendingSetReject({ series: dummySeries, shotId: "s1" });

      mockedInvoke.mockImplementation(async (cmd) => {
        if (cmd === "scan_folder") {
          return { folderPath: "/next", shots: [makeShot({ id: "n1" })], sourceGeneration: 2 };
        }
        if (cmd === "open_immich_source") {
          return {
            sourceLabel: "Album",
            albumId: "a1",
            shots: [makeShot({ id: "im1", primaryPath: "immich://1" })],
            generation: 1,
            sourceGeneration: 3,
            totalMetadataTargets: 0,
          };
        }
        return undefined;
      });

      await useGalleryStore.getState().openFolder("/next");
      expect(useGalleryStore.getState().seriesFilter).toBe("all");
      expect(useSeriesStore.getState().pendingSetReject).toBeNull();

      useGalleryStore.setState({ seriesFilter: "panorama" });
      useSeriesStore.getState().setPendingSetReject({ series: dummySeries, shotId: "n1" });
      await useGalleryStore
        .getState()
        .openImmichSource({ kind: "album", albumId: "a1", albumName: "Album" });
      expect(useGalleryStore.getState().seriesFilter).toBe("all");
      expect(useSeriesStore.getState().pendingSetReject).toBeNull();

      useGalleryStore.setState({ seriesFilter: "focusStack" });
      useSeriesStore.getState().setPendingSetReject({ series: dummySeries, shotId: "im1" });
      useGalleryStore.getState().closeImmichSession();
      expect(useGalleryStore.getState().seriesFilter).toBe("all");
      expect(useSeriesStore.getState().pendingSetReject).toBeNull();
    });

    it("resets seriesFilter and reconciles selection when saveSettings disables seriesEnabled", async () => {
      const s1 = makeShot({ id: "s1" });
      const s2 = makeShot({ id: "s2" });
      // No series in useSeriesStore -> seriesFilter="hdr" yields 0 visible shots and activeId=null
      resetStore([s1, s2], {
        seriesFilter: "hdr",
        activeId: null,
        selectedIds: [],
        compareSecondId: null,
      });
      expect(getVisibleFromState(useGalleryStore.getState())).toHaveLength(0);

      mockedInvoke.mockImplementation(async (cmd, args: unknown) => {
        if (cmd === "update_settings") {
          return (args as { settings: AppSettings }).settings;
        }
        if (cmd === "check_rapidraw") {
          return { available: false, command: null };
        }
        return undefined;
      });

      const ok = await useGalleryStore.getState().saveSettings({ seriesEnabled: false });
      expect(ok).toBe(true);
      expect(useGalleryStore.getState().seriesFilter).toBe("all");
      expect(useGalleryStore.getState().activeId).toBe("s1");
      expect(useGalleryStore.getState().selectedIds).toEqual(["s1"]);
      expect(useGalleryStore.getState().compareSecondId).toBe("s2");
    });
  });

  describe("RS-022: transactional & serialized saveSettings", () => {
    it("serializes overlapping saveSettings calls against LIVE state and returns false on failure without toast", async () => {
      resetStore([makeShot({ id: "s1" })], {
        settings: baseSettings({ autoAdvance: false, theme: "dark", includeSubfolders: false }),
      });

      const firstSave = deferred<AppSettings>();
      const seenPayloads: AppSettings[] = [];
      let callCount = 0;

      mockedInvoke.mockImplementation((cmd, args: unknown) => {
        if (cmd === "update_settings") {
          callCount += 1;
          const payload = (args as { settings: AppSettings }).settings;
          seenPayloads.push(payload);
          if (callCount === 1) return firstSave.promise;
          return Promise.resolve(payload);
        }
        if (cmd === "check_rapidraw") {
          return Promise.resolve({ available: false, command: null });
        }
        return Promise.resolve(undefined);
      });

      // Fire two overlapping patches before the first finishes
      const p1 = useGalleryStore.getState().saveSettings({ autoAdvance: true });
      const p2 = useGalleryStore.getState().saveSettings({ theme: "light" });

      // Flush microtask queue so the first queued save begins executing
      await Promise.resolve();

      // Second save must NOT even invoke until the first settles
      expect(seenPayloads).toHaveLength(1);
      expect(seenPayloads[0].autoAdvance).toBe(true);
      expect(seenPayloads[0].theme).toBe("dark");

      firstSave.resolve(seenPayloads[0]);
      const [ok1, ok2] = await Promise.all([p1, p2]);
      expect(ok1).toBe(true);
      expect(ok2).toBe(true);
      expect(seenPayloads).toHaveLength(2);
      // Second save merged into LIVE state (includes autoAdvance: true from first save!)
      expect(seenPayloads[1].autoAdvance).toBe(true);
      expect(seenPayloads[1].theme).toBe("light");
      expect(useGalleryStore.getState().settings.autoAdvance).toBe(true);
      expect(useGalleryStore.getState().settings.theme).toBe("light");

      // Failed update_settings returns false, keeps prior settings, and toggleSubfolders emits NO toast
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "update_settings") return Promise.reject(new Error("disk readonly"));
        return Promise.resolve(undefined);
      });
      useGalleryStore.setState({ toast: null, error: null });
      await useGalleryStore.getState().toggleSubfolders();
      expect(useGalleryStore.getState().settings.includeSubfolders).toBe(false);
      expect(useGalleryStore.getState().error).toContain("disk readonly");
      expect(useGalleryStore.getState().toast).toBeNull();
    });

    it("sequences refreshImmichStatus and waits for in-flight init() before merging saveSettings", async () => {
      // 1. Out-of-order refreshImmichStatus: slow stale response must not overwrite newer cleared status
      const slowStatus = deferred<{
        serverUrl: string;
        allowInvalidCerts: boolean;
        hasApiKey: boolean;
        apiKeyPreview: string | null;
        configured: boolean;
      }>();
      const fastStatus = deferred<{
        serverUrl: string;
        allowInvalidCerts: boolean;
        hasApiKey: boolean;
        apiKeyPreview: string | null;
        configured: boolean;
      }>();
      let statusCall = 0;
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "get_immich_status") {
          statusCall += 1;
          return statusCall === 1 ? slowStatus.promise : fastStatus.promise;
        }
        return Promise.resolve(undefined);
      });

      const r1 = useGalleryStore.getState().refreshImmichStatus();
      const r2 = useGalleryStore.getState().refreshImmichStatus();
      fastStatus.resolve({
        serverUrl: "",
        allowInvalidCerts: false,
        hasApiKey: false,
        apiKeyPreview: null,
        configured: false,
      });
      await r2;
      expect(useGalleryStore.getState().immichStatus?.configured).toBe(false);

      slowStatus.resolve({
        serverUrl: "https://old.example",
        allowInvalidCerts: false,
        hasApiKey: true,
        apiKeyPreview: "old…1234",
        configured: true,
      });
      await r1;
      expect(useGalleryStore.getState().immichStatus?.configured).toBe(false);

      // 2. saveSettings triggered while init() is still in flight awaits init() and merges into loaded settings
      const initSettingsGate = deferred<AppSettings>();
      const savedPayloads: AppSettings[] = [];
      useGalleryStore.setState({ initialized: false });
      mockedInvoke.mockImplementation((cmd, args) => {
        if (cmd === "get_settings") return initSettingsGate.promise;
        if (cmd === "check_rapidraw") return Promise.resolve({ found: false, label: "", command: "", argsPrefix: [] });
        if (cmd === "get_immich_status") {
          return Promise.resolve({
            serverUrl: "",
            allowInvalidCerts: false,
            hasApiKey: false,
            apiKeyPreview: null,
            configured: false,
          });
        }
        if (cmd === "get_initial_folder") return Promise.resolve(null);
        if (cmd === "update_settings") {
          const s = (args as { settings: AppSettings }).settings;
          savedPayloads.push(s);
          return Promise.resolve(s);
        }
        return Promise.resolve(undefined);
      });

      const initRun = useGalleryStore.getState().init();
      const earlyPatch = useGalleryStore.getState().saveSettings({ includeSubfolders: true });
      await Promise.resolve();
      // Must NOT persist defaults before init() completes!
      expect(savedPayloads).toHaveLength(0);

      initSettingsGate.resolve({
        ...useGalleryStore.getState().settings,
        theme: "light",
        rapidrawCommand: "/opt/rapidraw",
        includeSubfolders: false,
      });
      const [, ok] = await Promise.all([initRun, earlyPatch]);
      expect(ok).toBe(true);
      expect(savedPayloads).toHaveLength(1);
      expect(savedPayloads[0].theme).toBe("light");
      expect(savedPayloads[0].rapidrawCommand).toBe("/opt/rapidraw");
      expect(savedPayloads[0].includeSubfolders).toBe(true);
    });
  });

  describe("RS-019/RS-020 review hardening: committed rollback & mid-refresh mode switch", () => {
    it("rolls back rapid overlapping setViewMode/setSortBy failures and failed mid-scan opens to committed mode", async () => {
      resetStore([makeShot({ id: "pair::s1" })], {
        viewMode: "smartPair",
        sortBy: "nameAsc",
        sourceGeneration: 3,
      });

      const firstProj = deferred<Shot[]>();
      const secondProj = deferred<Shot[]>();
      let call = 0;
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "project_shots") {
          call += 1;
          return call === 1 ? firstProj.promise : secondProj.promise;
        }
        return Promise.resolve(undefined);
      });

      // Rapid smartPair -> rawOnly -> jpgOnly where #2 fails: must roll back to committed "smartPair", NOT uncommitted "rawOnly"!
      const p1 = useGalleryStore.getState().setViewMode("rawOnly");
      const p2 = useGalleryStore.getState().setViewMode("jpgOnly");
      secondProj.reject(new Error("projection failed"));
      firstProj.resolve([makeShot({ id: "raw::s1" })]);
      await Promise.all([p1, p2]);
      expect(useGalleryStore.getState().viewMode).toBe("smartPair");

      // Cross-field overlap: setViewMode("rawOnly") + failing setSortBy("dateDesc") rolls back BOTH to committed smartPair/nameAsc
      const pMode = deferred<Shot[]>();
      const pSort = deferred<Shot[]>();
      call = 0;
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "project_shots") {
          call += 1;
          return call === 1 ? pMode.promise : pSort.promise;
        }
        return Promise.resolve(undefined);
      });
      const m = useGalleryStore.getState().setViewMode("rawOnly");
      const s = useGalleryStore.getState().setSortBy("dateDesc");
      pSort.reject(new Error("sort failed"));
      pMode.resolve([makeShot({ id: "raw::s1" })]);
      await Promise.all([m, s]);
      expect(useGalleryStore.getState().viewMode).toBe("smartPair");
      expect(useGalleryStore.getState().sortBy).toBe("nameAsc");

      // Mid-scan viewMode change followed by failed openFolder restores committed viewMode
      const failingOpen = deferred<ScanFolderResponse>();
      mockedInvoke.mockImplementation((cmd) => {
        if (cmd === "scan_folder") return failingOpen.promise;
        return Promise.resolve(undefined);
      });
      const openP = useGalleryStore.getState().openFolder("/photos/unreadable");
      await useGalleryStore.getState().setViewMode("rawOnly");
      expect(useGalleryStore.getState().viewMode).toBe("rawOnly");
      failingOpen.reject(new Error("permission denied"));
      await openP;
      expect(useGalleryStore.getState().loading).toBe(false);
      expect(useGalleryStore.getState().viewMode).toBe("smartPair");
    });

    it("re-projects mid-refresh viewMode changes before committing shots so live activeId is preserved", async () => {
      const pair1 = makeShot({ id: "pair::s1", stem: "s1" });
      const raw1 = makeShot({ id: "raw::s1", stem: "s1" });
      const raw2 = makeShot({ id: "raw::s2", stem: "s2" });
      resetStore([pair1], {
        folderPath: "/photos/album",
        viewMode: "smartPair",
        sourceGeneration: 5,
      });

      const refreshGate = deferred<ScanFolderResponse>();
      mockedInvoke.mockImplementation((cmd, args) => {
        if (cmd === "scan_folder") return refreshGate.promise;
        if (cmd === "project_shots") {
          const a = args as { viewMode: string };
          if (a.viewMode === "rawOnly") {
            return Promise.resolve([raw1, raw2]);
          }
        }
        return Promise.resolve(undefined);
      });

      const refreshP = useGalleryStore.getState().refreshFolderSilently("/photos/album");
      // User switches to rawOnly and navigates to raw2 while silent refresh is in flight
      await useGalleryStore.getState().setViewMode("rawOnly");
      useGalleryStore.setState({ activeId: "raw::s2", selectedIds: ["raw::s2"] });

      // Silent refresh returns stale smartPair shots; must re-project to rawOnly BEFORE committing so raw::s2 stays active!
      refreshGate.resolve({
        folderPath: "/photos/album",
        shots: [pair1],
        sourceGeneration: 6,
      });
      await refreshP;

      expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["raw::s1", "raw::s2"]);
      expect(useGalleryStore.getState().activeId).toBe("raw::s2");
      expect(useGalleryStore.getState().sourceGeneration).toBe(6);
    });
  });

  describe("RS-026: compareSecondId invariant", () => {
    it("enforces compareSecondId !== activeId and membership in visible across all navigation and filter actions", () => {
      const s1 = makeShot({ id: "s1", flag: "pick" });
      const s2 = makeShot({ id: "s2", flag: null });
      const s3 = makeShot({ id: "s3", flag: "pick" });
      resetStore([s1, s2, s3], { activeId: "s1", compareSecondId: "s2", layout: "compare" });

      // setCompareSecondId rejects collision with activeId or non-visible IDs
      useGalleryStore.getState().setCompareSecondId("s1");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBe("s2");

      useGalleryStore.getState().setCompareSecondId("does-not-exist");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBe("s2");

      // Stepping active onto compareSecondId ("s2") automatically moves compareSecondId away
      useGalleryStore.getState().stepActive(1);
      expect(useGalleryStore.getState().activeId).toBe("s2");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBe("s3");

      // setActiveId onto compareSecondId ("s3") automatically moves compareSecondId away
      useGalleryStore.getState().setActiveId("s3");
      expect(useGalleryStore.getState().activeId).toBe("s3");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBe("s1");

      // stepPicked onto compareSecondId ("s1") moves compareSecondId away
      useGalleryStore.getState().stepPicked(-1);
      expect(useGalleryStore.getState().activeId).toBe("s1");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBe("s2");

      // applyFilterPatch hides s2 (statusFilter="picked" leaves [s1, s3]) -> compareSecondId becomes s3
      useGalleryStore.getState().setStatusFilter("picked");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBe("s3");

      // Narrowing to <=1 visible shot sets compareSecondId to null
      useGalleryStore.setState({
        shots: [makeShot({ id: "s1", flag: "pick", rating: 5 }), s2, s3],
      });
      useGalleryStore.getState().setMinRating(5);
      expect(getVisibleFromState(useGalleryStore.getState())).toHaveLength(1);
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBeNull();

      // setLayout("compare") with <=1 visible shot keeps compareSecondId null
      useGalleryStore.getState().setLayout("compare");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBeNull();

      // stepSeriesUnit maintains invariant when jumping onto compareSecondId
      resetStore([s1, s2, s3], { activeId: "s1", compareSecondId: "s2", layout: "compare" });
      useGalleryStore.getState().stepSeriesUnit(1);
      expect(useGalleryStore.getState().activeId).toBe("s2");
      assertCompareInvariant();
      expect(useGalleryStore.getState().compareSecondId).toBe("s3");
    });
  });
});
