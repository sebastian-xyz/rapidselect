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
    immichSyncingMetadata: false,
    shots,
    loading: false,
    error: null,
    toast: null,
    statusFilter: "all",
    minRating: 0,
    colorFilter: null,
    editedOnly: false,
    layout: "loupe",
    activeId: shots[0]?.id ?? null,
    selectedIds: shots[0] ? [shots[0].id] : [],
    compareSecondId: shots[1]?.id ?? null,
    pendingDeleteShots: [],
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
});
