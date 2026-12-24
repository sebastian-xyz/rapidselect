import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { SeriesDto, Shot } from "../types/gallery";
import { useGalleryStore } from "./useGalleryStore";
import {
  buildFilmstripEntries,
  findNextSeriesUnitShotId,
  pickSeriesCoverShot,
  resolveAllSeriesForShot,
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

  it("invokes split_series_at and merge_series_pair with expectedGeneration and records lastError on failure", async () => {
    useSeriesStore.setState({ generation: 7 });

    expect(await useSeriesStore.getState().splitSeriesAt("/shoot/a.ARW", "/shoot/b.ARW")).toBe(
      true,
    );
    expect(mockedInvoke).toHaveBeenCalledWith("split_series_at", {
      leftPath: "/shoot/a.ARW",
      rightPath: "/shoot/b.ARW",
      expectedGeneration: 7,
    });
    expect(useSeriesStore.getState().lastError).toBeNull();

    mockedInvoke.mockRejectedValueOnce(new Error("not_adjacent"));
    expect(await useSeriesStore.getState().splitSeriesAt("/shoot/a.ARW", "/shoot/c.ARW")).toBe(
      false,
    );
    expect(useSeriesStore.getState().lastError).toBe("not_adjacent");

    expect(await useSeriesStore.getState().mergeSeriesPair("/shoot/b.ARW", "/shoot/c.ARW")).toBe(
      true,
    );
    expect(mockedInvoke).toHaveBeenCalledWith("merge_series_pair", {
      leftPath: "/shoot/b.ARW",
      rightPath: "/shoot/c.ARW",
      expectedGeneration: 7,
    });
    expect(useSeriesStore.getState().lastError).toBeNull();

    mockedInvoke.mockRejectedValueOnce("no_op");
    expect(await useSeriesStore.getState().mergeSeriesPair("/shoot/b.ARW", "/shoot/c.ARW")).toBe(
      false,
    );
    expect(useSeriesStore.getState().lastError).toBe("no_op");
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

  it("cancels pending throttled set_series_config timer on clearSessionConfig, reset, and startAnalysis(resetSession=true) (RS-025)", async () => {
    // 1. clearSessionConfig within 50ms cancels trailing throttled set_series_config
    useSeriesStore.getState().setSessionConfig("street", { cut: 0.4 });
    vi.advanceTimersByTime(10);
    useSeriesStore.getState().setSessionConfig("street", { cut: 0.65 });
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(10);
    useSeriesStore.getState().clearSessionConfig({
      ...useGalleryStore.getState().settings,
      shootingProfile: "landscape",
      seriesOverrides: { cut: 0.25 },
    });
    expect(mockedInvoke).toHaveBeenCalledTimes(2);
    expect(mockedInvoke).toHaveBeenLastCalledWith("set_series_config", {
      profile: "landscape",
      overrides: { cut: 0.25 },
      persist: false,
    });

    vi.advanceTimersByTime(100);
    await Promise.resolve();
    await Promise.resolve();
    expect(mockedInvoke).toHaveBeenCalledTimes(2);

    // 2. reset() within 50ms cancels trailing throttled set_series_config
    mockedInvoke.mockClear();
    useSeriesStore.getState().setSessionConfig("portrait", { cut: 0.3 });
    vi.advanceTimersByTime(10);
    useSeriesStore.getState().setSessionConfig("portrait", { cut: 0.72 });
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(10);
    useSeriesStore.getState().reset();
    vi.advanceTimersByTime(100);
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    // 3. startAnalysis(..., true) within 50ms cancels trailing throttled set_series_config
    mockedInvoke.mockClear();
    useSeriesStore.getState().setSessionConfig("street", { cut: 0.31 });
    vi.advanceTimersByTime(10);
    useSeriesStore.getState().setSessionConfig("street", { cut: 0.79 });
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(10);
    mockedInvoke.mockResolvedValueOnce(12);
    await useSeriesStore.getState().startAnalysis("/shoot/a1.ARW", "smartPair", true);
    vi.advanceTimersByTime(100);

    const setConfigCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "set_series_config");
    expect(setConfigCalls).toHaveLength(1);
    expect(setConfigCalls[0][1]).toEqual({
      profile: "street",
      overrides: { cut: 0.31 },
      persist: false,
    });
  });

  it("clears pendingSetReject immediately on reset and startAnalysis(resetSession=true) (RS-025)", async () => {
    const confirmedHdr = makeSeries({
      id: "series:hdr:20261221-010203-000-0001",
      kind: "hdr",
      confirmed: true,
      members: ["/shoot/h1.ARW", "/shoot/h2.ARW"],
    });

    useSeriesStore.getState().setPendingSetReject({ series: confirmedHdr, shotId: "h2" });
    expect(useSeriesStore.getState().pendingSetReject?.shotId).toBe("h2");

    useSeriesStore.getState().reset();
    expect(useSeriesStore.getState().pendingSetReject).toBeNull();

    useSeriesStore.getState().setPendingSetReject({ series: confirmedHdr, shotId: "h2" });
    expect(useSeriesStore.getState().pendingSetReject?.shotId).toBe("h2");

    let resolveAnalyze!: (gen: number) => void;
    mockedInvoke.mockReturnValueOnce(
      new Promise<number>((resolve) => {
        resolveAnalyze = resolve;
      }),
    );
    const startPromise = useSeriesStore
      .getState()
      .startAnalysis("/shoot/other.ARW", "smartPair", true);

    // Must be cleared synchronously before analyze_series resolves
    expect(useSeriesStore.getState().pendingSetReject).toBeNull();

    resolveAnalyze(15);
    await startPromise;
    expect(useSeriesStore.getState().pendingSetReject).toBeNull();
  });

  it("serializes overlapping set_series_config invokes and clears analyzing on empty done update", async () => {
    let resolveFirst!: () => void;
    mockedInvoke.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          resolveFirst = resolve;
        }),
    );

    // First config call starts in-flight
    useSeriesStore.getState().setSessionConfig("street", { cut: 0.35 });
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    // Trailing timer fires while first invoke is still pending -> must queue, not overlap
    useSeriesStore.getState().setSessionConfig("street", { cut: 0.45 });
    vi.advanceTimersByTime(60);
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    // Another update while first is still pending -> coalesces into latest queued config
    useSeriesStore.getState().setSessionConfig("portrait", { cut: 0.62 });
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    // Resolving first invoke flushes the single latest queued invoke
    resolveFirst();
    await Promise.resolve();
    await Promise.resolve();
    expect(mockedInvoke).toHaveBeenCalledTimes(2);
    expect(mockedInvoke).toHaveBeenLastCalledWith("set_series_config", {
      profile: "portrait",
      overrides: { cut: 0.62 },
      persist: false,
    });

    // Empty done update clears analyzing cleanly
    useSeriesStore.setState({ generation: 3, analyzing: true });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 3,
      replaceAll: false,
      clusterPaths: [],
      series: [],
      done: true,
    });
    expect(useSeriesStore.getState().analyzing).toBe(false);
  });

  it("preserves HDR + Panorama overlays in membershipsByPath and ranks by origin then kind", () => {
    const sharedPath = "/shoot/p1.ARW";
    const autoPano = makeSeries({
      id: "auto:pano",
      kind: "panorama",
      origin: "auto",
      members: [sharedPath, "/shoot/p2.ARW", "/shoot/p3.ARW"],
    });
    const autoHdr = makeSeries({
      id: "auto:hdr",
      kind: "hdr",
      origin: "auto",
      members: [sharedPath, "/shoot/p2.ARW"],
    });

    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: true,
      clusterPaths: [],
      series: [autoPano, autoHdr],
      done: true,
    });

    const state1 = useSeriesStore.getState();
    expect(state1.membershipsByPath[sharedPath].map((r) => r.seriesId)).toEqual([
      "auto:hdr",
      "auto:pano",
    ]);
    // Primary lookup chooses HDR over Panorama when origin is equal
    expect(state1.byPath[sharedPath]?.seriesId).toBe("auto:hdr");

    // manualOverride Panorama beats auto HDR
    const overridePano = makeSeries({
      id: "override:pano",
      kind: "panorama",
      origin: "manualOverride",
      revision: 3,
      members: [sharedPath, "/shoot/p2.ARW"],
    });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 2,
      replaceAll: true,
      clusterPaths: [],
      series: [autoHdr, overridePano],
      done: true,
    });
    expect(useSeriesStore.getState().byPath[sharedPath]?.seriesId).toBe("override:pano");

    // confirmed HDR beats manualOverride Panorama
    const confirmedHdr = makeSeries({
      id: "series:v2:hdr",
      kind: "hdr",
      confirmed: true,
      origin: "confirmed",
      members: [sharedPath, "/shoot/p2.ARW"],
    });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 3,
      replaceAll: true,
      clusterPaths: [],
      series: [autoHdr, overridePano, confirmedHdr],
      done: true,
    });
    const state3 = useSeriesStore.getState();
    expect(state3.byPath[sharedPath]?.seriesId).toBe("series:v2:hdr");
    expect(state3.membershipsByPath[sharedPath].map((r) => r.seriesId)).toEqual([
      "series:v2:hdr",
      "override:pano",
      "auto:hdr",
    ]);
  });

  it("resolveAllSeriesForShot returns primary and overlay in priority order and respects dismissedIds", () => {
    const shot = makeShot("p1");
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: true,
      clusterPaths: [],
      series: [
        makeSeries({
          id: "auto:pano",
          kind: "panorama",
          members: ["/shoot/p1.ARW", "/shoot/p2.ARW"],
        }),
        makeSeries({
          id: "auto:hdr",
          kind: "hdr",
          members: ["/shoot/p1.ARW", "/shoot/p2.ARW"],
        }),
        makeSeries({
          id: "series:confirmed:stack",
          kind: "focusStack",
          confirmed: true,
          members: ["/shoot/p1.ARW", "/shoot/p2.ARW"],
        }),
      ],
      done: true,
    });

    const { byId, membershipsByPath } = useSeriesStore.getState();
    const all = resolveAllSeriesForShot(shot, byId, membershipsByPath, { "auto:pano": true });
    expect(all.map((entry) => [entry.series.id, entry.series.kind, entry.series.confirmed])).toEqual(
      [
        ["series:confirmed:stack", "focusStack", true],
        ["auto:hdr", "hdr", false],
        // Dismissed unconfirmed panorama degrades to "similar"
        ["auto:pano", "similar", false],
      ],
    );
  });

  it("preserves origin and revision across applyUpdatedEvent updates", () => {
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 4,
      replaceAll: true,
      clusterPaths: [],
      series: [
        makeSeries({
          id: "override:1",
          kind: "hdr",
          origin: "manualOverride",
          revision: 7,
          labels: ["hdr", "panorama"],
          scores: { hdr: 0.91, panorama: 0.62, focusStack: null },
          members: ["/shoot/a1.ARW", "/shoot/a2.ARW"],
        }),
      ],
      done: false,
    });

    // Incremental update touching a different cluster keeps existing manualOverride untouched
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 4,
      replaceAll: false,
      clusterPaths: ["/shoot/b1.ARW"],
      series: [
        makeSeries({
          id: "auto:b",
          kind: "similar",
          origin: "auto",
          revision: 1,
          members: ["/shoot/b1.ARW", "/shoot/b2.ARW"],
        }),
      ],
      done: true,
    });

    const stored = useSeriesStore.getState().byId["override:1"];
    expect(stored?.origin).toBe("manualOverride");
    expect(stored?.revision).toBe(7);
    expect(stored?.labels).toEqual(["hdr", "panorama"]);
    expect(stored?.scores?.hdr).toBe(0.91);
    expect(useSeriesStore.getState().membershipsByPath["/shoot/b1.ARW"]?.length).toBe(1);
  });

  it("stores event warnings and clears them on reset and startAnalysis", async () => {
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 2,
      replaceAll: true,
      clusterPaths: [],
      series: [],
      done: true,
      warnings: ["tag collision detected for series:hdr:legacy"],
    });
    expect(useSeriesStore.getState().warnings).toEqual([
      "tag collision detected for series:hdr:legacy",
    ]);

    useSeriesStore.getState().reset();
    expect(useSeriesStore.getState().warnings).toEqual([]);
    expect(useSeriesStore.getState().membershipsByPath).toEqual({});

    useSeriesStore.setState({ acceptingEvents: true });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 3,
      replaceAll: true,
      clusterPaths: [],
      series: [],
      done: true,
      warnings: ["duplicate dto id"],
    });
    expect(useSeriesStore.getState().warnings).toEqual(["duplicate dto id"]);

    mockedInvoke.mockResolvedValueOnce(4);
    await useSeriesStore.getState().startAnalysis(null, "smartPair", false);
    expect(useSeriesStore.getState().warnings).toEqual([]);
    expect(useSeriesStore.getState().membershipsByPath).toEqual({});
  });

  it("surfaces partial writes from SeriesTagMutationResult on confirmSeries and dissolveSeries", async () => {
    mockedInvoke.mockResolvedValueOnce({
      tag: "series:v2:hdr:abc",
      succeededPaths: ["/shoot/h1.ARW"],
      failedPaths: ["/shoot/h2.ARW"],
      warnings: ["legacy tag coexists"],
      errors: ["permission denied on h2.ARW"],
    });

    const tag = await useSeriesStore
      .getState()
      .confirmSeries("hdr", ["/shoot/h1.ARW", "/shoot/h2.ARW"]);
    expect(tag).toBe("series:v2:hdr:abc");
    expect(useSeriesStore.getState().lastError).toBe("permission denied on h2.ARW");
    expect(useSeriesStore.getState().warnings).toContain("legacy tag coexists");
    expect(useSeriesStore.getState().warnings.some((w) => w.includes("1 saved, 1 failed"))).toBe(
      true,
    );

    // Total failure returns null and sets lastError
    mockedInvoke.mockResolvedValueOnce({
      tag: "series:v2:hdr:def",
      succeededPaths: [],
      failedPaths: ["/shoot/h1.ARW"],
      warnings: [],
      errors: ["disk full"],
    });
    expect(await useSeriesStore.getState().confirmSeries("hdr", ["/shoot/h1.ARW"])).toBeNull();
    expect(useSeriesStore.getState().lastError).toBe("disk full");

    // Partial dissolve surfaces warnings and lastError instead of swallowing them
    mockedInvoke.mockResolvedValueOnce({
      tag: "series:v2:hdr:abc",
      succeededPaths: ["/shoot/h1.ARW"],
      failedPaths: ["/shoot/h2.ARW"],
      warnings: [],
      errors: ["readonly sidecar h2.ARW"],
    });
    await useSeriesStore.getState().dissolveSeries("series:v2:hdr:abc");
    expect(useSeriesStore.getState().lastError).toBe("readonly sidecar h2.ARW");
    expect(useSeriesStore.getState().warnings.some((w) => w.includes("1 updated, 1 failed"))).toBe(
      true,
    );

    // Backwards-compatible string return clears lastError
    mockedInvoke.mockResolvedValueOnce("series:hdr:legacy");
    expect(await useSeriesStore.getState().confirmSeries("hdr", ["/shoot/h1.ARW"])).toBe(
      "series:hdr:legacy",
    );
    expect(useSeriesStore.getState().lastError).toBeNull();

    // Rejected dissolve IPC returns false and records lastError instead of rejecting unhandled
    mockedInvoke.mockRejectedValueOnce(new Error("permission denied"));
    expect(await useSeriesStore.getState().dissolveSeries("series:v2:hdr:abc")).toBe(false);
    expect(useSeriesStore.getState().lastError).toBe("permission denied");
  });

  it("merges warnings across incremental replaceAll: false events without dropping earlier warnings", () => {
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: false,
      clusterPaths: [],
      series: [],
      done: false,
      warnings: ["phase A collision warning"],
    });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: false,
      clusterPaths: ["/shoot/p1.ARW"],
      series: [],
      done: false,
      warnings: ["cluster 1 duplicate ID"],
    });
    useSeriesStore.getState().applyUpdatedEvent({
      generation: 1,
      replaceAll: false,
      clusterPaths: ["/shoot/p2.ARW"],
      series: [],
      done: false,
      warnings: [],
    });

    expect(useSeriesStore.getState().warnings).toEqual([
      "phase A collision warning",
      "cluster 1 duplicate ID",
    ]);
  });
});
