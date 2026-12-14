import { describe, expect, it } from "vitest";
import {
  computeClippingAndPeaking,
  computeHistogramBins,
  isPixelOpaqueEnough,
} from "./inspectionOverlay";

describe("inspectionOverlay alpha handling (RS-069)", () => {
  it("treats pixels with alpha < 16 as transparent and >= 16 as opaque enough", () => {
    expect(isPixelOpaqueEnough(0)).toBe(false);
    expect(isPixelOpaqueEnough(15)).toBe(false);
    expect(isPixelOpaqueEnough(16)).toBe(true);
    expect(isPixelOpaqueEnough(255)).toBe(true);
  });

  it("excludes transparent RGBA pixels from clipping while marking opaque black and white", () => {
    // 2x2 image:
    // (0,0) transparent black (0,0,0,0)
    // (1,0) semi-transparent white (255,255,255,10)
    // (0,1) opaque black (0,0,0,255)
    // (1,1) opaque white (255,255,255,255)
    const src = new Uint8ClampedArray([
      0, 0, 0, 0,
      255, 255, 255, 10,
      0, 0, 0, 255,
      255, 255, 255, 255,
    ]);

    const dst = computeClippingAndPeaking(src, 2, 2, true, false);

    // Transparent black must not be flagged as crushed shadow clipping
    expect(Array.from(dst.slice(0, 4))).toEqual([0, 0, 0, 0]);
    // Semi-transparent white (< 16 alpha) must not be flagged as highlight clipping
    expect(Array.from(dst.slice(4, 8))).toEqual([0, 0, 0, 0]);
    // Opaque black -> cyan shadow clipping
    expect(Array.from(dst.slice(8, 12))).toEqual([56, 189, 248, 200]);
    // Opaque white -> red highlight clipping
    expect(Array.from(dst.slice(12, 16))).toEqual([239, 68, 68, 215]);
  });

  it("does not trigger fake Sobel focus-peaking edges against transparent borders", () => {
    // 3x3 image: center and right are opaque white; left column is transparent black
    const src = new Uint8ClampedArray([
      0, 0, 0, 0,     255, 255, 255, 255, 255, 255, 255, 255,
      0, 0, 0, 0,     255, 255, 255, 255, 255, 255, 255, 255,
      0, 0, 0, 0,     255, 255, 255, 255, 255, 255, 255, 255,
    ]);

    const dst = computeClippingAndPeaking(src, 3, 3, false, true);
    // Center pixel (index 4 -> byte offset 16) touches transparent neighbors and must remain clear
    expect(Array.from(dst.slice(16, 20))).toEqual([0, 0, 0, 0]);
  });

  it("excludes transparent pixels from RGB and luminance histogram bins", () => {
    const data = new Uint8ClampedArray([
      0, 0, 0, 0,          // ignored transparent black
      255, 255, 255, 0,    // ignored transparent white
      0, 0, 0, 15,         // ignored low-alpha black
      0, 0, 0, 255,        // counted opaque black
      255, 255, 255, 255,  // counted opaque white
      100, 150, 200, 255,  // counted mid-tone
    ]);

    const bins = computeHistogramBins(data);

    expect(bins.r[0]).toBe(1);
    expect(bins.g[0]).toBe(1);
    expect(bins.b[0]).toBe(1);
    expect(bins.luma[0]).toBe(1);

    expect(bins.r[255]).toBe(1);
    expect(bins.g[255]).toBe(1);
    expect(bins.b[255]).toBe(1);
    expect(bins.luma[255]).toBe(1);

    expect(bins.r[100]).toBe(1);
    expect(bins.g[150]).toBe(1);
    expect(bins.b[200]).toBe(1);
    expect(bins.maxVal).toBe(1);
  });
});
