import { describe, expect, it } from "vitest";
import type { AppSettings, BatchResult, ImmichAlbum } from "../types/gallery";
import {
  clearBatchFeedbackOnChange,
  isBatchCompletionValid,
  shouldReopenFolderAfterBatch,
  shouldResetBatchFeedbackOnFolderChange,
  type BatchCompletionCheck,
} from "./BatchExportModal";
import { isAlbumActionCurrent, mergeAlbumsPreservingSelection } from "./ImmichAlbumModal";
import {
  buildSettingsDraft,
  hydrateSettingsDraftPreservingDirty,
  type SettingsFieldKey,
} from "./SettingsModal";

function makeAlbum(id: string, albumName: string, assetCount = 0): ImmichAlbum {
  return {
    id,
    albumName,
    assetCount,
    albumThumbnailAssetId: null,
    startDate: null,
    endDate: null,
    shared: false,
  };
}

function makeSettings(overrides: Partial<AppSettings> = {}): AppSettings {
  return {
    rapidrawCommand: null,
    defaultViewMode: "smartPair",
    syncJpgSidecar: false,
    enableXmpSync: false,
    autoAdvance: false,
    confirmDelete: true,
    includeSubfolders: false,
    language: "auto",
    theme: "dark",
    recentFolders: [],
    immichUrl: null,
    immichAllowInvalidCerts: false,
    seriesEnabled: true,
    shootingProfile: "general",
    seriesOverrides: {},
    filmstripStackMode: "collapsed",
    shootingProfileAsked: true,
    ...overrides,
  };
}

describe("WP-02 RS-022 SettingsModal hydration", () => {
  it("hydrates untouched fields after init() completes while preserving dirty user edits", () => {
    const initialDefaults = buildSettingsDraft(makeSettings(), null);
    // User edited theme and autoAdvance before init() finished
    const userEdited = {
      ...initialDefaults,
      theme: "light" as const,
      autoAdvance: true,
    };
    const dirty = new Set<SettingsFieldKey>(["theme", "autoAdvance"]);

    const loadedFromDisk = buildSettingsDraft(
      makeSettings({
        rapidrawCommand: "/usr/local/bin/rapidraw",
        defaultViewMode: "rawOnly",
        includeSubfolders: true,
        language: "de",
        theme: "dark",
        autoAdvance: false,
        immichUrl: "https://photos.example.com",
      }),
      {
        configured: true,
        serverUrl: "https://photos.example.com",
        hasApiKey: true,
        apiKeyPreview: "abcd…1234",
        allowInvalidCerts: true,
      },
    );

    const merged = hydrateSettingsDraftPreservingDirty(userEdited, loadedFromDisk, dirty);

    // Dirty fields keep the user's edits
    expect(merged.theme).toBe("light");
    expect(merged.autoAdvance).toBe(true);
    // Untouched fields hydrate from loaded persisted settings
    expect(merged.rapidrawCmd).toBe("/usr/local/bin/rapidraw");
    expect(merged.defaultViewMode).toBe("rawOnly");
    expect(merged.includeSubfolders).toBe(true);
    expect(merged.language).toBe("de");
    expect(merged.immichUrl).toBe("https://photos.example.com");
    expect(merged.immichAllowInvalidCerts).toBe(true);
  });
});

describe("WP-02 RS-023 BatchExportModal guards", () => {
  it("clears stale result and error banners and bumps runSeq on parameter change", () => {
    const staleResult: BatchResult = {
      processed: 5,
      skipped: 0,
      sidecarsProcessed: 5,
      targetDir: "/photos/_rapidselect",
      succeededPaths: ["/photos/a.ARW"],
      failedPaths: [],
    };
    const afterParamChange = clearBatchFeedbackOnChange({
      runSeq: 3,
      result: staleResult,
      error: "Previous warning",
    });

    expect(afterParamChange.runSeq).toBe(4);
    expect(afterParamChange.result).toBeNull();
    expect(afterParamChange.error).toBeNull();
  });

  it("allows reopen and result display only when mounted, latest runSeq, and source matches", () => {
    const validCheck: BatchCompletionCheck = {
      mounted: true,
      runSeq: 2,
      currentRunSeq: 2,
      snapshotGen: 7,
      currentGen: 7,
      snapshotFolder: "/photos/trip-a",
      currentFolder: "/photos/trip-a",
    };

    expect(isBatchCompletionValid(validCheck)).toBe(true);
    expect(shouldReopenFolderAfterBatch("move", 3, validCheck)).toBe(true);
    expect(shouldReopenFolderAfterBatch("copy", 3, validCheck)).toBe(false);
    expect(shouldReopenFolderAfterBatch("symlink", 3, validCheck)).toBe(false);
    expect(shouldReopenFolderAfterBatch("move", 0, validCheck)).toBe(false);
  });

  it("discards completion and prevents openFolder when unmounted, source switched, or params changed during Move", () => {
    const base: BatchCompletionCheck = {
      mounted: true,
      runSeq: 2,
      currentRunSeq: 2,
      snapshotGen: 7,
      currentGen: 7,
      snapshotFolder: "/photos/trip-a",
      currentFolder: "/photos/trip-a",
    };

    // Unmounted while Move was running
    const unmounted = { ...base, mounted: false };
    expect(isBatchCompletionValid(unmounted)).toBe(false);
    expect(shouldReopenFolderAfterBatch("move", 4, unmounted)).toBe(false);

    // Switched to another folder while Move was running
    const switchedFolder = {
      ...base,
      currentGen: 8,
      currentFolder: "/photos/trip-b",
    };
    expect(isBatchCompletionValid(switchedFolder)).toBe(false);
    expect(shouldReopenFolderAfterBatch("move", 4, switchedFolder)).toBe(false);

    // Switched to Immich (folderPath became null) while Move was running
    const switchedToImmich = {
      ...base,
      currentGen: 9,
      currentFolder: null,
    };
    expect(isBatchCompletionValid(switchedToImmich)).toBe(false);
    expect(shouldReopenFolderAfterBatch("move", 4, switchedToImmich)).toBe(false);

    // Parameter changed mid-flight (bumping currentRunSeq)
    const paramChanged = { ...base, currentRunSeq: 3 };
    expect(isBatchCompletionValid(paramChanged)).toBe(false);
    expect(shouldReopenFolderAfterBatch("move", 4, paramChanged)).toBe(false);
  });

  it("clears completed feedback when switching to a different local folder but preserves it on same-folder move reopen", () => {
    expect(shouldResetBatchFeedbackOnFolderChange("/photos/trip-a", "/photos/trip-b")).toBe(true);
    expect(shouldResetBatchFeedbackOnFolderChange("/photos/trip-a", null)).toBe(true);
    expect(shouldResetBatchFeedbackOnFolderChange("/photos/trip-a", "/photos/trip-a")).toBe(false);
    expect(shouldResetBatchFeedbackOnFolderChange(null, null)).toBe(false);
  });
});

