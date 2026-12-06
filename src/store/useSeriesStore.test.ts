import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { SeriesDto, Shot } from "../types/gallery";
import { useGalleryStore } from "./useGalleryStore";
import {
  buildFilmstripEntries,
  findNextSeriesUnitShotId,
  pickSeriesCoverShot,
  useSeriesStore,
} from "./useSeriesStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);

function makeShot(id: string, overrides: Partial<Shot> = {}): Shot {
  return {
    id,
    stem: id,
    displayName: `${id}.ARW`,
    primaryPath: `/shoot/${id}.ARW`,
    previewPath: `/shoot/${id}.JPG`,
    rawFile: {
      path: `/shoot/${id}.ARW`,
      fileName: `${id}.ARW`,
      stem: id,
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

function makeSeries(overrides: Partial<SeriesDto> & { id: string; members: string[] }): SeriesDto {
  return {
    kind: "similar",
    confidence: 1,
    outliers: [],
    tooLong: false,
    confirmed: false,
    orphaned: false,
    nextBoundary: null,
    evOffsets: {},
    ...overrides,
  };
}

describe("useSeriesStore & stack filmstrip projections", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockedInvoke.mockReset();
    mockedInvoke.mockResolvedValue(undefined);
    useSeriesStore.getState().reset();
    useSeriesStore.setState({ generation: 0, blockedGeneration: 0, acceptingEvents: true });
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("picks stack cover shot by pick -> rating -> sharpest -> first", () => {
    const s1 = makeShot("s1");
    const s2 = makeShot("s2");
    const s3 = makeShot("s3", { rating: 2 });
    const s4 = makeShot("s4", { flag: "pick", rating: 1 });
    const ser = makeSeries({
      id: "auto:sharp",
      members: ["/shoot/s1.ARW", "/shoot/s2.ARW", "/shoot/s3.ARW", "/shoot/s4.ARW"],
      sharpestMember: "/shoot/s2.ARW",
    });
    expect(pickSeriesCoverShot([s1, s2], ser).id).toBe("s2");
    expect(pickSeriesCoverShot([s1, s2, s3], ser).id).toBe("s3");
    expect(pickSeriesCoverShot([s1, s2, s3, s4], ser).id).toBe("s4");
  });

  it("invokes split_series_at and merge_series_pair IPC commands cleanly", async () => {
    expect(await useSeriesStore.getState().splitSeriesAt("/shoot/a.ARW", "/shoot/b.ARW")).toBe(
      true,
    );
    expect(mockedInvoke).toHaveBeenCalledWith("split_series_at", {
      leftPath: "/shoot/a.ARW",
      rightPath: "/shoot/b.ARW",
    });

    expect(await useSeriesStore.getState().mergeSeriesPair("/shoot/b.ARW", "/shoot/c.ARW")).toBe(
      true,
    );
    expect(mockedInvoke).toHaveBeenCalledWith("merge_series_pair", {
      leftPath: "/shoot/b.ARW",
      rightPath: "/shoot/c.ARW",
    });
  });

  it("collapses inactive stacks, auto-expands active stack, and respects sizeDesc/expanded", () => {
    const shots = [
      makeShot("a1"),
      makeShot("a2", { flag: "pick" }),
      makeShot("a3", { flag: "reject" }),
      makeShot("solo"),
      makeShot("b1"),
      makeShot("b2"),
    ];
    const serA = makeSeries({
      id: "auto:A",
      members: ["/shoot/a1.ARW", "/shoot/a2.ARW", "/shoot/a3.ARW"],
    });
    const serB = makeSeries({
      id: "auto:B",
      kind: "hdr",
      members: ["/shoot/b1.ARW", "/shoot/b2.ARW"],
    });

    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: true,
      clusterPaths: [],
      series: [serA, serB],
      done: true,
    });
    const { byId, byPath, dismissedIds } = useSeriesStore.getState();

    // Active shot is `solo` -> both A and B collapse into stack cards!
    const collapsed = buildFilmstripEntries(
      shots,
      byId,
      byPath,
      dismissedIds,
      "solo",
      "collapsed",
      "dateAsc",
    );
    expect(collapsed.map((e) => e.kind)).toEqual(["stack", "single", "stack"]);
    const stackA = collapsed[0];
    expect(stackA.kind).toBe("stack");
    if (stackA.kind === "stack") {
      expect(stackA.cover.id).toBe("a2");
      expect(stackA.pickedCount).toBe(1);
      expect(stackA.rejectedCount).toBe(1);
      expect(stackA.openCount).toBe(1);
    }

    // Active shot inside A -> A auto-expands in place, B stays collapsed!
    const activeInA = buildFilmstripEntries(
      shots,
      byId,
      byPath,
      dismissedIds,
      "a2",
      "collapsed",
      "dateAsc",
    );
    expect(activeInA.map((e) => e.kind)).toEqual(["single", "single", "single", "single", "stack"]);

    // In `expanded` mode or `sizeDesc` sort, nothing collapses
    const expanded = buildFilmstripEntries(
      shots,
      byId,
      byPath,
      dismissedIds,
      "solo",
      "expanded",
      "dateAsc",
    );
    expect(expanded.every((e) => e.kind === "single")).toBe(true);

    const bySize = buildFilmstripEntries(
      shots,
      byId,
      byPath,
      dismissedIds,
      "solo",
      "collapsed",
      "sizeDesc",
    );
    expect(bySize.every((e) => e.kind === "single")).toBe(true);
  });

  it("jumps cleanly across series units via Ctrl+Arrow landing on each cover shot", () => {
    const shots = [
      makeShot("a1"),
      makeShot("a2", { flag: "pick" }),
      makeShot("solo"),
      makeShot("b1"),
      makeShot("b2", { rating: 4 }),
    ];
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: true,
      clusterPaths: [],
      series: [
        makeSeries({ id: "auto:A", members: ["/shoot/a1.ARW", "/shoot/a2.ARW"] }),
        makeSeries({ id: "auto:B", members: ["/shoot/b1.ARW", "/shoot/b2.ARW"] }),
      ],
      done: true,
    });
    const { byId, byPath, dismissedIds } = useSeriesStore.getState();

    expect(findNextSeriesUnitShotId(shots, "a1", byId, byPath, dismissedIds, 1)).toBe("solo");
    expect(findNextSeriesUnitShotId(shots, "solo", byId, byPath, dismissedIds, 1)).toBe("b2");
    expect(findNextSeriesUnitShotId(shots, "b1", byId, byPath, dismissedIds, -1)).toBe("solo");
    expect(findNextSeriesUnitShotId(shots, "solo", byId, byPath, dismissedIds, -1)).toBe("a2");
  });

  it("ignores stale series generations and enforces confirmed-set & Shift+R culling rules", async () => {
    const shots = [
      makeShot("h1", { flag: "pick" }),
      makeShot("h2"),
      makeShot("h3"),
    ];
    useGalleryStore.setState({
      sourceMode: "local",
      folderPath: "/shoot",
      shots,
      activeId: "h1",
      selectedIds: ["h1"],
      layout: "loupe",
      undoStack: [],
      redoStack: [],
      settings: {
        ...useGalleryStore.getState().settings,
        language: "en",
        autoAdvance: false,
      },
    });

    // Current generation = 5
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 5,
      replaceAll: true,
      clusterPaths: [],
      series: [
        makeSeries({
          id: "auto:burst",
          members: ["/shoot/h1.ARW", "/shoot/h2.ARW", "/shoot/h3.ARW"],
        }),
      ],
      done: true,
    });
    // Stale generation 4 must be ignored
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 4,
      replaceAll: true,
      clusterPaths: [],
      series: [],
      done: true,
    });
    expect(Object.keys(useSeriesStore.getState().byId)).toEqual(["auto:burst"]);

    // Shift+R (rejectRestOfSeries) rejects only h2 & h3 (keeping h1 picked) in ONE undoable step!
    await useGalleryStore.getState().rejectRestOfSeries();
    expect(useGalleryStore.getState().shots.map((s) => s.flag)).toEqual(["pick", "reject", "reject"]);
    expect(mockedInvoke).toHaveBeenCalledWith("set_flag", {
      paths: ["/shoot/h2.ARW", "/shoot/h3.ARW"],
      flag: "reject",
    });

    // Single Ctrl+Z restores both h2 and h3 cleanly
    await useGalleryStore.getState().undo();
    expect(useGalleryStore.getState().shots.map((s) => s.flag)).toEqual(["pick", null, null]);

    // Now test confirmed HDR set rules: Pick applies to entire set, Reject prompts modal!
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 6,
      replaceAll: true,
      clusterPaths: [],
      series: [
        makeSeries({
          id: "series:hdr:20261130-120000-000-1234",
          kind: "hdr",
          confirmed: true,
          members: ["/shoot/h1.ARW", "/shoot/h2.ARW", "/shoot/h3.ARW"],
        }),
      ],
      done: true,
    });

    // Reject on h2 (confirmed HDR set member) must prompt confirmation modal instead of rejecting
    useGalleryStore.setState({ activeId: "h2", selectedIds: ["h2"] });
    await useGalleryStore.getState().toggleFlagForActive("reject");
    expect(useSeriesStore.getState().pendingSetReject?.shotId).toBe("h2");
    expect(useGalleryStore.getState().shots[1].flag).toBeNull();
    useSeriesStore.getState().setPendingSetReject(null);

    // Pick on h2 applies to ALL 3 confirmed set members
    await useGalleryStore.getState().toggleFlagForActive("pick");
    expect(useGalleryStore.getState().shots.map((s) => s.flag)).toEqual(["pick", "pick", "pick"]);
  });

  it("resets session overrides on folder change and ignores stale events after reset", async () => {
    // Set temporary session overrides
    useSeriesStore.getState().setSessionConfig("street", { cut: 0.48 });
    expect(useSeriesStore.getState().sessionProfile).toBe("street");
    expect(useSeriesStore.getState().sessionOverrides).toEqual({ cut: 0.48 });

    // Starting analysis with resetSession=true clears session overrides and passes resetConfig=true
    mockedInvoke.mockResolvedValueOnce(10);
    await useSeriesStore.getState().startAnalysis("/shoot/a1.ARW", "smartPair", true);
    expect(useSeriesStore.getState().sessionProfile).toBeNull();
    expect(useSeriesStore.getState().sessionOverrides).toBeNull();
    expect(mockedInvoke).toHaveBeenCalledWith("analyze_series", {
      focusPath: "/shoot/a1.ARW",
      viewMode: "smartPair",
      resetConfig: true,
    });

    // Receive valid generation 10 update
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 10,
      replaceAll: true,
      clusterPaths: [],
      series: [makeSeries({ id: "auto:10", members: ["/shoot/a1.ARW", "/shoot/a2.ARW"] })],
      done: false,
    });
    expect(Object.keys(useSeriesStore.getState().byId)).toEqual(["auto:10"]);

    // Resetting (e.g. disabling series or closing Immich) blocks stale generation 10 events
    useSeriesStore.getState().reset();
    useSeriesStore.getState().applyClustersEvent({
      generation: 10,
      clusterSizes: { "/shoot/a1.ARW": 2 },
      totalClusters: 1,
    });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 10,
      replaceAll: true,
      clusterPaths: [],
      series: [makeSeries({ id: "auto:10", members: ["/shoot/a1.ARW", "/shoot/a2.ARW"] })],
      done: true,
    });
    expect(useSeriesStore.getState().byId).toEqual({});
    expect(useSeriesStore.getState().analyzing).toBe(false);

    // Re-enabling starts generation 11 -> accepted cleanly, while late gen 10 stays blocked
    mockedInvoke.mockResolvedValueOnce(11);
    await useSeriesStore.getState().startAnalysis("/shoot/a1.ARW", "smartPair", true);
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 10,
      replaceAll: true,
      clusterPaths: [],
      series: [makeSeries({ id: "auto:stale", members: ["/shoot/a1.ARW", "/shoot/a2.ARW"] })],
      done: true,
    });
    expect(useSeriesStore.getState().byId).toEqual({});

    useSeriesStore.getState().applyUpdatedEvent({
      generation: 11,
      replaceAll: true,
      clusterPaths: [],
      series: [makeSeries({ id: "auto:fresh", members: ["/shoot/a1.ARW", "/shoot/a2.ARW"] })],
      done: true,
    });
    expect(Object.keys(useSeriesStore.getState().byId)).toEqual(["auto:fresh"]);
  });
});
