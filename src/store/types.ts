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
  ViewMode,
} from "../types/gallery";

export interface UndoItem {
  shotId: string;
  paths: string[];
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
}

export interface OpenImmichResponse {
  sourceLabel: string;
  albumId: string | null;
  shots: Shot[];
  generation: number;
  totalMetadataTargets: number;
}

export interface ImmichMetadataBatchEvent {
  generation: number;
  updates: ImmichMetadataUpdate[];
  done: boolean;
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
  requestDeleteAllRejected: () => void;
  confirmPendingDelete: () => Promise<void>;
  cancelPendingDelete: () => void;
  undo: () => Promise<void>;
  redo: () => Promise<void>;
}

export interface GalleryState extends CullingActions {
  sourceMode: "local" | "immich";
  folderPath: string | null;
  immichSource: ImmichSourceFilter | null;
  immichSourceLabel: string | null;
  immichAlbumId: string | null;
  immichGeneration: number;
  immichSyncingMetadata: boolean;
  shots: Shot[];
  loading: boolean;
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
  markImmichPathsMutated: (paths: string[]) => void;
  applyImmichMetadataBatch: (
    generation: number,
    updates: ImmichMetadataUpdate[],
    done: boolean,
  ) => void;
  removeShotsLocally: (shotIds: string[]) => void;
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

  saveSettings: (patch: Partial<AppSettings>) => Promise<void>;
  toggleSubfolders: () => Promise<void>;
  refreshRapidRawDetection: () => Promise<void>;
  refreshImmichStatus: () => Promise<void>;
  openInRapidRaw: (mode: "current" | "folder") => Promise<void>;
  showToast: (msg: string) => void;
  clearError: () => void;
}
