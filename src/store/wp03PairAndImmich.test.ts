import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { Shot, SidecarSummary } from "../types/gallery";
import { mergePairSummaries, targetPathsForMutation } from "./galleryHelpers";
import { useGalleryStore } from "./useGalleryStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);

function makePairedShot(overrides: Partial<Shot> = {}): Shot {
  const rawPath = overrides.primaryPath ?? "/photos/DSC0001.ARW";
  const jpgPath = overrides.jpgFile?.path ?? "/photos/DSC0001.JPG";
  return {
    id: overrides.id ?? `pair::${rawPath}`,
    stem: "DSC0001",
    displayName: "DSC0001.ARW",
    primaryPath: rawPath,
    previewPath: jpgPath,
    rawFile: {
      path: rawPath,
      fileName: "DSC0001.ARW",
      stem: "DSC0001",
      ext: "ARW",
      kind: "raw",
      sizeBytes: 32_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    jpgFile: {
      path: jpgPath,
      fileName: "DSC0001.JPG",
      stem: "DSC0001",
      ext: "JPG",
      kind: "standard",
      sizeBytes: 5_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    isPair: true,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 1_700_000_000_000,
    sizeBytes: 37_000_000,
    ...overrides,
  };
}

function resetStore(shots: Shot[]) {
  useGalleryStore.setState({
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
    statusFilter: "all",
    minRating: 0,
    colorFilter: null,
    editedOnly: false,
    seriesFilter: "all",
    layout: "loupe",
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
    settings: {
      ...useGalleryStore.getState().settings,
      autoAdvance: false,
      syncJpgSidecar: false,
      confirmDelete: true,
      seriesEnabled: false,
      language: "en",
    },
  });
}

describe("WP-03: pair metadata (RS-027), companion sync (RS-028), Immich buffering & errors (RS-029), scan warnings", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockedInvoke.mockReset();
    mockedInvoke.mockResolvedValue(undefined);
  });

  afterEach(() => {
    useGalleryStore.getState().closeImmichSession();
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("RS-027: mergePairSummaries preserves JPG hasEdits and applies RAW-over-JPG precedence", () => {
    const rawEmpty: SidecarSummary = {
      flag: null,
      rating: 0,
      colorLabel: null,
      hasEdits: false,
    };
    const jpgPopulated: SidecarSummary = {
      flag: "pick",
      rating: 2,
      colorLabel: "blue",
      hasEdits: true,
    };

    expect(mergePairSummaries(rawEmpty, jpgPopulated)).toEqual({
      flag: "pick",
      rating: 2,
      colorLabel: "blue",
      hasEdits: true,
    });

    const rawPartial: SidecarSummary = {
      flag: "reject",
      rating: 5,
      colorLabel: null,
      hasEdits: false,
    };
    expect(mergePairSummaries(rawPartial, jpgPopulated)).toEqual({
      flag: "reject",
      rating: 5,
      colorLabel: "blue",
      hasEdits: true,
    });
  });

  it("RS-027: clearing flag, rating, or color on a pair includes jpgFile.path even when syncJpgSidecar is false", async () => {
    const rawSummary: SidecarSummary = {
      flag: null,
      rating: 0,
      colorLabel: null,
      hasEdits: false,
    };
    const jpgSummary: SidecarSummary = {
      flag: "pick",
      rating: 2,
      colorLabel: "blue",
      hasEdits: true,
    };
    const pair = makePairedShot({
      flag: "pick",
      rating: 2,
      colorLabel: "blue",
      hasEdits: true,
      rawSummary,
      jpgSummary,
    });
    resetStore([pair]);

    // Non-clear write with syncJpgSidecar=false still targets only RAW
    expect(targetPathsForMutation(pair, false, "flag", { flag: "reject" })).toEqual([
      "/photos/DSC0001.ARW",
    ]);

    await useGalleryStore.getState().clearFlagForActive();
    expect(mockedInvoke).toHaveBeenCalledWith("set_flag", {
      paths: ["/photos/DSC0001.ARW", "/photos/DSC0001.JPG"],
      flag: null,
      expectedSourceGeneration: 1,
    });
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();
    expect(useGalleryStore.getState().shots[0].jpgSummary?.flag).toBeNull();

    await useGalleryStore.getState().setRatingForActive(0);
    expect(mockedInvoke).toHaveBeenCalledWith("set_rating", {
      paths: ["/photos/DSC0001.ARW", "/photos/DSC0001.JPG"],
      rating: 0,
      expectedSourceGeneration: 1,
    });
    expect(useGalleryStore.getState().shots[0].rating).toBe(0);
    expect(useGalleryStore.getState().shots[0].jpgSummary?.rating).toBe(0);

    await useGalleryStore.getState().toggleColorForActive("blue");
    expect(mockedInvoke).toHaveBeenCalledWith("set_color_label", {
      paths: ["/photos/DSC0001.ARW", "/photos/DSC0001.JPG"],
      color: null,
      expectedSourceGeneration: 1,
    });
    expect(useGalleryStore.getState().shots[0].colorLabel).toBeNull();
    expect(useGalleryStore.getState().shots[0].jpgSummary?.colorLabel).toBeNull();

    // Subsequent external update on RAW cannot resurrect cleared JPG fields
    useGalleryStore.getState().applyExternalSidecar("/photos/DSC0001.ARW", {
      flag: null,
      rating: 4,
      colorLabel: null,
      hasEdits: false,
    });
    const updated = useGalleryStore.getState().shots[0];
    expect(updated.flag).toBeNull();
    expect(updated.rating).toBe(4);
    expect(updated.colorLabel).toBeNull();
    expect(updated.hasEdits).toBe(true);
  });

  it("RS-027: clearing on an Immich pair includes JPG companion only when jpgSummary carries that field", () => {
    const immichRaw = "immich://11111111-1111-4111-8111-111111111111";
    const immichJpg = "immich://22222222-2222-4222-8222-222222222222";
    const withJpgFlag = makePairedShot({
      primaryPath: immichRaw,
      previewPath: immichJpg,
      jpgFile: {
        path: immichJpg,
        fileName: "DSC0001.JPG",
        stem: "DSC0001",
        ext: "JPG",
        kind: "standard",
        sizeBytes: 5_000_000,
        modifiedMs: 1_700_000_000_000,
      },
      flag: "pick",
      rawSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
      jpgSummary: { flag: "pick", rating: 0, colorLabel: null, hasEdits: false },
    });
    expect(targetPathsForMutation(withJpgFlag, false, "flag", { flag: null })).toEqual([
      immichRaw,
      immichJpg,
    ]);
    // Rating is 0 on JPG -> clearing rating does not need to touch JPG
    expect(targetPathsForMutation(withJpgFlag, false, "rating", { rating: 0 })).toEqual([
      immichRaw,
    ]);

    // When jpgSummary is absent on Immich, do not make speculative JPG writes; on local, include JPG conservatively
    const immichNoSummary = makePairedShot({
      primaryPath: immichRaw,
      previewPath: immichJpg,
      jpgFile: withJpgFlag.jpgFile,
      jpgSummary: undefined,
    });
    expect(targetPathsForMutation(immichNoSummary, false, "flag", { flag: null })).toEqual([
      immichRaw,
    ]);

    const localNoSummary = makePairedShot({ jpgSummary: undefined });
    expect(targetPathsForMutation(localNoSummary, false, "flag", { flag: null })).toEqual([
      "/photos/DSC0001.ARW",
      "/photos/DSC0001.JPG",
    ]);
  });

  it("RS-028: external sidecar events merge RAW and JPG companion summaries without clobbering either side", () => {
    const pair = makePairedShot({
      flag: "pick",
      rating: 4,
      colorLabel: null,
      hasEdits: false,
      rawSummary: { flag: "pick", rating: 4, colorLabel: null, hasEdits: false },
      jpgSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
    });
    resetStore([pair]);

    // External event on JPG companion adds colorLabel & hasEdits without clobbering RAW flag/rating
    useGalleryStore.getState().applyExternalSidecar("/photos/DSC0001.JPG", {
      flag: "reject",
      rating: 1,
      colorLabel: "green",
      hasEdits: true,
    });
    let shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBe("pick");
    expect(shot.rating).toBe(4);
    expect(shot.colorLabel).toBe("green");
    expect(shot.hasEdits).toBe(true);

    // External event on RAW clears RAW flag/rating -> JPG fallback fields are preserved cleanly
    useGalleryStore.getState().applyExternalSidecar("/photos/DSC0001.ARW", {
      flag: null,
      rating: 0,
      colorLabel: null,
      hasEdits: false,
    });
    shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBe("reject");
    expect(shot.rating).toBe(1);
    expect(shot.colorLabel).toBe("green");
    expect(shot.hasEdits).toBe(true);
  });

  it("RS-028: Immich metadata batch with JPG-only companion updates paired shot visibly", async () => {
    const rawPath = "immich://11111111-1111-4111-8111-111111111111";
    const jpgPath = "immich://22222222-2222-4222-8222-222222222222";
    const pair = makePairedShot({
      id: `pair::${rawPath}`,
      primaryPath: rawPath,
      previewPath: jpgPath,
      rawFile: {
        path: rawPath,
        fileName: "DSC0001.ARW",
        stem: "DSC0001",
        ext: "ARW",
        kind: "raw",
        sizeBytes: 30_000_000,
        modifiedMs: 1_700_000_000_000,
      },
      jpgFile: {
        path: jpgPath,
        fileName: "DSC0001.JPG",
        stem: "DSC0001",
        ext: "JPG",
        kind: "standard",
        sizeBytes: 5_000_000,
        modifiedMs: 1_700_000_000_000,
      },
      rawSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
      jpgSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
    });

    mockedInvoke.mockResolvedValueOnce({
      sourceLabel: "Trip",
      albumId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
      shots: [pair],
      generation: 3,
      sourceGeneration: 10,
      totalMetadataTargets: 2,
    });

    await useGalleryStore.getState().openImmichSource({
      kind: "album",
      albumId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
      albumName: "Trip",
    });

    useGalleryStore.getState().applyImmichMetadataBatch(
      3,
      [
        {
          path: jpgPath,
          summary: { flag: "pick", rating: 3, colorLabel: "yellow", hasEdits: true },
        },
      ],
      false,
      0,
    );

    let shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBe("pick");
    expect(shot.rating).toBe(3);
    expect(shot.colorLabel).toBe("yellow");
    expect(shot.hasEdits).toBe(true);
    expect(shot.jpgSummary?.colorLabel).toBe("yellow");

    // Subsequent RAW metadata batch overrides flag/rating while keeping JPG colorLabel & hasEdits
    useGalleryStore.getState().applyImmichMetadataBatch(
      3,
      [
        {
          path: rawPath,
          summary: { flag: "reject", rating: 5, colorLabel: null, hasEdits: false },
        },
      ],
      true,
      0,
    );

    shot = useGalleryStore.getState().shots[0];
    expect(useGalleryStore.getState().immichSyncingMetadata).toBe(false);
    expect(shot.flag).toBe("reject");
    expect(shot.rating).toBe(5);
    expect(shot.colorLabel).toBe("yellow");
    expect(shot.hasEdits).toBe(true);
  });

  it("RS-029: buffers early immich-metadata-batch events arriving before openImmichSource resolves and reports failedCount", async () => {
    const rawPath = "immich://33333333-3333-4333-8333-333333333333";
    const jpgPath = "immich://44444444-4444-4444-8444-444444444444";
    const pair = makePairedShot({
      id: `pair::${rawPath}`,
      primaryPath: rawPath,
      previewPath: jpgPath,
      rawFile: {
        path: rawPath,
        fileName: "DSC0002.ARW",
        stem: "DSC0002",
        ext: "ARW",
        kind: "raw",
        sizeBytes: 30_000_000,
        modifiedMs: 1_700_000_000_000,
      },
      jpgFile: {
        path: jpgPath,
        fileName: "DSC0002.JPG",
        stem: "DSC0002",
        ext: "JPG",
        kind: "standard",
        sizeBytes: 5_000_000,
        modifiedMs: 1_700_000_000_000,
      },
      rawSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
      jpgSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
    });

    resetStore([]);
    let resolveOpen!: (val: unknown) => void;
    const openDeferred = new Promise((resolve) => {
      resolveOpen = resolve;
    });
    mockedInvoke.mockImplementationOnce(() => openDeferred);

    const openPromise = useGalleryStore.getState().openImmichSource({
      kind: "notInAlbum",
      label: "Not in Album",
    });

    // Early batches for generation 5 arrive BEFORE open_immich_source IPC resolves!
    useGalleryStore.getState().applyImmichMetadataBatch(
      5,
      [
        {
          path: jpgPath,
          summary: { flag: "pick", rating: 4, colorLabel: "purple", hasEdits: true },
        },
      ],
      false,
      0,
    );
    useGalleryStore.getState().applyImmichMetadataBatch(5, [], true, 2);

    resolveOpen({
      sourceLabel: "Not in Album",
      albumId: null,
      shots: [pair],
      generation: 5,
      sourceGeneration: 20,
      totalMetadataTargets: 2,
    });
    await openPromise;

    const state = useGalleryStore.getState();
    expect(state.sourceMode).toBe("immich");
    expect(state.immichGeneration).toBe(5);
    expect(state.immichSyncingMetadata).toBe(false);
    expect(state.shots[0].flag).toBe("pick");
    expect(state.shots[0].rating).toBe(4);
    expect(state.shots[0].colorLabel).toBe("purple");
    expect(state.shots[0].hasEdits).toBe(true);
    expect(state.error).toContain("2");
  });

  it("RS-029: live done batch with failedCount > 0 surfaces visible error instead of silent success", async () => {
    const rawPath = "immich://55555555-5555-4555-8555-555555555555";
    const shot = makePairedShot({
      id: rawPath,
      primaryPath: rawPath,
      previewPath: rawPath,
      isPair: false,
      jpgFile: null,
    });

    mockedInvoke.mockResolvedValueOnce({
      sourceLabel: "Album",
      albumId: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
      shots: [shot],
      generation: 8,
      sourceGeneration: 25,
      totalMetadataTargets: 3,
    });

    await useGalleryStore.getState().openImmichSource({
      kind: "album",
      albumId: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
      albumName: "Album",
    });
    expect(useGalleryStore.getState().error).toBeNull();

    useGalleryStore.getState().applyImmichMetadataBatch(8, [], true, 2);

    const state = useGalleryStore.getState();
    expect(state.immichSyncingMetadata).toBe(false);
    expect(state.error).toContain("2");
  });

  it("surfaces scanner warnings as a concise toast on openFolder without setting error on clean scans", async () => {
    resetStore([]);

    mockedInvoke.mockImplementation((cmd) => {
      if (cmd === "record_folder_position") return Promise.resolve([]);
      return Promise.resolve(undefined);
    });
    mockedInvoke.mockResolvedValueOnce({
      folderPath: "/photos",
      shots: [makePairedShot()],
      sourceGeneration: 30,
      warnings: ["Skipped unreadable folder: /photos/private", "Skipped corrupt sidecar"],
    });

    await useGalleryStore.getState().openFolder("/photos");
    expect(useGalleryStore.getState().error).toBeNull();
    expect(useGalleryStore.getState().toast).toBe(
      "Skipped unreadable folder: /photos/private (+1 more)",
    );

    // Clean scan without warnings leaves toast untouched / null and error null
    useGalleryStore.setState({ toast: null, error: null });
    mockedInvoke.mockResolvedValueOnce({
      folderPath: "/photos",
      shots: [makePairedShot()],
      sourceGeneration: 31,
      warnings: [],
    });

    await useGalleryStore.getState().openFolder("/photos");
    expect(useGalleryStore.getState().error).toBeNull();
    expect(useGalleryStore.getState().toast).toBeNull();
  });

  it("RS-027: clear on pair with JPG fallback -> Undo -> Redo restores and re-clears both sides accurately", async () => {
    const pair = makePairedShot({
      flag: "pick",
      rating: 0,
      colorLabel: null,
      hasEdits: true,
      rawSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
      jpgSummary: { flag: "pick", rating: 0, colorLabel: null, hasEdits: true },
    });
    resetStore([pair]);

    mockedInvoke.mockResolvedValueOnce({
      succeeded: [
        ["/photos/DSC0001.ARW", { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
        ["/photos/DSC0001.JPG", { flag: null, rating: 0, colorLabel: null, hasEdits: true }],
      ],
      previous: [
        ["/photos/DSC0001.ARW", { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
        ["/photos/DSC0001.JPG", { flag: "pick", rating: 0, colorLabel: null, hasEdits: true }],
      ],
      failed: [],
      errors: [],
    });

    await useGalleryStore.getState().clearFlagForActive();
    let shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBeNull();
    expect(shot.rawSummary?.flag).toBeNull();
    expect(shot.jpgSummary?.flag).toBeNull();

    // Undo restores RAW to null and JPG to "pick", with merged flag "pick"
    mockedInvoke.mockClear();
    await useGalleryStore.getState().undo();
    shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBe("pick");
    expect(shot.rawSummary?.flag).toBeNull();
    expect(shot.jpgSummary?.flag).toBe("pick");
    expect(shot.hasEdits).toBe(true);
    expect(mockedInvoke).toHaveBeenCalledWith("set_flag", {
      paths: ["/photos/DSC0001.ARW"],
      flag: null,
      expectedSourceGeneration: 1,
    });
    expect(mockedInvoke).toHaveBeenCalledWith("set_flag", {
      paths: ["/photos/DSC0001.JPG"],
      flag: "pick",
      expectedSourceGeneration: 1,
    });

    // Redo re-clears both RAW and JPG back to null
    mockedInvoke.mockClear();
    await useGalleryStore.getState().redo();
    shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBeNull();
    expect(shot.rawSummary?.flag).toBeNull();
    expect(shot.jpgSummary?.flag).toBeNull();
    expect(mockedInvoke).toHaveBeenCalledWith("set_flag", {
      paths: ["/photos/DSC0001.ARW", "/photos/DSC0001.JPG"],
      flag: null,
      expectedSourceGeneration: 1,
    });
  });

  it("RS-027: undoing a RAW-only edit (syncJpgSidecar=false) restores JPG fallback without clobbering rawSummary", async () => {
    const pair = makePairedShot({
      flag: "pick",
      rating: 0,
      colorLabel: null,
      hasEdits: true,
      rawSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
      jpgSummary: { flag: "pick", rating: 0, colorLabel: null, hasEdits: true },
    });
    resetStore([pair]);

    mockedInvoke.mockResolvedValueOnce({
      succeeded: [
        ["/photos/DSC0001.ARW", { flag: "reject", rating: 0, colorLabel: null, hasEdits: false }],
      ],
      previous: [
        ["/photos/DSC0001.ARW", { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
      ],
      failed: [],
      errors: [],
    });

    await useGalleryStore.getState().toggleFlagForActive("reject");
    let shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBe("reject");
    expect(shot.rawSummary?.flag).toBe("reject");
    expect(shot.jpgSummary?.flag).toBe("pick");

    mockedInvoke.mockClear();
    await useGalleryStore.getState().undo();
    shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBe("pick");
    expect(shot.rawSummary?.flag).toBeNull();
    expect(shot.jpgSummary?.flag).toBe("pick");
    expect(shot.hasEdits).toBe(true);
    expect(mockedInvoke).toHaveBeenCalledWith("set_flag", {
      paths: ["/photos/DSC0001.ARW"],
      flag: null,
      expectedSourceGeneration: 1,
    });

    // Also verify a failed RAW-only edit rolls back RAW to null (never writing merged "pick" into rawSummary)
    mockedInvoke.mockRejectedValueOnce(new Error("disk read-only"));
    await useGalleryStore.getState().toggleFlagForActive("reject");
    shot = useGalleryStore.getState().shots[0];
    expect(shot.flag).toBe("pick");
    expect(shot.rawSummary?.flag).toBeNull();
    expect(shot.jpgSummary?.flag).toBe("pick");
    expect(useGalleryStore.getState().error).toContain("disk read-only");
  });

  it("RS-027: partial failure on clear where RAW succeeds and JPG fails keeps JPG fallback and surfaces error", async () => {
    const pair = makePairedShot({
      flag: "reject",
      rating: 0,
      colorLabel: null,
      hasEdits: true,
      rawSummary: { flag: "reject", rating: 0, colorLabel: null, hasEdits: false },
      jpgSummary: { flag: "pick", rating: 0, colorLabel: null, hasEdits: true },
    });
    resetStore([pair]);

    mockedInvoke.mockResolvedValueOnce({
      succeeded: [
        ["/photos/DSC0001.ARW", { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
      ],
      previous: [
        ["/photos/DSC0001.ARW", { flag: "reject", rating: 0, colorLabel: null, hasEdits: false }],
      ],
      failed: ["/photos/DSC0001.JPG"],
      errors: ["DSC0001.JPG: permission denied"],
    });

    await useGalleryStore.getState().clearFlagForActive();

    const state = useGalleryStore.getState();
    const shot = state.shots[0];
    expect(shot.rawSummary?.flag).toBeNull();
    expect(shot.jpgSummary?.flag).toBe("pick");
    expect(shot.flag).toBe("pick");
    expect(shot.hasEdits).toBe(true);
    expect(state.error).toContain("permission denied");
  });

  it("RS-029: closeImmichSession prevents late batches from closed generations from being buffered as early", async () => {
    const rawPath = "immich://66666666-6666-4666-8666-666666666666";
    const shot = makePairedShot({
      id: rawPath,
      primaryPath: rawPath,
      previewPath: rawPath,
      isPair: false,
      jpgFile: null,
    });

    mockedInvoke.mockResolvedValueOnce({
      sourceLabel: "Album A",
      albumId: "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
      shots: [shot],
      generation: 12,
      sourceGeneration: 40,
      totalMetadataTargets: 1,
    });

    await useGalleryStore.getState().openImmichSource({
      kind: "album",
      albumId: "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
      albumName: "Album A",
    });
    expect(useGalleryStore.getState().immichGeneration).toBe(12);

    useGalleryStore.getState().closeImmichSession();
    expect(useGalleryStore.getState().immichGeneration).toBe(0);

    // Late batch from closed generation 12 must NOT be buffered even though state.immichGeneration is 0
    useGalleryStore.getState().applyImmichMetadataBatch(
      12,
      [
        {
          path: rawPath,
          summary: { flag: "reject", rating: 1, colorLabel: "red", hasEdits: true },
        },
      ],
      true,
      1,
    );

    // Opening a session with generation 12 (or any <= 12) must not replay the discarded closed-session batch
    mockedInvoke.mockResolvedValueOnce({
      sourceLabel: "Album B",
      albumId: "dddddddd-dddd-4ddd-8ddd-dddddddddddd",
      shots: [shot],
      generation: 12,
      sourceGeneration: 41,
      totalMetadataTargets: 1,
    });

    await useGalleryStore.getState().openImmichSource({
      kind: "album",
      albumId: "dddddddd-dddd-4ddd-8ddd-dddddddddddd",
      albumName: "Album B",
    });

    const state = useGalleryStore.getState();
    expect(state.shots[0].flag).toBeNull();
    expect(state.error).toBeNull();
    expect(state.immichSyncingMetadata).toBe(true);
  });
});
