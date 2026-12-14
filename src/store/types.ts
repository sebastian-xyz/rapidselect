import type {
  AppSettings,
  ImageFlag,
  ImmichConfigStatus,
  ImmichMetadataUpdate,
  ImmichSourceFilter,
  LayoutMode,
  RapidRawDetection,
  SeriesFilter,
  Shot,
  SidecarSummary,
  SortBy,
  StatusFilter,
  TrashTargetMember,
  ViewMode,
} from "../types/gallery";

export interface UndoPathSnapshot {
  path: string;
  prevFlag: ImageFlag | null;
  nextFlag: ImageFlag | null;
  prevRating: number;
  nextRating: number;
  prevColor: string | null;
  nextColor: string | null;
}

export interface UndoItem {
  shotId: string;
  primaryPath: string;
  paths: string[];
  perPath?: UndoPathSnapshot[];
  prevFlag: ImageFlag | null;
  nextFlag: ImageFlag | null;
  prevRating: number;
  nextRating: number;
  prevColor: string | null;
  nextColor: string | null;
}

export interface UndoEntry {
  kind: "flag" | "rating" | "color";
  items: UndoItem[];
}

export interface ScanFolderResponse {
  folderPath: string;
  shots: Shot[];
  sourceGeneration?: number;
  warnings?: string[];
}

export interface OpenImmichResponse {
  sourceLabel: string;
  albumId: string | null;
  shots: Shot[];
  generation: number;
  sourceGeneration?: number;
  totalMetadataTargets: number;
}

export interface ImmichMetadataBatchEvent {
  generation: number;
  updates: ImmichMetadataUpdate[];
  done: boolean;
  failedCount?: number;
}

export interface CullingActions {
  toggleFlagForActive: (target: ImageFlag) => Promise<void>;
  clearFlagForActive: () => Promise<void>;
  setRatingForActive: (rating: number) => Promise<void>;
  toggleColorForActive: (color: string) => Promise<void>;
  setFlagForShot: (
    shotId: string,
    flag: ImageFlag | null,
    opts?: { respectConfirmedSet?: boolean; autoAdvance?: boolean; handleFilterFallback?: boolean },
  ) => Promise<void>;
  setRatingForShot: (shotId: string, rating: number) => Promise<void>;
  setFlagForPaths: (
    primaryPaths: string[],
    flag: ImageFlag | null,
    opts?: { autoAdvance?: boolean },
  ) => Promise<void>;
  rejectRestOfSeries: (seriesId?: string) => Promise<void>;
  requestDeleteForActive: () => Promise<void>;
  requestDeleteAllRejected: () => Promise<void>;
  confirmPendingDelete: (expectedOpId?: number | null) => Promise<void>;
  cancelPendingDelete: () => void;
  undo: () => Promise<void>;
  redo: () => Promise<void>;
}

export interface GalleryState extends CullingActions {
  initialized: boolean;
  sourceMode: "local" | "immich";
  folderPath: string | null;
  immichSource: ImmichSourceFilter | null;
  immichSourceLabel: string | null;
  immichAlbumId: string | null;
  immichGeneration: number;
  sourceGeneration: number | null;
  immichSyncingMetadata: boolean;
  shots: Shot[];
  loading: boolean;
  deleting: boolean;
  error: string | null;
  toast: string | null;

  viewMode: ViewMode;
  sortBy: SortBy;
  statusFilter: StatusFilter;
  minRating: number;
  colorFilter: string | null;
  editedOnly: boolean;
  seriesFilter: SeriesFilter;
  layout: LayoutMode;
  zoomed: boolean;
  lightsOut: boolean;
  showClipping: boolean;
  showFocusPeaking: boolean;

  activeId: string | null;
  selectedIds: string[];
  compareSecondId: string | null;

  showFilmstrip: boolean;
  showInfo: boolean;
  showSettings: boolean;
  showHelp: boolean;
  showBatch: boolean;
  showImmichBrowser: boolean;
  pendingDeleteShots: Shot[];
  pendingDeleteExtraMembers: TrashTargetMember[];
  pendingDeleteResolvedPaths: string[];
  pendingDeleteGeneration: number | null;
  pendingDeleteOpId: number | null;

  settings: AppSettings;
  rapidrawInfo: RapidRawDetection | null;
  immichStatus: ImmichConfigStatus | null;

  undoStack: UndoEntry[];
  redoStack: UndoEntry[];

  init: () => Promise<void>;
  openFolder: (path: string) => Promise<void>;
  openImmichSource: (filter: ImmichSourceFilter, clearCache?: boolean) => Promise<void>;
  refreshImmichSource: () => Promise<void>;
  closeImmichSession: () => void;
  cancelPendingImmichSession: () => void;
  markImmichPathsMutated: (paths: string[]) => boolean[];
  unmarkImmichPathsMutated: (paths: string[]) => void;
  applyImmichMetadataBatch: (
    generation: number,
    updates: ImmichMetadataUpdate[],
    done: boolean,
    failedCount?: number,
  ) => void;
  removeShotsLocally: (shotIds: string[]) => void;
  applyImmichAlbumRemovals: (succeededPaths: string[]) => void;
  refreshFolderSilently: (path: string) => Promise<void>;
  applyExternalSidecar: (imagePath: string, summary: SidecarSummary) => void;
  setViewMode: (mode: ViewMode) => Promise<void>;
  setSortBy: (sort: SortBy) => Promise<void>;
  setStatusFilter: (filter: StatusFilter) => void;
  setMinRating: (minRating: number) => void;
  setColorFilter: (color: string | null) => void;
  setEditedOnly: (editedOnly: boolean) => void;
  setSeriesFilter: (seriesFilter: SeriesFilter) => void;
  resetAdvancedFilters: () => void;
  togglePickFilter: () => void;
  setLayout: (layout: LayoutMode) => void;
  setZoomed: (zoomed: boolean) => void;
  toggleZoom: () => void;
  toggleLightsOut: () => void;
  toggleClipping: () => void;
  toggleFocusPeaking: () => void;
  toggleFullscreen: () => Promise<void>;

  setActiveId: (id: string | null, extendSelection?: "single" | "toggle" | "range") => void;
  setCompareSecondId: (id: string | null) => void;
  stepActive: (delta: number) => void;
  stepPicked: (delta: number) => void;
  stepSeriesUnit: (delta: -1 | 1) => void;

  toggleFilmstrip: () => void;
  toggleInfo: () => void;
  setShowSettings: (open: boolean) => void;
  setShowHelp: (open: boolean) => void;
  setShowBatch: (open: boolean) => void;
  setShowImmichBrowser: (open: boolean) => void;

  saveSettings: (patch: Partial<AppSettings>) => Promise<boolean>;
  toggleSubfolders: () => Promise<void>;
  refreshRapidRawDetection: () => Promise<void>;
  refreshImmichStatus: () => Promise<void>;
  openInRapidRaw: (mode: "current" | "folder") => Promise<void>;
  showToast: (msg: string) => void;
  clearError: () => void;
}
