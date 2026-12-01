const OVERLAY_MAX_DIM = 1200;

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
    const ctx = canvas.getContext("2d");
    if (ctx) ctx.clearRect(0, 0, canvas.width, canvas.height);
    return;
  }
  const nw = img.naturalWidth;
  const nh = img.naturalHeight;
  if (!nw || !nh) return;

  const ratio = Math.min(1, OVERLAY_MAX_DIM / Math.max(nw, nh));
  const w = Math.max(2, Math.round(nw * ratio));
  const h = Math.max(2, Math.round(nh * ratio));
  canvas.width = w;
  canvas.height = h;

  sampleCanvas.width = w;
  sampleCanvas.height = h;
  const sctx = sampleCanvas.getContext("2d", { willReadFrequently: true });
  const ctx = canvas.getContext("2d");
  if (!sctx || !ctx) return;

  sctx.drawImage(img, 0, 0, w, h);
  let src: Uint8ClampedArray;
  try {
    src = sctx.getImageData(0, 0, w, h).data;
  } catch {
    return;
  }

  const outImg = ctx.createImageData(w, h);
  const dst = outImg.data;

  // Luminance buffer only when focus-peaking is active
  let luma: Float32Array | null = null;
  if (showFocusPeaking) {
    luma = new Float32Array(w * h);
    for (let p = 0, i = 0; p < luma.length; p++, i += 4) {
      luma[p] = 0.299 * src[i] + 0.587 * src[i + 1] + 0.114 * src[i + 2];
    }
  }

  if (showClipping) {
    for (let i = 0; i < src.length; i += 4) {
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

  if (showFocusPeaking && luma) {
    const threshold = 115;
    for (let y = 1; y < h - 1; y++) {
      const row = y * w;
      for (let x = 1; x < w - 1; x++) {
        const idx = row + x;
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

  ctx.putImageData(outImg, 0, 0);
}
