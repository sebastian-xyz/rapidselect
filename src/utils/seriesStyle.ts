import type { TranslationKey } from "../i18n";
import type { SeriesBoundary, SeriesKind } from "../types/gallery";

export interface SeriesVisualStyle {
  border: string;
  stackBack1: string;
  stackBack2: string;
  bar: string;
  pill: string;
  text: string;
  labelKey: TranslationKey;
  shortTag: string;
}

export function getSeriesStyle(kind: SeriesKind): SeriesVisualStyle {
  switch (kind) {
    case "hdr":
      return {
        border: "border-amber-400",
        stackBack1: "border-amber-400/35",
        stackBack2: "border-amber-400/55",
        bar: "bg-amber-400",
        pill: "bg-amber-500/20 border-amber-400/60 text-amber-300",
        text: "text-amber-300",
        labelKey: "seriesKindHdr",
        shortTag: "HDR",
      };
    case "focusStack":
      return {
        border: "border-violet-400",
        stackBack1: "border-violet-400/35",
        stackBack2: "border-violet-400/55",
        bar: "bg-violet-400",
        pill: "bg-violet-500/20 border-violet-400/60 text-violet-300",
        text: "text-violet-300",
        labelKey: "seriesKindFocusStack",
        shortTag: "Stack",
      };
    case "panorama":
      return {
        border: "border-sky-400",
        stackBack1: "border-sky-400/35",
        stackBack2: "border-sky-400/55",
        bar: "bg-sky-400",
        pill: "bg-sky-500/20 border-sky-400/60 text-sky-300",
        text: "text-sky-300",
        labelKey: "seriesKindPanorama",
        shortTag: "Pano",
      };
    default:
      return {
        border: "border-teal-400",
        stackBack1: "border-teal-400/35",
        stackBack2: "border-teal-400/55",
        bar: "bg-teal-400",
        pill: "bg-teal-500/20 border-teal-400/50 text-teal-300",
        text: "text-teal-300",
        labelKey: "seriesKindSimilar",
        shortTag: "",
      };
  }
}

export function formatEvOffset(ev: number): string {
  if (Math.abs(ev) < 0.05) return "0 EV";
  const sign = ev > 0 ? "+" : "−";
  return `${sign}${Math.abs(ev).toFixed(1)} EV`;
}

export function formatBoundaryTooltip(
  boundary: SeriesBoundary | null,
  cut: number,
  t: (k: TranslationKey) => string,
): string | undefined {
  if (!boundary) return undefined;
  if (boundary.kind === "timeGap") {
    const secs = boundary.seconds >= 10 ? Math.round(boundary.seconds) : Number(boundary.seconds.toFixed(1));
    return `${t("seriesBoundaryTimeGap")} ${secs} s`;
  }
  return `${t("seriesBoundaryDistance")} ${boundary.height.toFixed(2)} · ${t("seriesBoundarySensitivity")} ${cut.toFixed(2)}`;
}