describe("WP-02 RS-024 ImmichAlbumModal guards", () => {
  it("preserves a newly created album and its selection when a slow initial album list resolves", () => {
    const createdZeta = makeAlbum("alb-z", "Zeta Picks", 0);
    const fetchedAlpha = makeAlbum("alb-a", "Alpha Trip", 12);
    const fetchedBeta = makeAlbum("alb-b", "Beta Portraits", 8);

    // User creates "Zeta Picks" while initial immich_list_albums is still in flight
    const afterCreate = mergeAlbumsPreservingSelection(
      [],
      [],
      createdZeta.id,
      true,
      [createdZeta],
    );
    expect(afterCreate.albums.map((a) => a.id)).toEqual(["alb-z"]);
    expect(afterCreate.selectedAlbumId).toBe("alb-z");

    // Slow initial immich_list_albums returns a snapshot that does not yet include "Zeta Picks"
    const afterLateList = mergeAlbumsPreservingSelection(
      afterCreate.albums,
      [fetchedBeta, fetchedAlpha],
      afterCreate.selectedAlbumId,
      true,
      [createdZeta],
    );

    expect(afterLateList.albums.map((a) => a.id)).toEqual(["alb-a", "alb-b", "alb-z"]);
    expect(afterLateList.selectedAlbumId).toBe("alb-z");
  });

  it("deduplicates by id when the late album list already includes the created album", () => {
    const createdLocal = makeAlbum("alb-z", "Zeta Picks", 0);
    const fetchedZeta = makeAlbum("alb-z", "Zeta Picks", 3);
    const fetchedAlpha = makeAlbum("alb-a", "Alpha Trip", 10);

    const merged = mergeAlbumsPreservingSelection(
      [createdLocal],
      [fetchedZeta, fetchedAlpha],
      createdLocal.id,
      true,
      [createdLocal],
    );

    expect(merged.albums.map((a) => a.id)).toEqual(["alb-a", "alb-z"]);
    expect(merged.albums.find((a) => a.id === "alb-z")?.assetCount).toBe(3);
    expect(merged.selectedAlbumId).toBe("alb-z");
  });

  it("defaults to the first sorted album only when the user has not selected or created one", () => {
    const fetched = [makeAlbum("alb-b", "Beta"), makeAlbum("alb-a", "Alpha")];
    const initial = mergeAlbumsPreservingSelection([], fetched, "", false, []);
    expect(initial.albums.map((a) => a.id)).toEqual(["alb-a", "alb-b"]);
    expect(initial.selectedAlbumId).toBe("alb-a");

    // Once user selects Beta, a later list refresh keeps Beta selected
    const afterRefresh = mergeAlbumsPreservingSelection(
      initial.albums,
      [...fetched, makeAlbum("alb-0", "00 Favorites")],
      "alb-b",
      true,
      [],
    );
    expect(afterRefresh.albums.map((a) => a.id)).toEqual(["alb-0", "alb-a", "alb-b"]);
    expect(afterRefresh.selectedAlbumId).toBe("alb-b");
  });

  it("prevents removeShotsLocally when switching albums or sourceGeneration during removal", () => {
    expect(
      isAlbumActionCurrent({
        snapshotGen: 4,
        currentGen: 4,
        snapshotAlbumId: "alb-1",
        currentAlbumId: "alb-1",
      }),
    ).toBe(true);

    // Switched to a different Immich album while remove IPC was in flight
    expect(
      isAlbumActionCurrent({
        snapshotGen: 4,
        currentGen: 5,
        snapshotAlbumId: "alb-1",
        currentAlbumId: "alb-2",
      }),
    ).toBe(false);

    // Same generation edge case but albumId changed
    expect(
      isAlbumActionCurrent({
        snapshotGen: 4,
        currentGen: 4,
        snapshotAlbumId: "alb-1",
        currentAlbumId: "alb-2",
      }),
    ).toBe(false);

    // Switched to timeline / local folder (immichAlbumId became null)
    expect(
      isAlbumActionCurrent({
        snapshotGen: 4,
        currentGen: 6,
        snapshotAlbumId: "alb-1",
        currentAlbumId: null,
      }),
    ).toBe(false);
  });
});
