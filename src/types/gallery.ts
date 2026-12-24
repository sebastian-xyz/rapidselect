export type ImageFlag = "pick" | "reject";
export type MediaKind = "raw" | "standard";
export type ViewMode = "smartPair" | "rawOnly" | "jpgOnly" | "allSeparate";
export type SortBy = "nameAsc" | "nameDesc" | "dateAsc" | "dateDesc" | "sizeDesc";
export type StatusFilter = "all" | "picked" | "unflagged" | "rejected";
export type LayoutMode = "loupe" | "grid" | "compare";
export type ColorLabel = "red" | "yellow" | "green" | "blue" | "purple";

export interface MediaFile {
  path: string;
  fileName: string;
  stem: string;
  ext: string;
  kind: MediaKind;
  sizeBytes: number;
  modifiedMs: number;
}

export interface Shot {
  id: string;
  stem: string;
  displayName: string;
  primaryPath: string;
  previewPath: string;
  rawFile: MediaFile | null;
  jpgFile: MediaFile | null;
  isPair: boolean;
  flag: ImageFlag | null;
  rating: number;
  colorLabel: string | null;
  hasEdits: boolean;
  modifiedMs: number;
  sizeBytes: number;
  rawSummary?: SidecarSummary | null;
  jpgSummary?: SidecarSummary | null;
}

export interface SidecarSummary {
  flag: ImageFlag | null;
  rating: number;
  colorLabel: string | null;
  hasEdits: boolean;
  seriesTags?: string[];
}

export type ShootingProfile = "general" | "landscape" | "portrait" | "street";
export type FilmstripStackMode = "collapsed" | "expanded";
export type SeriesKind = "similar" | "hdr" | "focusStack" | "panorama";
export type SeriesOrigin = "auto" | "manualOverride" | "confirmed";
export type SeriesFilter =
  | "all"
  | "anySeries"
  | "hdr"
  | "focusStack"
  | "panorama"
  | "unpickedSeries";

export interface SeriesScores {
  hdr?: number | null;
  focusStack?: number | null;
  panorama?: number | null;
}

export interface SeriesTagMutationResult {
  tag: string;
  succeededPaths: string[];
  failedPaths: string[];
  warnings: string[];
  errors: string[];
}

export interface SeriesWeights {
  visual: number;
  color: number;
  time: number;
  settings: number;
}

export interface SeriesOverrides {
  maxGapS?: number;
  patience?: number;
  weights?: SeriesWeights;
  cut?: number;
  maxShift?: number;
  detectHdr?: boolean;
  detectFocusStack?: boolean;
  detectPanorama?: boolean;
  panoGraphEnabled?: boolean;
}

export interface SeriesConfig {
  profile: ShootingProfile;
  maxGapS: number;
  patience: number;
  weights: SeriesWeights;
  cut: number;
  maxShift: number;
  bridgePenalty: number;
  linkageSample: number;
  maxSeriesLen: number;
  detectHdr: boolean;
  detectFocusStack: boolean;
  detectPanorama: boolean;
  panoGraphEnabled?: boolean;
  hdrMinEv: number;
  stackMinOwners: number;
}

export type SeriesBoundary =
  | { kind: "timeGap"; seconds: number }
  | { kind: "distance"; height: number };

export interface SeriesDto {
  id: string;
  kind: SeriesKind;
  confidence: number;
  members: string[];
  outliers: string[];
  tooLong: boolean;
  confirmed: boolean;
  orphaned: boolean;
  nextBoundary: SeriesBoundary | null;
  evOffsets: Record<string, number>;
  sharpestMember?: string | null;
  sharpnessScores?: Record<string, number>;
  memberShifts?: Record<string, [number, number]>;
  origin?: SeriesOrigin;
  revision?: number;
  labels?: SeriesKind[];
  scores?: SeriesScores;
}

export interface SeriesClustersEvent {
  generation: number;
  clusterSizes: Record<string, number>;
  totalClusters: number;
}

export interface SeriesUpdatedEvent {
  generation: number;
  replaceAll: boolean;
  clusterPaths: string[];
  series: SeriesDto[];
  done: boolean;
  warnings?: string[];
}

export interface ExifInfo {
  orientation: number;
  camera: string | null;
  lens: string | null;
  focalLength: string | null;
  aperture: string | null;
  shutterSpeed: string | null;
  iso: string | null;
  dateTaken: string | null;
  width: number | null;
  height: number | null;
}

export interface RecentFolder {
  path: string;
  lastStem: string | null;
  lastShotId?: string | null;
  lastOpenedMs: number;
}

export type UiTheme = "dark" | "light";

export interface AppSettings {
  rapidrawCommand: string | null;
  defaultViewMode: ViewMode;
  syncJpgSidecar: boolean;
  enableXmpSync: boolean;
  autoAdvance: boolean;
  confirmDelete: boolean;
  includeSubfolders: boolean;
  language: string;
  theme: UiTheme;
  recentFolders: RecentFolder[];
  immichUrl?: string | null;
  immichAllowInvalidCerts?: boolean;
  seriesEnabled?: boolean;
  shootingProfile?: ShootingProfile;
  seriesOverrides?: SeriesOverrides;
  filmstripStackMode?: FilmstripStackMode;
  shootingProfileAsked?: boolean;
}

export interface ImmichConfigStatus {
  serverUrl: string;
  allowInvalidCerts: boolean;
  hasApiKey: boolean;
  apiKeyPreview: string | null;
  configured: boolean;
}

export interface ImmichConnectionInfo {
  version: string;
  userId: string;
  userName: string;
  userEmail: string;
}

