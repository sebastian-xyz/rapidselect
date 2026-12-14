import { describe, expect, it } from "vitest";
import type { Shot } from "../types/gallery";
import {
  resolveComparePair,
  resolveEffectiveRightIndex,
  stepCompareRightId,
} from "./CompareView";
import {
  computeActualOneToOneScale,
  computeZoomPercentage,
  computeZoomToggleScale,
} from "./LoupeView";

function makeShot(id: string): Shot {
  return {
    id,
    stem: id,
    displayName: `${id}.ARW`,
    primaryPath: `/photos/${id}.ARW`,
    previewPath: `/photos/${id}.JPG`,
    isPair: false,
    rawFile: {
      path: `/photos/${id}.ARW`,
      fileName: `${id}.ARW`,
      stem: id,
      ext: "ARW",
      kind: "raw",
      sizeBytes: 1024,
      modifiedMs: 0,
    },
    jpgFile: null,
    sizeBytes: 1024,
    modifiedMs: 0,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
  };
}

describe("LoupeView exact 1:1 zoom ratio helpers (RS-068)", () => {
  it("keeps true native-to-fit scale below 1.5 and above 6 without false 100% clamping", () => {
    const lowRatio = computeActualOneToOneScale(1200, 1000);
    expect(lowRatio).toBeCloseTo(1.2, 5);
    expect(computeZoomToggleScale(lowRatio)).toBeCloseTo(1.2, 5);
    expect(computeZoomPercentage(lowRatio, lowRatio)).toBe(100);
    // Old clamped 1.5x zoom on a 1.2x image is honestly 125%, not 100%
    expect(computeZoomPercentage(1.5, lowRatio)).toBe(125);

    const highRatio = computeActualOneToOneScale(8000, 1000);
    expect(highRatio).toBeCloseTo(8.0, 5);
    expect(computeZoomToggleScale(highRatio)).toBeCloseTo(8.0, 5);
    expect(computeZoomPercentage(highRatio, highRatio)).toBe(100);
    // Old clamped 6x zoom on an 8x image is honestly 75%, not 100%
    expect(computeZoomPercentage(6, highRatio)).toBe(75);
  });

  it("reports honest zoom percentages for images smaller than viewport and extreme ratios", () => {
    const smallRatio = computeActualOneToOneScale(800, 1000);
    expect(smallRatio).toBeCloseTo(0.8, 5);
    expect(computeZoomPercentage(1, smallRatio)).toBe(125);
    expect(computeZoomToggleScale(smallRatio)).toBe(2);
    expect(computeZoomPercentage(2, smallRatio)).toBe(250);

    const hugeRatio = computeActualOneToOneScale(20000, 1000);
    expect(hugeRatio).toBe(20);
    expect(computeZoomToggleScale(hugeRatio)).toBe(16);
    expect(computeZoomPercentage(16, hugeRatio)).toBe(80);
  });

  it("falls back safely when dimensions are zero or non-finite", () => {
    expect(computeActualOneToOneScale(0, 1000)).toBe(2.2);
    expect(computeActualOneToOneScale(1000, 0)).toBe(2.2);
    expect(computeActualOneToOneScale(Number.NaN, 1000, 1.5)).toBe(1.5);
  });
});

describe("CompareView fallback index helpers (RS-068)", () => {
  it("steps relative to the displayed fallback right shot when rightId is stale", () => {
    const visible = [makeShot("A"), makeShot("B"), makeShot("C"), makeShot("D")];

    const pair = resolveComparePair(visible, "B", "stale-id");
    expect(pair.leftShot?.id).toBe("B");
    expect(pair.rightShot?.id).toBe("C");

    const { candidates, effectiveRightIdx } = resolveEffectiveRightIndex(visible, "B", "stale-id");
    expect(candidates.map((s) => s.id)).toEqual(["A", "C", "D"]);
    expect(effectiveRightIdx).toBe(1);

    // Stepping +1 from displayed fallback C must reach D (not stay at C)
    expect(stepCompareRightId(visible, "B", "stale-id", 1)).toBe("D");
    // Stepping -1 from displayed fallback C must reach A
    expect(stepCompareRightId(visible, "B", "stale-id", -1)).toBe("A");
  });

  it("falls back to leftIdx - 1 when left shot is at the end of the list", () => {
    const visible = [makeShot("A"), makeShot("B"), makeShot("C")];
    const { candidates, effectiveRightIdx } = resolveEffectiveRightIndex(visible, "C", "missing");
    expect(candidates.map((s) => s.id)).toEqual(["A", "B"]);
    expect(effectiveRightIdx).toBe(1);
    expect(stepCompareRightId(visible, "C", "missing", -1)).toBe("A");
    expect(stepCompareRightId(visible, "C", "missing", 1)).toBe("B");
  });

  it("handles single-shot and empty lists without bogus right indices", () => {
    const single = [makeShot("only")];
    expect(resolveComparePair(single, "only", "stale")).toEqual({
      leftShot: single[0],
      rightShot: null,
    });
    expect(resolveEffectiveRightIndex(single, "only", "stale")).toEqual({
      candidates: [],
      effectiveRightIdx: -1,
    });
    expect(stepCompareRightId(single, "only", "stale", 1)).toBeNull();
    expect(stepCompareRightId([], null, null, 1)).toBeNull();
  });
});
