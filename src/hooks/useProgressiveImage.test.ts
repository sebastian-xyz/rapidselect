import { describe, expect, it } from "vitest";
import {
  resolveCompareImageKind,
  resolveComparePair,
  stepCompareRightId,
} from "../components/CompareView";
import type { Shot } from "../types/gallery";
import {
  isProgressiveImageError,
  isProgressiveImageReady,
  progressiveCacheKey,
} from "./useProgressiveImage";

function makeShot(id: string): Shot {
  return {
    id,
    stem: id,
    displayName: `${id}.ARW`,
    primaryPath: `/photos/${id}.ARW`,
    previewPath: `/photos/${id}.JPG`,
    rawFile: {
      path: `/photos/${id}.ARW`,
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
  };
}

describe("useProgressiveImage helpers", () => {
  it("builds distinct composite keys for thumb and preview on the same path", () => {
    const path = "/photos/DSC0001.ARW";
    const thumbKey = progressiveCacheKey("thumb", path);
    const previewKey = progressiveCacheKey("preview", path);

    expect(thumbKey).toBe("thumb::/photos/DSC0001.ARW");
    expect(previewKey).toBe("preview::/photos/DSC0001.ARW");
    expect(thumbKey).not.toBe(previewKey);
  });

  it("separates (path, targetKind) readiness so a cached thumb never satisfies preview", () => {
    const path = "/photos/DSC0001.ARW";
    const cache = new Set<string>([progressiveCacheKey("thumb", path)]);

    // Thumb is ready via cache or matching loadedKey
    expect(isProgressiveImageReady(path, "thumb", true, null, cache)).toBe(true);
    expect(
      isProgressiveImageReady(path, "thumb", true, progressiveCacheKey("thumb", path)),
    ).toBe(true);

    // Switching to preview for the exact same path must NOT report ready
    expect(isProgressiveImageReady(path, "preview", true, null, cache)).toBe(false);
    expect(
      isProgressiveImageReady(path, "preview", true, progressiveCacheKey("thumb", path), cache),
    ).toBe(false);

    // A bare path in cacheSet must never satisfy either kind
    const bareCache = new Set<string>([path]);
    expect(isProgressiveImageReady(path, "thumb", true, null, bareCache)).toBe(false);
    expect(isProgressiveImageReady(path, "preview", true, null, bareCache)).toBe(false);

    // Preview becomes ready only once (path, "preview") is loaded or cached
    cache.add(progressiveCacheKey("preview", path));
    expect(isProgressiveImageReady(path, "preview", true, null, cache)).toBe(true);

    // Disabled or null path is never ready
    expect(isProgressiveImageReady(path, "preview", false, null, cache)).toBe(false);
    expect(isProgressiveImageReady(null, "preview", true, null, cache)).toBe(false);
  });

  it("scopes errors to (path, targetKind) so a failed photo never poisons the next photo", () => {
    const pathA = "/photos/A.ARW";
    const pathB = "/photos/B.ARW";
    const failedPreviewA = progressiveCacheKey("preview", pathA);

    expect(isProgressiveImageError(pathA, "preview", true, failedPreviewA)).toBe(true);
    // Failed preview stays non-ready so callers retain strip/thumb fallback
    expect(isProgressiveImageReady(pathA, "preview", true, null)).toBe(false);

    // Switching path or targetKind immediately clears the error
    expect(isProgressiveImageError(pathB, "preview", true, failedPreviewA)).toBe(false);
    expect(isProgressiveImageError(pathA, "thumb", true, failedPreviewA)).toBe(false);
    expect(isProgressiveImageError(pathA, "preview", false, failedPreviewA)).toBe(false);
    expect(isProgressiveImageError(null, "preview", true, failedPreviewA)).toBe(false);
  });

  it("keeps CompareImage on thumb/strip fallback until preview is ready for (path, preview)", () => {
    const path = "/photos/DSC0002.ARW";
    const cache = new Set<string>();

    // Before anything loads, preview falls back to strip
    expect(resolveCompareImageKind("preview", false, path, cache)).toBe("strip");

    // After thumb loads, zooming to preview keeps cached thumb while preview is not ready
    cache.add(progressiveCacheKey("thumb", path));
    const previewReady = isProgressiveImageReady(
      path,
      "preview",
      true,
      progressiveCacheKey("thumb", path),
      cache,
    );
    expect(previewReady).toBe(false);
    expect(resolveCompareImageKind("preview", previewReady, path, cache)).toBe("thumb");

    // Only once preview itself is ready does it switch to preview
    expect(resolveCompareImageKind("preview", true, path, cache)).toBe("preview");
  });
});

describe("CompareView pair & stepping invariants", () => {
  const s1 = makeShot("s1");
  const s2 = makeShot("s2");
  const s3 = makeShot("s3");

  it("returns { null, null } for 0 visible photos", () => {
    expect(resolveComparePair([], null, null)).toEqual({ leftShot: null, rightShot: null });
    expect(resolveComparePair([], "s1", "s2")).toEqual({ leftShot: null, rightShot: null });
    expect(stepCompareRightId([], null, null, 1)).toBeNull();
  });

  it("returns rightShot === null for 1 visible photo (never duplicates leftShot)", () => {
    expect(resolveComparePair([s1], "s1", "s1")).toEqual({ leftShot: s1, rightShot: null });
    expect(resolveComparePair([s1], null, null)).toEqual({ leftShot: s1, rightShot: null });
    expect(stepCompareRightId([s1], "s1", null, 1)).toBeNull();
    expect(stepCompareRightId([s1], "s1", "s1", -1)).toBeNull();
  });

  it("enforces leftShot.id !== rightShot.id for 2 photos even when compareSecondId === activeId", () => {
    const pairA = resolveComparePair([s1, s2], "s1", "s1");
    expect(pairA.leftShot?.id).toBe("s1");
    expect(pairA.rightShot?.id).toBe("s2");

    const pairB = resolveComparePair([s1, s2], "s2", "s2");
    expect(pairB.leftShot?.id).toBe("s2");
    expect(pairB.rightShot?.id).toBe("s1");

    const pairFallback = resolveComparePair([s1, s2], "missing", "s1");
    expect(pairFallback.leftShot?.id).toBe("s1");
    expect(pairFallback.rightShot?.id).toBe("s2");

    // Stepping either direction with only 2 photos never lands on leftShot
    expect(stepCompareRightId([s1, s2], "s1", "s2", 1)).toBe("s2");
    expect(stepCompareRightId([s1, s2], "s1", "s2", -1)).toBe("s2");
    expect(stepCompareRightId([s1, s2], "s2", "s1", 1)).toBe("s1");
    expect(stepCompareRightId([s1, s2], "s2", "s1", -1)).toBe("s1");
  });

  it("resolves nearest distinct neighbor and skips leftShot when stepping across 3 photos", () => {
    const visible = [s1, s2, s3];

    // Left is middle (s2), compareSecondId equals left -> picks neighbor s3
    const pairMid = resolveComparePair(visible, "s2", "s2");
    expect(pairMid.leftShot?.id).toBe("s2");
    expect(pairMid.rightShot?.id).toBe("s3");

    // Left is last (s3), compareSecondId is null -> picks previous neighbor s2
    const pairLast = resolveComparePair(visible, "s3", null);
    expect(pairLast.leftShot?.id).toBe("s3");
    expect(pairLast.rightShot?.id).toBe("s2");

    // Left is middle (s2): stepping right from s1 skips s2 -> s3; stepping left from s3 skips s2 -> s1
    expect(stepCompareRightId(visible, "s2", "s1", 1)).toBe("s3");
    expect(stepCompareRightId(visible, "s2", "s3", -1)).toBe("s1");

    // Clamping at boundaries never lands on leftShot
    expect(stepCompareRightId(visible, "s2", "s3", 1)).toBe("s3");
    expect(stepCompareRightId(visible, "s2", "s1", -1)).toBe("s1");
    expect(stepCompareRightId(visible, "s1", "s2", -1)).toBe("s2");
    expect(stepCompareRightId(visible, "s3", "s2", 1)).toBe("s2");

    // Recovering from a corrupted currentRightId === leftId also avoids leftId
    expect(stepCompareRightId(visible, "s2", "s2", 1)).toBe("s3");
    expect(stepCompareRightId(visible, "s2", "s2", -1)).toBe("s1");
  });
});