export interface ImmichAlbum {
  id: string;
  albumName: string;
  assetCount: number;
  albumThumbnailAssetId: string | null;
  startDate: string | null;
  endDate: string | null;
  shared: boolean;
}

export interface ImmichTimelineBucket {
  timeBucket: string;
  count: number;
}

export type ImmichSourceFilter =
  | { kind: "album"; albumId: string; albumName: string }
  | { kind: "timelineMonth"; timeBucket: string; label: string }
  | { kind: "notInAlbum"; label?: string };

export interface SaveImmichConfigResponse {
  status: ImmichConfigStatus;
  sessionReset: boolean;
}

export interface ImmichMetadataUpdate {
  path: string;
  summary: SidecarSummary;
}

export interface ImmichAlbumActionResult {
  succeededPaths: string[];
  failedPaths: string[];
  succeededCount: number;
  failedCount: number;
  errors: string[];
}

export type BatchAction = "copy" | "move" | "symlink";

export interface BatchResult {
  processed: number;
  sidecarsProcessed: number;
  skipped: number;
  targetDir: string;
  succeededPaths?: string[];
  failedPaths?: string[];
}

export interface SidecarMutationBatchResult {
  succeeded: [string, SidecarSummary][];
  previous?: [string, SidecarSummary][];
  failed: string[];
  errors: string[];
}

export interface TrashResult {
  trashed: string[];
  failed: string[];
}

export interface TrashTargetMember {
  path: string;
  fileName: string;
}

export interface ResolvedTrashTargets {
  paths: string[];
  extraStackMembers: TrashTargetMember[];
}

export interface SidecarChangedEvent {
  imagePath: string;
  summary: SidecarSummary;
}

export interface RapidRawDetection {
  found: boolean;
  label: string;
  command: string;
  argsPrefix: string[];
}

export const isWindows =
  typeof navigator !== "undefined" && /Windows/i.test(navigator.userAgent);
export const isMac =
  typeof navigator !== "undefined" && /Macintosh|Mac OS X/i.test(navigator.userAgent);

/** Compares canonicalized paths (exact on Linux/macOS to stay safe on case-sensitive APFS; case-insensitive on Windows). */
export function pathsEqual(a: string | null | undefined, b: string | null | undefined): boolean {
  if (!a || !b) return false;
  if (isWindows) {
    return a.toLowerCase() === b.toLowerCase();
  }
  return a === b;
}

export const IMMICH_PATH_PREFIX = "immich://";

export function isImmichPath(path: string | null | undefined): boolean {
  return Boolean(path && path.startsWith(IMMICH_PATH_PREFIX));
}

export function mediaUrl(kind: "strip" | "thumb" | "preview", filePath: string): string {
  const base = isWindows ? "http://rapidselect.localhost" : "rapidselect://localhost";
  if (filePath.startsWith(IMMICH_PATH_PREFIX)) {
    const assetId = encodeURIComponent(filePath.slice(IMMICH_PATH_PREFIX.length));
    return `${base}/immich/${kind}?id=${assetId}`;
  }
  const encoded = encodeURIComponent(filePath);
  return `${base}/${kind}?path=${encoded}`;
}

export function baseName(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

/** Returns the parent directory of a local POSIX or Windows path, or `undefined` at filesystem root. */
export function parentDir(path: string | null | undefined): string | undefined {
  if (!path) return undefined;
  const trimmed = path.replace(/[\\/]+$/, "");
  if (!trimmed || /^[A-Za-z]:$/.test(trimmed)) return undefined;

  if (trimmed.startsWith("\\\\")) {
    const parts = trimmed.slice(2).split("\\").filter(Boolean);
    if (parts.length <= 2) return undefined;
    return `\\\\${parts.slice(0, -1).join("\\")}`;
  }

  const sepIdx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  if (sepIdx < 0) return undefined;
  if (sepIdx === 0) return "/";

  const candidate = trimmed.slice(0, sepIdx);
  if (/^[A-Za-z]:$/.test(candidate)) {
    return `${candidate}\\`;
  }
  return candidate;
}

export function splitFolderDisplay(path: string): {
  name: string;
  parent: string | null;
  parentTrail: string | null;
} {
  const parts = path.split(/[\\/]/).filter(Boolean);
  if (parts.length === 0) {
    return { name: path, parent: null, parentTrail: null };
  }
  const name = parts[parts.length - 1];
  const parent = parts.length >= 2 ? parts[parts.length - 2] : null;
  const parentParts = parts.slice(0, -1);
  const parentTrail =
    parentParts.length === 0
      ? null
      : parentParts.length <= 2
        ? parentParts.join("/")
        : `…/${parentParts.slice(-2).join("/")}`;
  return { name, parent, parentTrail };
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(0)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(1)} MB`;
  return `${(mb / 1024).toFixed(2)} GB`;
}

export const COLOR_LABELS: {
  id: ColorLabel;
  labelKey: "colorRed" | "colorYellow" | "colorGreen" | "colorBlue" | "colorPurple";
  dotClass: string;
  shortcut: string;
}[] = [
  { id: "red", labelKey: "colorRed", dotClass: "bg-red-500", shortcut: "6" },
  { id: "yellow", labelKey: "colorYellow", dotClass: "bg-amber-400", shortcut: "7" },
  { id: "green", labelKey: "colorGreen", dotClass: "bg-emerald-500", shortcut: "8" },
  { id: "blue", labelKey: "colorBlue", dotClass: "bg-sky-500", shortcut: "9" },
  { id: "purple", labelKey: "colorPurple", dotClass: "bg-purple-500", shortcut: "" },
];

export function colorDotClass(color: string | null): string | null {
  return COLOR_LABELS.find((c) => c.id === color)?.dotClass ?? null;
}
