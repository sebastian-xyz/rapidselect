import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { Shot } from "../types/gallery";
import { useGalleryStore } from "./useGalleryStore";
import { useSeriesStore } from "./useSeriesStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);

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

function resetStore(shots: Shot[]) {
  useGalleryStore.setState({
    sourceMode: "local",
    folderPath: "/photos",
    immichSource: null,
    immichSourceLabel: null,
    immichAlbumId: null,
    immichGeneration: 0,
    sourceGeneration: null,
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
      language: "en",
    },
  });
}

describe("cullingActions & gallery store", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockedInvoke.mockReset();
    mockedInvoke.mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("toggles flag optimistically and rolls back cleanly when IPC fails", async () => {
    resetStore([makeShot({ id: "s1" }), makeShot({ id: "s2" })]);

    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().shots[0].flag).toBe("pick");
    expect(mockedInvoke).toHaveBeenCalledWith("set_flag", {
      paths: ["/photos/s1.ARW"],
      flag: "pick",
    });

    // Toggling the same flag again clears it
    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();

    // Failing IPC rolls back the optimistic state and surfaces the error
    mockedInvoke.mockRejectedValueOnce(new Error("permission denied"));
    await useGalleryStore.getState().toggleFlagForActive("reject");
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();
    expect(useGalleryStore.getState().error).toContain("permission denied");
  });

  it("batches multi-select undo and redo IPC calls by target value", async () => {
    resetStore([
      makeShot({ id: "s1", flag: null }),
      makeShot({ id: "s2", flag: null }),
      makeShot({ id: "s3", flag: "reject" }),
    ]);
    useGalleryStore.setState({
      layout: "grid",
      selectedIds: ["s1", "s2", "s3"],
    });

    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().shots.map((s) => s.flag)).toEqual([
      "pick",
      "pick",
      "pick",
    ]);

    mockedInvoke.mockClear();
    await useGalleryStore.getState().undo();
    expect(useGalleryStore.getState().shots.map((s) => s.flag)).toEqual([
      null,
      null,
      "reject",
    ]);

    // s1 & s2 share prevFlag=null -> grouped into one call; s3 has prevFlag="reject" -> second call
    const undoCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "set_flag");
    expect(undoCalls).toHaveLength(2);
    expect(undoCalls).toContainEqual([
      "set_flag",
      { paths: ["/photos/s1.ARW", "/photos/s2.ARW"], flag: null },
    ]);
    expect(undoCalls).toContainEqual([
      "set_flag",
      { paths: ["/photos/s3.ARW"], flag: "reject" },
    ]);

    mockedInvoke.mockClear();
    await useGalleryStore.getState().redo();
    expect(useGalleryStore.getState().shots.map((s) => s.flag)).toEqual([
      "pick",
      "pick",
      "pick",
    ]);

    // All three shots share nextFlag="pick" -> single batched IPC call!
    const redoCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "set_flag");
    expect(redoCalls).toEqual([
      ["set_flag", { paths: ["/photos/s1.ARW", "/photos/s2.ARW", "/photos/s3.ARW"], flag: "pick" }],
    ]);
  });

  it("preserves the previous local folder view when opening an Immich source fails", async () => {
    const localShots = [makeShot({ id: "local1" })];
    resetStore(localShots);

    mockedInvoke.mockRejectedValueOnce(new Error("Immich server unreachable"));
    await useGalleryStore
      .getState()
      .openImmichSource({ kind: "notInAlbum", label: "Not in Album" });

    const state = useGalleryStore.getState();
    expect(state.sourceMode).toBe("local");
    expect(state.folderPath).toBe("/photos");
    expect(state.shots).toEqual(localShots);
    expect(state.loading).toBe(false);
    expect(state.error).toContain("Immich server unreachable");
  });

  it("guards background Immich metadata batches against stale generations and user mutations", async () => {
    const rawPath1 = "immich://11111111-1111-1111-1111-111111111111";
    const rawPath2 = "immich://22222222-2222-2222-2222-222222222222";
    const shot1 = makeShot({ id: rawPath1, primaryPath: rawPath1, previewPath: rawPath1 });
    const shot2 = makeShot({ id: rawPath2, primaryPath: rawPath2, previewPath: rawPath2 });

    mockedInvoke.mockResolvedValueOnce({
      sourceLabel: "Holiday",
      albumId: "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
      shots: [shot1, shot2],
      generation: 7,
      totalMetadataTargets: 2,
    });

    await useGalleryStore.getState().openImmichSource({
      kind: "album",
      albumId: "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
      albumName: "Holiday",
    });

    // User immediately picks shot1 while background metadata sync is still running
    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().shots[0].flag).toBe("pick");

    // Stale generation batch must be ignored completely
    useGalleryStore.getState().applyImmichMetadataBatch(
      6,
      [{ path: rawPath2, summary: { flag: "reject", rating: 1, colorLabel: null, hasEdits: false } }],
      true,
    );
    expect(useGalleryStore.getState().shots[1].flag).toBeNull();
    expect(useGalleryStore.getState().immichSyncingMetadata).toBe(true);

    // Current generation batch arrives with older state for shot1 and fresh state for shot2:
    // shot1 must keep user's "pick", while shot2 receives the synced metadata!
    useGalleryStore.getState().applyImmichMetadataBatch(
      7,
      [
        { path: rawPath1, summary: { flag: "reject", rating: 1, colorLabel: null, hasEdits: false } },
        { path: rawPath2, summary: { flag: "pick", rating: 5, colorLabel: "blue", hasEdits: true } },
      ],
      true,
    );

    const state = useGalleryStore.getState();
    expect(state.immichSyncingMetadata).toBe(false);
    expect(state.shots[0].flag).toBe("pick");
    expect(state.shots[0].rating).toBe(0);
    expect(state.shots[1].flag).toBe("pick");
    expect(state.shots[1].rating).toBe(5);
    expect(state.shots[1].colorLabel).toBe("blue");
    expect(state.shots[1].hasEdits).toBe(true);
  });

  it("sets star ratings, toggles colors, and removes shots locally with active fallback", async () => {
    resetStore([makeShot({ id: "s1" }), makeShot({ id: "s2" }), makeShot({ id: "s3" })]);

    await useGalleryStore.getState().setRatingForActive(4);
    expect(useGalleryStore.getState().shots[0].rating).toBe(4);
    expect(mockedInvoke).toHaveBeenCalledWith("set_rating", {
      paths: ["/photos/s1.ARW"],
      rating: 4,
    });

    // Pressing the same star rating again clears it to 0
    await useGalleryStore.getState().setRatingForActive(4);
    expect(useGalleryStore.getState().shots[0].rating).toBe(0);

    await useGalleryStore.getState().toggleColorForActive("green");
    expect(useGalleryStore.getState().shots[0].colorLabel).toBe("green");
    expect(mockedInvoke).toHaveBeenCalledWith("set_color_label", {
      paths: ["/photos/s1.ARW"],
      color: "green",
    });

    await useGalleryStore.getState().toggleColorForActive("green");
    expect(useGalleryStore.getState().shots[0].colorLabel).toBeNull();

    // Removing the active shot falls back cleanly to the next remaining shot
    useGalleryStore.getState().removeShotsLocally(["s1"]);
    expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["s2", "s3"]);
    expect(useGalleryStore.getState().activeId).toBe("s2");
    expect(useGalleryStore.getState().selectedIds).toEqual(["s2"]);
  });

  it("trashes paired RAW+JPG files and shows source-appropriate toast messages", async () => {
    const pairShot = makeShot({
      id: "pair::s1",
      stem: "s1",
      displayName: "s1.ARW",
      primaryPath: "/photos/s1.ARW",
      previewPath: "/photos/s1.JPG",
      isPair: true,
      jpgFile: {
        path: "/photos/s1.JPG",
        fileName: "s1.JPG",
        stem: "s1",
        ext: "JPG",
        kind: "standard",
        sizeBytes: 4_000_000,
        modifiedMs: 1_700_000_000_000,
      },
    });
    const nextShot = makeShot({ id: "s2" });
    resetStore([pairShot, nextShot]);

    await useGalleryStore.getState().requestDeleteForActive();
    expect(useGalleryStore.getState().pendingDeleteShots).toHaveLength(1);

    await useGalleryStore.getState().confirmPendingDelete();
    expect(mockedInvoke).toHaveBeenCalledWith("trash_files", {
      paths: ["/photos/s1.ARW", "/photos/s1.JPG"],
    });
    expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["s2"]);
    expect(useGalleryStore.getState().activeId).toBe("s2");
    expect(useGalleryStore.getState().toast).toBe("s1.ARW moved to Trash");

    // In Immich mode, toast explicitly mentions Immich Trash
    useGalleryStore.setState({
      sourceMode: "immich",
      pendingDeleteShots: [nextShot],
    });
    await useGalleryStore.getState().confirmPendingDelete();
    expect(useGalleryStore.getState().toast).toBe("s2.ARW moved to Immich Trash");
  });

  it("respects confirmed sets and filter fallback in setFlagForShot", async () => {
    const s1 = makeShot({ id: "s1" });
    const s2 = makeShot({ id: "s2" });
    const s3 = makeShot({ id: "s3" });
    resetStore([s1, s2, s3]);
    useSeriesStore.getState().reset();
    useSeriesStore.setState({ generation: 0, blockedGeneration: 0, acceptingEvents: true });

    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: true,
      clusterPaths: [],
      series: [
        {
          id: "series:hdr:20261130-120000-000-aaaa",
          kind: "hdr",
          confidence: 1,
          members: [s1.primaryPath, s2.primaryPath],
          outliers: [],
          tooLong: false,
          confirmed: true,
          orphaned: false,
          nextBoundary: null,
          evOffsets: {},
        },
      ],
      done: true,
    });

    // CompareView reject on confirmed set opens modal instead of silently rejecting a single member
    await useGalleryStore.getState().setFlagForShot("s1", "reject", { respectConfirmedSet: true });
    expect(useSeriesStore.getState().pendingSetReject?.shotId).toBe("s1");
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();
    useSeriesStore.getState().setPendingSetReject(null);

    // CompareView pick on confirmed set picks all members together
    await useGalleryStore.getState().setFlagForShot("s1", "pick", { respectConfirmedSet: true });
    expect(useGalleryStore.getState().shots.map((s) => s.flag)).toEqual(["pick", "pick", null]);

    // Filter fallback when rejecting active shot via setFlagForShot inside `unflagged` filter
    resetStore([makeShot({ id: "u1" }), makeShot({ id: "u2" })]);
    useGalleryStore.setState({ statusFilter: "unflagged", activeId: "u1", selectedIds: ["u1"] });
    await useGalleryStore.getState().setFlagForShot("u1", "reject");
    expect(useGalleryStore.getState().activeId).toBe("u2");
    expect(useGalleryStore.getState().selectedIds).toEqual(["u2"]);
  });

  it("does not resurrect an Immich open that finishes after close", async () => {
    resetStore([]);
    let resolveOpen!: (value: unknown) => void;
    const response = new Promise<unknown>((resolve) => {
      resolveOpen = resolve;
    });
    mockedInvoke.mockImplementationOnce(() => response);

    const opening = useGalleryStore.getState().openImmichSource({
      kind: "notInAlbum",
      label: "Not in Album",
    });
    expect(useGalleryStore.getState().loading).toBe(true);
    useGalleryStore.getState().closeImmichSession();
    expect(useGalleryStore.getState().loading).toBe(false);

    resolveOpen({
      sourceLabel: "Late",
      albumId: null,
      shots: [makeShot({ id: "late" })],
      generation: 1,
      totalMetadataTargets: 0,
    });
    await opening;

    const state = useGalleryStore.getState();
    expect(state.sourceMode).toBe("local");
    expect(state.shots).toEqual([]);
    expect(state.loading).toBe(false);
    expect(state.immichGeneration).toBe(0);
  });

  it("preserves active selection and series visibility during local removal", () => {
    const shots = ["a", "b", "c", "d", "solo"].map((id) => makeShot({ id }));
    const [a, b, c, d] = shots;
    resetStore(shots);
    useSeriesStore.getState().reset();
    useSeriesStore.setState({ generation: 0, blockedGeneration: 0, acceptingEvents: true });
    const makeSeries = (id: string, members: string[]) => ({
      id,
      kind: "hdr" as const,
      confidence: 1,
      members,
      outliers: [],
      tooLong: false,
      confirmed: false,
      orphaned: false,
      nextBoundary: null,
      evOffsets: {},
    });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: true,
      clusterPaths: [],
      series: [
        makeSeries("series:hdr:20261130-120000-000-aaaa", [a.primaryPath, b.primaryPath]),
        makeSeries("series:hdr:20261130-120100-000-bbbb", [c.primaryPath, d.primaryPath]),
      ],
      done: true,
    });
    useGalleryStore.setState({
      seriesFilter: "hdr",
      activeId: "c",
      selectedIds: ["c", "d"],
    });

    useGalleryStore.getState().removeShotsLocally(["a"]);

    const state = useGalleryStore.getState();
    expect(state.shots.map((shot) => shot.id)).toEqual(["b", "c", "d", "solo"]);
    expect(state.activeId).toBe("c");
    expect(state.selectedIds).toEqual(["c", "d"]);
  });

  it("preserves surviving selection and clears an empty visible fallback", () => {
    const a = makeShot({ id: "a" });
    const b = makeShot({ id: "b" });
    const c = makeShot({ id: "c" });
    resetStore([a, b, c]);
    useGalleryStore.setState({ activeId: "b", selectedIds: ["a", "c"] });

    useGalleryStore.getState().removeShotsLocally(["b"]);
    expect(useGalleryStore.getState().activeId).toBe("c");
    expect(useGalleryStore.getState().selectedIds).toEqual(["a", "c"]);

    const picked = makeShot({ id: "picked", flag: "pick" });
    resetStore([a, picked]);
    useGalleryStore.setState({
      statusFilter: "picked",
      activeId: "picked",
      selectedIds: ["picked"],
    });
    useGalleryStore.getState().removeShotsLocally(["picked"]);
    expect(useGalleryStore.getState().activeId).toBeNull();
    expect(useGalleryStore.getState().selectedIds).toEqual([]);
    expect(useGalleryStore.getState().compareSecondId).toBeNull();
  });

  it("RS-014: failed older mutation never clobbers newer optimistic edit or corrupts undo/redo", async () => {
    resetStore([makeShot({ id: "s1", flag: null, rating: 0 })]);

    let rejectFirst!: (reason?: unknown) => void;
    const firstPromise = new Promise((_res, rej) => {
      rejectFirst = rej;
    });
    mockedInvoke
      .mockImplementationOnce(() => firstPromise)
      .mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce(undefined);

    // Seed an existing redo entry to prove a failed write does not destroy redoStack
    const existingRedo = {
      kind: "color" as const,
      items: [
        {
          shotId: "s1",
          primaryPath: "/photos/s1.ARW",
          paths: ["/photos/s1.ARW"],
          prevFlag: null,
          nextFlag: null,
          prevRating: 0,
          nextRating: 0,
          prevColor: null,
          nextColor: "red",
        },
      ],
    };
    useGalleryStore.setState({ redoStack: [existingRedo] });

    // Start 3 overlapping optimistic writes on the same shot
    const p1 = useGalleryStore.getState().toggleFlagForActive("pick");
    const p2 = useGalleryStore.getState().setRatingForActive(5);
    const p3 = useGalleryStore.getState().toggleFlagForActive("reject");

    // Fail the FIRST write (pick) while rating=5 and flag=reject are already applied optimistically
    rejectFirst(new Error("transient I/O error"));
    await p1;

    // Newer flag ("reject") and newer rating (5) MUST survive intact!
    expect(useGalleryStore.getState().shots[0].flag).toBe("reject");
    expect(useGalleryStore.getState().shots[0].rating).toBe(5);

    // Wait for queued writes 2 & 3 to confirm cleanly
    await Promise.all([p2, p3]);

    expect(useGalleryStore.getState().shots[0].flag).toBe("reject");
    expect(useGalleryStore.getState().shots[0].rating).toBe(5);
    // Only the 2 confirmed writes were committed to undoStack (failed write 1 never entered history)
    expect(useGalleryStore.getState().undoStack).toHaveLength(2);
    expect(useGalleryStore.getState().undoStack.map((e) => e.kind)).toEqual(["rating", "flag"]);
    expect(useGalleryStore.getState().redoStack).toEqual([]);

    // Also verify a standalone failed write preserves redoStack untouched
    useGalleryStore.setState({ redoStack: [existingRedo] });
    mockedInvoke.mockRejectedValueOnce(new Error("still offline"));
    await useGalleryStore.getState().toggleColorForActive("blue");
    expect(useGalleryStore.getState().shots[0].colorLabel).toBeNull();
    expect(useGalleryStore.getState().redoStack).toEqual([existingRedo]);
    expect(useGalleryStore.getState().undoStack).toHaveLength(2);
  });

  it("RS-015: restores per-physical-file previous values on RAW+JPG pairs and survives ViewMode switches", async () => {
    const pairShot = makeShot({
      id: "pair::/photos/s1",
      stem: "s1",
      primaryPath: "/photos/s1.ARW",
      previewPath: "/photos/s1.JPG",
      isPair: true,
      rating: 5,
      jpgFile: {
        path: "/photos/s1.JPG",
        fileName: "s1.JPG",
        stem: "s1",
        ext: "JPG",
        kind: "standard",
        sizeBytes: 3_000_000,
        modifiedMs: 1_700_000_000_000,
      },
    });
    resetStore([pairShot]);
    useGalleryStore.setState({
      sourceGeneration: 7,
      settings: { ...useGalleryStore.getState().settings, syncJpgSidecar: true },
    });

    // Backend reports distinct prior ratings for RAW (5) and JPG (2)
    mockedInvoke.mockResolvedValueOnce({
      succeeded: [
        ["/photos/s1.ARW", { flag: null, rating: 3, colorLabel: null, hasEdits: false }],
        ["/photos/s1.JPG", { flag: null, rating: 3, colorLabel: null, hasEdits: false }],
      ],
      previous: [
        ["/photos/s1.ARW", { flag: null, rating: 5, colorLabel: null, hasEdits: false }],
        ["/photos/s1.JPG", { flag: null, rating: 2, colorLabel: null, hasEdits: false }],
      ],
      failed: [],
      errors: [],
    });

    await useGalleryStore.getState().setRatingForActive(3);
    expect(useGalleryStore.getState().shots[0].rating).toBe(3);

    // User switches ViewMode from smartPair to allSeparate (different Shot IDs!)
    const rawSeparate = makeShot({ id: "raw::/photos/s1.ARW", primaryPath: "/photos/s1.ARW", rating: 3 });
    const jpgSeparate = makeShot({ id: "std::/photos/s1.JPG", primaryPath: "/photos/s1.JPG", rating: 3 });
    useGalleryStore.setState({
      viewMode: "allSeparate",
      shots: [rawSeparate, jpgSeparate],
      activeId: rawSeparate.id,
      selectedIds: [rawSeparate.id],
    });

    mockedInvoke.mockClear();
    await useGalleryStore.getState().undo();

    // Both UI shots in the new ViewMode receive their OWN physical previous ratings
    expect(useGalleryStore.getState().shots.map((s) => s.rating)).toEqual([5, 2]);
    const ratingCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "set_rating");
    expect(ratingCalls).toContainEqual([
      "set_rating",
      { paths: ["/photos/s1.ARW"], rating: 5, expectedSourceGeneration: 7 },
    ]);
    expect(ratingCalls).toContainEqual([
      "set_rating",
      { paths: ["/photos/s1.JPG"], rating: 2, expectedSourceGeneration: 7 },
    ]);
  });

  it("RS-011 & RS-012: partial batch failures keep succeeded items and roll back only failed items", async () => {
    resetStore([makeShot({ id: "s1", flag: null }), makeShot({ id: "s2", flag: null })]);
    useGalleryStore.setState({ layout: "grid", selectedIds: ["s1", "s2"], sourceGeneration: 3 });

    mockedInvoke.mockResolvedValueOnce({
      succeeded: [["/photos/s1.ARW", { flag: "pick", rating: 0, colorLabel: null, hasEdits: false }]],
      previous: [["/photos/s1.ARW", { flag: null, rating: 0, colorLabel: null, hasEdits: false }]],
      failed: ["/photos/s2.ARW"],
      errors: ["s2.ARW: disk full"],
    });

    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().shots[0].flag).toBe("pick");
    expect(useGalleryStore.getState().shots[1].flag).toBeNull();
    expect(useGalleryStore.getState().error).toContain("disk full");
    expect(useGalleryStore.getState().undoStack).toHaveLength(1);
    expect(useGalleryStore.getState().undoStack[0].items).toHaveLength(1);

    // Partial trash failure removes only actually trashed files
    useGalleryStore.setState({
      pendingDeleteShots: useGalleryStore.getState().shots,
      pendingDeleteResolvedPaths: ["/photos/s1.ARW", "/photos/s2.ARW"],
      pendingDeleteGeneration: 3,
    });
    mockedInvoke.mockResolvedValueOnce({
      trashed: ["/photos/s1.ARW"],
      failed: ["/photos/s2.ARW"],
    });
    await useGalleryStore.getState().confirmPendingDelete();
    expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual(["s2"]);
    expect(useGalleryStore.getState().error).toContain("/photos/s2.ARW");
  });

  it("RS-003, RS-013 & RS-016: serializes trash behind sidecar writes, enforces stack confirmation, and guards stale generation / busy lock", async () => {
    const rawPath = "immich://11111111-1111-4111-8111-111111111111";
    const hiddenPath = "immich://22222222-2222-4222-8222-222222222222";
    const s1 = makeShot({ id: rawPath, primaryPath: rawPath, previewPath: rawPath });
    resetStore([s1]);
    useGalleryStore.setState({
      sourceMode: "immich",
      sourceGeneration: 11,
      settings: { ...useGalleryStore.getState().settings, confirmDelete: false },
    });

    // Hidden stack member forces modal confirmation even when confirmDelete is false (RS-003)
    mockedInvoke.mockResolvedValueOnce({
      paths: [rawPath, hiddenPath],
      extraStackMembers: [{ path: hiddenPath, fileName: "hidden_edit.JPG" }],
    });

    await useGalleryStore.getState().requestDeleteForActive();
    expect(useGalleryStore.getState().pendingDeleteShots).toHaveLength(1);
    expect(useGalleryStore.getState().pendingDeleteExtraMembers).toEqual([
      { path: hiddenPath, fileName: "hidden_edit.JPG" },
    ]);
    expect(mockedInvoke).not.toHaveBeenCalledWith("trash_files", expect.anything());

    // Source generation change invalidates stale modal snapshot (RS-001 / RS-016)
    useGalleryStore.setState({ sourceGeneration: 12 });
    await useGalleryStore.getState().confirmPendingDelete();
    expect(mockedInvoke).not.toHaveBeenCalledWith("trash_files", expect.anything());
    expect(useGalleryStore.getState().shots).toHaveLength(1);

    // Queue serialization (RS-013): trash waits for in-flight sidecar write before executing
    resetStore([makeShot({ id: "local1" })]);
    useGalleryStore.setState({ sourceGeneration: 15 });
    const events: string[] = [];
    let releaseFlag!: () => void;
    const flagGate = new Promise<void>((resolve) => {
      releaseFlag = resolve;
    });
    mockedInvoke.mockImplementation((cmd) => {
      if (cmd === "set_flag") {
        events.push("flag:start");
        return flagGate.then(() => {
          events.push("flag:end");
          return undefined;
        });
      }
      if (cmd === "trash_files") {
        events.push("trash:start");
        return Promise.resolve({ trashed: ["/photos/local1.ARW"], failed: [] });
      }
      return Promise.resolve(undefined);
    });

    const flagPromise = useGalleryStore.getState().toggleFlagForActive("pick");
    useGalleryStore.setState({
      pendingDeleteShots: [useGalleryStore.getState().shots[0]],
      pendingDeleteResolvedPaths: ["/photos/local1.ARW"],
      pendingDeleteGeneration: 15,
    });
    const trashPromise = useGalleryStore.getState().confirmPendingDelete();

    // Second concurrent confirmPendingDelete is ignored by busy lock (RS-016)
    await useGalleryStore.getState().confirmPendingDelete();

    releaseFlag();
    await Promise.all([flagPromise, trashPromise]);
    expect(events).toEqual(["flag:start", "flag:end", "trash:start"]);
  });

  it("RS-017: ignores hidden selectedIds and blocks culling mutations while loading", async () => {
    const s1 = makeShot({ id: "s1", flag: "pick" });
    const s2 = makeShot({ id: "s2", flag: null });
    resetStore([s1, s2]);
    useGalleryStore.setState({
      layout: "grid",
      statusFilter: "picked",
      activeId: "s1",
      selectedIds: ["s1", "s2"], // s2 is hidden by statusFilter="picked"
    });

    await useGalleryStore.getState().setRatingForActive(4);
    expect(useGalleryStore.getState().shots[0].rating).toBe(4);
    expect(useGalleryStore.getState().shots[1].rating).toBe(0);
    expect(mockedInvoke).toHaveBeenCalledWith("set_rating", {
      paths: ["/photos/s1.ARW"],
      rating: 4,
    });

    // External sidecar update hiding the active shot reconciles activeId & selectedIds immediately
    useGalleryStore.getState().applyExternalSidecar("/photos/s1.ARW", {
      flag: null,
      rating: 4,
      colorLabel: null,
      hasEdits: false,
    });
    expect(useGalleryStore.getState().activeId).toBeNull();
    expect(useGalleryStore.getState().selectedIds).toEqual([]);

    // Loading state blocks culling actions
    resetStore([makeShot({ id: "s1" })]);
    useGalleryStore.setState({ loading: true });
    mockedInvoke.mockClear();
    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(mockedInvoke).not.toHaveBeenCalled();
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();
  });

  it("RS-014 & RS-015 & RS-016 & RS-017: double-failure rollback restores confirmed state, JpgOnly skips hidden RAW undo, opId fences cancel+new delete, grid reconciles selection", async () => {
    // 1. Two consecutive failures on the same field roll back to LAST CONFIRMED state (null), not first failed optimistic ("pick")
    resetStore([makeShot({ id: "s1", flag: null })]);
    let rejectA!: (reason?: unknown) => void;
    let rejectB!: (reason?: unknown) => void;
    const pA = new Promise((_res, rej) => {
      rejectA = rej;
    });
    const pB = new Promise((_res, rej) => {
      rejectB = rej;
    });
    mockedInvoke.mockImplementationOnce(() => pA).mockImplementationOnce(() => pB);

    const opA = useGalleryStore.getState().toggleFlagForActive("pick");
    const opB = useGalleryStore.getState().toggleFlagForActive("reject");
    rejectA(new Error("fail A"));
    await opA;
    // While opB is still in flight, opB's optimistic value ("reject") stands
    expect(useGalleryStore.getState().shots[0].flag).toBe("reject");
    rejectB(new Error("fail B"));
    await opB;
    // After BOTH fail, UI must return to confirmed baseline `null` (never `"pick"`!)
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();
    expect(useGalleryStore.getState().undoStack).toHaveLength(0);

    // 2. RS-015: Editing RAW in SmartPair then switching to JpgOnly must NOT silently write hidden RAW on Undo
    resetStore([makeShot({ id: "raw::s1", primaryPath: "/photos/s1.ARW", flag: null })]);
    mockedInvoke.mockResolvedValueOnce(undefined);
    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().undoStack).toHaveLength(1);
    // Switch to JpgOnly where only an unrelated JPG is visible
    useGalleryStore.setState({
      viewMode: "jpgOnly",
      shots: [makeShot({ id: "std::other", primaryPath: "/photos/other.JPG", flag: null })],
      activeId: "std::other",
      selectedIds: ["std::other"],
    });
    mockedInvoke.mockClear();
    await useGalleryStore.getState().undo();
    expect(mockedInvoke).not.toHaveBeenCalled();

    // 3. RS-016: Cancelling Shot A's delete during saveSettings + starting Shot B's delete cannot let Shot A's confirm delete Shot B
    const shotA = makeShot({ id: "a", primaryPath: "/photos/a.ARW" });
    const shotB = makeShot({ id: "b", primaryPath: "/photos/b.ARW" });
    resetStore([shotA, shotB]);
    await useGalleryStore.getState().requestDeleteForActive();
    const opIdA = useGalleryStore.getState().pendingDeleteOpId;
    expect(opIdA).not.toBeNull();
    // Simulate user cancelling A and opening a new delete modal for B
    useGalleryStore.getState().cancelPendingDelete();
    useGalleryStore.setState({ activeId: "b", selectedIds: ["b"] });
    await useGalleryStore.getState().requestDeleteForActive();
    const opIdB = useGalleryStore.getState().pendingDeleteOpId;
    expect(opIdB).not.toBe(opIdA);
    mockedInvoke.mockClear();
    // Stale confirm callback bound to opIdA must be completely ignored!
    await useGalleryStore.getState().confirmPendingDelete(opIdA);
    expect(mockedInvoke).not.toHaveBeenCalled();
    expect(useGalleryStore.getState().shots).toHaveLength(2);

    // 4. RS-017: Grid layout reconciles selectedIds when flagging hides items under statusFilter="unflagged"
    resetStore([
      makeShot({ id: "g1", flag: null }),
      makeShot({ id: "g2", flag: null }),
      makeShot({ id: "g3", flag: null }),
    ]);
    useGalleryStore.setState({
      layout: "grid",
      statusFilter: "unflagged",
      activeId: "g1",
      selectedIds: ["g1", "g2"],
    });
    mockedInvoke.mockResolvedValueOnce(undefined);
    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().selectedIds).toEqual(["g3"]);
    expect(useGalleryStore.getState().activeId).toBe("g3");
  });
});
