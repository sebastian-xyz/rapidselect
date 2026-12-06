import { describe, expect, it } from "vitest";
import type { Shot } from "../types/gallery";
import {
  enqueueSidecarWrite,
  filterShots,
  pickCompareSecond,
  targetPathsForShot,
} from "./galleryHelpers";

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
      sizeBytes: 30_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    jpgFile: null,
    isPair: false,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 1_700_000_000_000,
    sizeBytes: 30_000_000,
    ...overrides,
  };
}

describe("galleryHelpers", () => {
  it("filters shots by status, minimum stars, color label, and edited state", () => {
    const shots: Shot[] = [
      makeShot({ id: "s1", flag: "pick", rating: 5, colorLabel: "green", hasEdits: true }),
      makeShot({ id: "s2", flag: "pick", rating: 3, colorLabel: "red", hasEdits: false }),
      makeShot({ id: "s3", flag: "reject", rating: 1, colorLabel: "red", hasEdits: false }),
      makeShot({ id: "s4", flag: null, rating: 4, colorLabel: "green", hasEdits: true }),
    ];

    expect(filterShots(shots, "all").map((s) => s.id)).toEqual(["s1", "s2", "s3", "s4"]);
    expect(filterShots(shots, "picked").map((s) => s.id)).toEqual(["s1", "s2"]);
    expect(filterShots(shots, "rejected").map((s) => s.id)).toEqual(["s3"]);
    expect(filterShots(shots, "unflagged").map((s) => s.id)).toEqual(["s4"]);
    expect(filterShots(shots, "all", 4).map((s) => s.id)).toEqual(["s1", "s4"]);
    expect(filterShots(shots, "all", 0, "red").map((s) => s.id)).toEqual(["s2", "s3"]);
    expect(filterShots(shots, "all", 0, null, true).map((s) => s.id)).toEqual(["s1", "s4"]);
    expect(filterShots(shots, "picked", 4, "green", true).map((s) => s.id)).toEqual(["s1"]);
  });

  it("filters shots by series kind and unpicked series state", () => {
    const shots: Shot[] = [
      makeShot({ id: "h1", flag: "pick" }),
      makeShot({ id: "h2" }),
      makeShot({ id: "p1" }),
      makeShot({ id: "p2" }),
      makeShot({ id: "p3" }),
      makeShot({ id: "solo" }),
    ];
    const hdr = {
      id: "auto:hdr",
      kind: "hdr" as const,
      confidence: 0.95,
      members: ["/photos/h1.ARW", "/photos/h2.ARW"],
      outliers: [],
      tooLong: false,
      confirmed: false,
      orphaned: false,
      nextBoundary: null,
      evOffsets: {},
    };
    const pano = {
      id: "auto:pano",
      kind: "panorama" as const,
      confidence: 0.85,
      members: ["/photos/p1.ARW", "/photos/p2.ARW", "/photos/p3.ARW"],
      outliers: [],
      tooLong: false,
      confirmed: false,
      orphaned: false,
      nextBoundary: null,
      evOffsets: {},
    };
    const ctx = {
      byId: { [hdr.id]: hdr, [pano.id]: pano },
      byPath: {
        "/photos/h1.ARW": { seriesId: hdr.id, index: 0, isOutlier: false },
        "/photos/h2.ARW": { seriesId: hdr.id, index: 1, isOutlier: false },
        "/photos/p1.ARW": { seriesId: pano.id, index: 0, isOutlier: false },
        "/photos/p2.ARW": { seriesId: pano.id, index: 1, isOutlier: false },
        "/photos/p3.ARW": { seriesId: pano.id, index: 2, isOutlier: false },
      },
      dismissedIds: {},
    };

    expect(filterShots(shots, "all", 0, null, false, "anySeries", ctx).map((s) => s.id)).toEqual([
      "h1",
      "h2",
      "p1",
      "p2",
      "p3",
    ]);
    expect(filterShots(shots, "all", 0, null, false, "hdr", ctx).map((s) => s.id)).toEqual([
      "h1",
      "h2",
    ]);
    expect(filterShots(shots, "all", 0, null, false, "panorama", ctx).map((s) => s.id)).toEqual([
      "p1",
      "p2",
      "p3",
    ]);
    expect(
      filterShots(shots, "all", 0, null, false, "unpickedSeries", ctx).map((s) => s.id),
    ).toEqual(["p1", "p2", "p3"]);
  });

  it("resolves sidecar target paths for local pairs and keeps Immich strictly on primary RAW", () => {
    const localPair = makeShot({
      id: "pair1",
      isPair: true,
      jpgFile: {
        path: "/photos/pair1.JPG",
        fileName: "pair1.JPG",
        stem: "pair1",
        ext: "JPG",
        kind: "standard",
        sizeBytes: 5_000_000,
        modifiedMs: 1_700_000_000_000,
      },
    });
    expect(targetPathsForShot(localPair, false)).toEqual(["/photos/pair1.ARW"]);
    expect(targetPathsForShot(localPair, true)).toEqual([
      "/photos/pair1.ARW",
      "/photos/pair1.JPG",
    ]);

    const immichPair = makeShot({
      id: "pair::immich://11111111-1111-1111-1111-111111111111",
      primaryPath: "immich://11111111-1111-1111-1111-111111111111",
      previewPath: "immich://22222222-2222-2222-2222-222222222222",
      isPair: true,
      jpgFile: {
        path: "immich://22222222-2222-2222-2222-222222222222",
        fileName: "pair1.JPG",
        stem: "pair1",
        ext: "JPG",
        kind: "standard",
        sizeBytes: 5_000_000,
        modifiedMs: 1_700_000_000_000,
      },
    });
    expect(targetPathsForShot(immichPair, true)).toEqual([
      "immich://11111111-1111-1111-1111-111111111111",
    ]);
  });

  it("picks the right neighbor for compare mode and wraps on the last shot", () => {
    const shots = [makeShot({ id: "a" }), makeShot({ id: "b" }), makeShot({ id: "c" })];
    expect(pickCompareSecond(shots, "a")).toBe("b");
    expect(pickCompareSecond(shots, "c")).toBe("a");
    expect(pickCompareSecond([shots[0]], "a")).toBeNull();
    expect(pickCompareSecond(shots, null)).toBeNull();
  });

  it("serializes queued sidecar writes in FIFO order and recovers after failures", async () => {
    const events: string[] = [];
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => {
      releaseFirst = resolve;
    });

    const p1 = enqueueSidecarWrite(async () => {
      events.push("start-1");
      await firstGate;
      events.push("end-1");
      return 1;
    });

    const p2 = enqueueSidecarWrite(async () => {
      events.push("fail-2");
      throw new Error("disk error");
    });

    const p3 = enqueueSidecarWrite(async () => {
      events.push("run-3");
      return 3;
    });

    // Give microtasks a tick so p1 starts while p2/p3 wait behind it
    await Promise.resolve();
    expect(events).toEqual(["start-1"]);

    releaseFirst();
    await expect(p1).resolves.toBe(1);
    await expect(p2).rejects.toThrow("disk error");
    await expect(p3).resolves.toBe(3);
    expect(events).toEqual(["start-1", "end-1", "fail-2", "run-3"]);
  });
});
