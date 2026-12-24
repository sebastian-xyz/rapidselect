import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { X } from "lucide-react";
import { useGalleryStore, useVisibleShots } from "../store/useGalleryStore";
import { useT } from "../i18n";
import { computeHistogramBins } from "../utils/inspectionOverlay";
import { formatBytes, IMMICH_PATH_PREFIX, isImmichPath, mediaUrl, type ExifInfo } from "../types/gallery";

function clearHistogramCanvas(canvas: HTMLCanvasElement | null) {
  if (!canvas) return;
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  ctx.fillStyle = "#0e0e11";
  ctx.fillRect(0, 0, canvas.width, canvas.height);
}

export function InfoOverlay() {
  const t = useT();
  const activeId = useGalleryStore((s) => s.activeId);
  const toggleInfo = useGalleryStore((s) => s.toggleInfo);

  const visible = useVisibleShots();
  const shot = visible.find((s) => s.id === activeId) ?? null;

  const [exif, setExif] = useState<ExifInfo | null>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const sampleCanvasRef = useRef<HTMLCanvasElement | null>(null);

  useEffect(() => {
    if (!shot) {
      setExif(null);
      return;
    }
    let cancelled = false;
    invoke<ExifInfo>("get_exif_info", { path: shot.primaryPath })
      .then(async (info) => {
        if (!cancelled && !info.camera && !info.aperture && shot.previewPath !== shot.primaryPath) {
          const fallback = await invoke<ExifInfo>("get_exif_info", { path: shot.previewPath });
          if (!cancelled) setExif(fallback);
        } else if (!cancelled) {
          setExif(info);
        }
      })
      .catch(() => {
        if (!cancelled) setExif(null);
      });

    return () => {
      cancelled = true;
    };
  }, [shot]);

  // Compute live RGB histogram from fast thumbnail
  const shotId = shot?.id ?? null;
  const previewPath = shot?.previewPath ?? null;
  useEffect(() => {
    const canvas = canvasRef.current;
    // Always clear previous histogram immediately when shot changes or disappears
    clearHistogramCanvas(canvas);
    if (!shotId || !previewPath || !canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    let cancelled = false;
    const img = new Image();
    img.crossOrigin = "anonymous";
    img.onerror = () => {
      if (!cancelled) {
        clearHistogramCanvas(canvas);
      }
    };
    img.onload = () => {
      if (cancelled) return;
      if (!sampleCanvasRef.current) {
        sampleCanvasRef.current = document.createElement("canvas");
      }
      const sample = sampleCanvasRef.current;
      const w = 160;
      const h = Math.max(1, Math.round((img.height / Math.max(1, img.width)) * w));
      sample.width = w;
      sample.height = h;
      const sctx = sample.getContext("2d", { willReadFrequently: true });
      if (!sctx) {
        clearHistogramCanvas(canvas);
        return;
      }
      sctx.clearRect(0, 0, w, h);
      sctx.drawImage(img, 0, 0, w, h);

      let data: Uint8ClampedArray;
      try {
        data = sctx.getImageData(0, 0, w, h).data;
      } catch {
        clearHistogramCanvas(canvas);
        return;
      }

      const { r, g, b, maxVal } = computeHistogramBins(data);

      const cw = canvas.width;
      const ch = canvas.height;
      ctx.clearRect(0, 0, cw, ch);
      ctx.fillStyle = "#0e0e11";
      ctx.fillRect(0, 0, cw, ch);

      const drawChannel = (bins: Uint32Array, fill: string) => {
        ctx.fillStyle = fill;
        ctx.beginPath();
        ctx.moveTo(0, ch);
        for (let i = 0; i < 256; i++) {
          const x = (i / 255) * cw;
          const y = ch - Math.min(1, bins[i] / maxVal) * (ch - 4);
          ctx.lineTo(x, y);
        }
        ctx.lineTo(cw, ch);
        ctx.closePath();
        ctx.fill();
      };

      ctx.globalCompositeOperation = "screen";
      drawChannel(r, "rgba(239, 68, 68, 0.55)");
      drawChannel(g, "rgba(34, 197, 94, 0.55)");
      drawChannel(b, "rgba(59, 130, 246, 0.55)");
      ctx.globalCompositeOperation = "source-over";
    };
    img.src = mediaUrl("thumb", previewPath);

    return () => {
      cancelled = true;
      img.onload = null;
      img.onerror = null;
      img.src = "";
    };
  }, [shotId, previewPath]);

  if (!shot) return null;

  const rows: [string, string | null][] = [
    [t("infoCamera"), exif?.camera ?? null],
    [t("infoLens"), exif?.lens ?? null],
    [
      t("infoExposure"),
      [exif?.focalLength, exif?.aperture, exif?.shutterSpeed, exif?.iso]
        .filter(Boolean)
        .join(" · ") || null,
    ],
    [t("infoDateTaken"), exif?.dateTaken ?? null],
    [
      t("infoResolution"),
      exif?.width && exif?.height ? `${exif.width} × ${exif.height}` : null,
    ],
    [t("infoSize"), formatBytes(shot.sizeBytes)],
    [t("infoRawFile"), shot.rawFile?.fileName ?? null],
    [t("infoJpgFile"), shot.jpgFile?.fileName ?? null],
  ];

  return (
    <aside className="w-72 shrink-0 bg-[var(--ui-panel)] border-l border-[var(--ui-border)] p-3.5 flex flex-col gap-3 text-xs text-[var(--ui-text)] overflow-y-auto">
      <div className="flex items-center justify-between">
        <span className="font-semibold text-[var(--ui-text)] tracking-wide uppercase text-[11px]">
          {t("infoHeading")}
        </span>
        <button
          type="button"
          onClick={toggleInfo}
          aria-label={t("close")}
          title={t("close")}
          className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] cursor-pointer"
        >
          <X className="w-3.5 h-3.5" />
        </button>
      </div>

      {/* Live RGB Histogram */}
      <div className="rounded-lg overflow-hidden border border-[var(--ui-border)] bg-[#0e0e11]">
        <canvas
          ref={canvasRef}
          width={256}
          height={84}
          role="img"
          aria-label={`${t("infoHeading")}: ${shot.displayName}`}
          className="w-full h-[84px] block"
        />
      </div>

      <div className="space-y-2">
        {rows.map(([label, value]) =>
          value ? (
            <div key={label} className="flex flex-col gap-0.5">
              <span className="text-[10px] uppercase tracking-wider text-[var(--ui-text-muted)]">{label}</span>
              <span className="text-[var(--ui-text)] font-mono text-[11px] break-all">{value}</span>
            </div>
          ) : null,
        )}
      </div>

      <div className="mt-auto pt-3 border-t border-[var(--ui-border)] text-[10px] text-[var(--ui-text-muted)] space-y-1">
        {isImmichPath(shot.primaryPath) ? (
          <>
            <p className="font-semibold uppercase tracking-wider">{t("infoImmichMetaHeading")}</p>
            <p className="font-mono break-all">
              {shot.primaryPath.slice(IMMICH_PATH_PREFIX.length)}
            </p>
          </>
        ) : (
          <>
            <p className="font-semibold uppercase tracking-wider">Sidecar (.rrdata)</p>
            <p className="font-mono break-all">{shot.primaryPath}.rrdata</p>
          </>
        )}
      </div>
    </aside>
  );
}
