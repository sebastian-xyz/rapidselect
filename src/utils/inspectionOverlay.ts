const OVERLAY_MAX_DIM = 1200;
const MIN_OPAQUE_ALPHA = 16;

/** Returns true when a pixel's alpha channel is opaque enough for clipping, peaking, or histogram analysis. */
export function isPixelOpaqueEnough(alpha: number): boolean {
  return alpha >= MIN_OPAQUE_ALPHA;
}

export interface HistogramBins {
  r: Uint32Array;
  g: Uint32Array;
  b: Uint32Array;
  luma: Uint32Array;
  maxVal: number;
}

/**
 * Computes RGB and luminance histogram bins from RGBA pixel data,
 * ignoring transparent pixels (`alpha < 16`).
 */
export function computeHistogramBins(data: Uint8ClampedArray): HistogramBins {
  const r = new Uint32Array(256);
  const g = new Uint32Array(256);
  const b = new Uint32Array(256);
  const luma = new Uint32Array(256);

  for (let i = 0; i < data.length; i += 4) {
    if (!isPixelOpaqueEnough(data[i + 3])) continue;
    const rv = data[i];
    const gv = data[i + 1];
    const bv = data[i + 2];
    r[rv]++;
    g[gv]++;
    b[bv]++;
    const lv = Math.min(255, Math.max(0, Math.round(0.299 * rv + 0.587 * gv + 0.114 * bv)));
    luma[lv]++;
  }

  // Normalize ignoring extreme clipping spikes (bin 0 and 255)
  let maxVal = 1;
  for (let i = 2; i < 254; i++) {
    if (r[i] > maxVal) maxVal = r[i];
    if (g[i] > maxVal) maxVal = g[i];
    if (b[i] > maxVal) maxVal = b[i];
  }

  return { r, g, b, luma, maxVal };
}

/**
 * Pure pixel-level clipping and Sobel focus-peaking computation.
 * Transparent pixels (`alpha < 16`) are excluded from both clipping and Sobel edges.
 */
export function computeClippingAndPeaking(
  src: Uint8ClampedArray,
  w: number,
  h: number,
  showClipping: boolean,
  showFocusPeaking: boolean,
): Uint8ClampedArray {
  const dst = new Uint8ClampedArray(w * h * 4);

  // Luminance and opacity mask buffers only when focus-peaking is active
  let luma: Float32Array | null = null;
  let opaque: Uint8Array | null = null;
  if (showFocusPeaking) {
    luma = new Float32Array(w * h);
    opaque = new Uint8Array(w * h);
    for (let p = 0, i = 0; p < luma.length; p++, i += 4) {
      if (isPixelOpaqueEnough(src[i + 3])) {
        opaque[p] = 1;
        luma[p] = 0.299 * src[i] + 0.587 * src[i + 1] + 0.114 * src[i + 2];
      }
    }
  }

  if (showClipping) {
    for (let i = 0; i < src.length; i += 4) {
      if (!isPixelOpaqueEnough(src[i + 3])) continue;
      const r = src[i];
      const g = src[i + 1];
      const b = src[i + 2];
      // All-channel clipped highlights -> vivid red; all-channel crushed shadows -> cyan-blue
      if (r >= 253 && g >= 253 && b >= 253) {
        dst[i] = 239;
        dst[i + 1] = 68;
        dst[i + 2] = 68;
        dst[i + 3] = 215;
      } else if (r <= 3 && g <= 3 && b <= 3) {
        dst[i] = 56;
        dst[i + 1] = 189;
        dst[i + 2] = 248;
        dst[i + 3] = 200;
      }
    }
  }

  if (showFocusPeaking && luma && opaque) {
    const threshold = 115;
    for (let y = 1; y < h - 1; y++) {
      const row = y * w;
      for (let x = 1; x < w - 1; x++) {
        const idx = row + x;
        // Skip pixels whose 3x3 neighborhood touches transparent regions to avoid fake border edges
        if (
          !opaque[idx] ||
          !opaque[idx - w - 1] ||
          !opaque[idx - w] ||
          !opaque[idx - w + 1] ||
          !opaque[idx - 1] ||
          !opaque[idx + 1] ||
          !opaque[idx + w - 1] ||
          !opaque[idx + w] ||
          !opaque[idx + w + 1]
        ) {
          continue;
        }
        const tl = luma[idx - w - 1];
        const tc = luma[idx - w];
        const tr = luma[idx - w + 1];
        const ml = luma[idx - 1];
        const mr = luma[idx + 1];
        const bl = luma[idx + w - 1];
        const bc = luma[idx + w];
        const br = luma[idx + w + 1];

        const gx = -tl + tr - 2 * ml + 2 * mr - bl + br;
        const gy = -tl - 2 * tc - tr + bl + 2 * bc + br;
        const mag = Math.abs(gx) + Math.abs(gy);

        if (mag > threshold) {
          const o = idx * 4;
          dst[o] = 52;
          dst[o + 1] = 211;
          dst[o + 2] = 153;
          dst[o + 3] = Math.min(235, Math.round((mag - threshold) * 1.4 + 130));
        }
      }
    }
  }

  return dst;
}

function clearCanvas(canvas: HTMLCanvasElement) {
  const ctx = canvas.getContext("2d");
  if (ctx) ctx.clearRect(0, 0, canvas.width, canvas.height);
}

/**
 * Renders live highlight/shadow clipping (red/cyan) and Sobel focus-peaking (emerald)
 * into `canvas` using a reused offscreen `sampleCanvas`.
 */
export function renderInspectionOverlay(
  img: HTMLImageElement,
  canvas: HTMLCanvasElement,
  sampleCanvas: HTMLCanvasElement,
  showClipping: boolean,
  showFocusPeaking: boolean,
) {
  if (!showClipping && !showFocusPeaking) {
    clearCanvas(canvas);
    return;
  }
  const nw = img.naturalWidth;
  const nh = img.naturalHeight;
  if (!nw || !nh) {
    clearCanvas(canvas);
    return;
  }

  const ratio = Math.min(1, OVERLAY_MAX_DIM / Math.max(nw, nh));
  const w = Math.max(2, Math.round(nw * ratio));
  const h = Math.max(2, Math.round(nh * ratio));
  canvas.width = w;
  canvas.height = h;

  sampleCanvas.width = w;
  sampleCanvas.height = h;
  const sctx = sampleCanvas.getContext("2d", { willReadFrequently: true });
  const ctx = canvas.getContext("2d");
  if (!sctx || !ctx) {
    clearCanvas(canvas);
    return;
  }

  sctx.clearRect(0, 0, w, h);
  sctx.drawImage(img, 0, 0, w, h);
  let src: Uint8ClampedArray;
  try {
    src = sctx.getImageData(0, 0, w, h).data;
  } catch {
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    return;
  }

  const outImg = ctx.createImageData(w, h);
  outImg.data.set(computeClippingAndPeaking(src, w, h, showClipping, showFocusPeaking));
  ctx.putImageData(outImg, 0, 0);
}
