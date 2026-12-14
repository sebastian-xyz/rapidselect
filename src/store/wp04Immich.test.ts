import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { AppSettings, ImmichAlbumActionResult, Shot } from "../types/gallery";
import {
  collectAlbumTargetPaths,
  evaluateAlbumAddResult,
  evaluateAlbumRemoveResult,
  reconcileShotsAfterAlbumRemoval,
  resolveRemovedShotIds,
} from "../components/ImmichAlbumModal";
import {
  buildGeneralSettingsPatch,
  buildSettingsDraft,
} from "../components/SettingsModal";
import { flushSidecarQueue, resetSidecarQueue } from "./cullingActions";
import { useGalleryStore } from "./useGalleryStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);

function makeImmichPair(rawId: string, jpgId: string, stem = "DSC0001", overrides: Partial<Shot> = {}): Shot {
  const rawPath = `immich://${rawId}`;
  const jpgPath = `immich://${jpgId}`;
  return {
    id: `pair::${rawPath}`,
    stem,
    displayName: `${stem}.ARW`,
    primaryPath: rawPath,
    previewPath: jpgPath,
    rawFile: {
      path: rawPath,
      fileName: `${stem}.ARW`,
      stem,
      ext: "ARW",
      kind: "raw",
      sizeBytes: 30_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    jpgFile: {
      path: jpgPath,
      fileName: `${stem}.JPG`,
      stem,
      ext: "JPG",
      kind: "standard",
      sizeBytes: 5_000_000,
      modifiedMs: 1_700_000_000_000,
    },
    isPair: true,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 1_700_000_000_000,
    sizeBytes: 35_000_000,
    rawSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
    jpgSummary: { flag: null, rating: 0, colorLabel: null, hasEdits: false },
    ...overrides,
  };
}

function makeImmichSingle(
  assetId: string,
  kind: "raw" | "standard",
  stem = "DSC0002",
  overrides: Partial<Shot> = {},
): Shot {
  const path = `immich://${assetId}`;
  const ext = kind === "raw" ? "ARW" : "JPG";
  const file = {
    path,
    fileName: `${stem}.${ext}`,
    stem,
    ext,
    kind,
    sizeBytes: kind === "raw" ? 28_000_000 : 4_000_000,
    modifiedMs: 1_700_000_000_000,
  };
  return {
    id: `${kind === "raw" ? "raw" : "std"}::${path}`,
    stem,
    displayName: file.fileName,
    primaryPath: path,
    previewPath: path,
    rawFile: kind === "raw" ? file : null,
    jpgFile: kind === "standard" ? file : null,
    isPair: false,
    flag: null,
    rating: 0,
    colorLabel: null,
    hasEdits: false,
    modifiedMs: 1_700_000_000_000,
    sizeBytes: file.sizeBytes,
    rawSummary: kind === "raw" ? { flag: null, rating: 0, colorLabel: null, hasEdits: false } : null,
    jpgSummary:
      kind === "standard" ? { flag: null, rating: 0, colorLabel: null, hasEdits: false } : null,
    ...overrides,
  };
}

async function openImmichSession(shots: Shot[], generation = 1, sourceGeneration = 10) {
  mockedInvoke.mockResolvedValueOnce({
    sourceLabel: "Trip Album",
    albumId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    shots,
    generation,
    sourceGeneration,
    totalMetadataTargets: shots.length,
  });

  await useGalleryStore.getState().openImmichSource({
    kind: "album",
    albumId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    albumName: "Trip Album",
  });
}

describe("WP-04 Immich regressions (RS-039, RS-040, RS-046, RS-047, RS-049)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockedInvoke.mockReset();
    mockedInvoke.mockResolvedValue(undefined);
    resetSidecarQueue();
    useGalleryStore.setState({
      settings: {
        ...useGalleryStore.getState().settings,
        autoAdvance: false,
        syncJpgSidecar: false,
        seriesEnabled: false,
        language: "en",
      },
      error: null,
      toast: null,
    });
  });

  afterEach(() => {
    useGalleryStore.getState().closeImmichSession();
    resetSidecarQueue();
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("RS-039: collectAlbumTargetPaths includes both RAW and JPG for pairs, singles, and AllSeparate without duplicates", () => {
    const pair = makeImmichPair("raw-1", "jpg-1", "DSC0001");
    const singleRaw = makeImmichSingle("raw-2", "raw", "DSC0002");
    const singleJpg = makeImmichSingle("jpg-3", "standard", "DSC0003");
    const minimalFallback: Shot = {
      ...makeImmichSingle("solo-4", "standard", "DSC0004"),
      rawFile: null,
      jpgFile: null,
    };

    // SmartPair + singles + minimal fallback
    expect(collectAlbumTargetPaths([pair, singleRaw, singleJpg, minimalFallback])).toEqual([
      "immich://raw-1",
      "immich://jpg-1",
      "immich://raw-2",
      "immich://jpg-3",
      "immich://solo-4",
    ]);

    // AllSeparate view where RAW and JPG are separate shots (with duplicate input guarded)
    const separateRaw = makeImmichSingle("raw-1", "raw", "DSC0001");
    const separateJpg = makeImmichSingle("jpg-1", "standard", "DSC0001");
    expect(collectAlbumTargetPaths([separateRaw, separateJpg, separateRaw])).toEqual([
      "immich://raw-1",
      "immich://jpg-1",
    ]);
  });

  it("RS-039: resolveRemovedShotIds drops a paired shot only when BOTH RAW and JPG paths are confirmed removed", () => {
    const pair = makeImmichPair("raw-1", "jpg-1", "DSC0001", { flag: "reject" });
    const single = makeImmichSingle("jpg-2", "standard", "DSC0002", { flag: "reject" });

    // Only RAW succeeded for pair, JPG failed -> pair MUST stay in UI; single confirmed -> removed
    expect(resolveRemovedShotIds([pair, single], ["immich://raw-1", "immich://jpg-2"])).toEqual([
      single.id,
    ]);

    // Only JPG succeeded for pair -> pair MUST still stay in UI
    expect(resolveRemovedShotIds([pair], ["immich://jpg-1"])).toEqual([]);

    // Both RAW and JPG confirmed -> pair is removed
    expect(resolveRemovedShotIds([pair, single], ["immich://raw-1", "immich://jpg-1"])).toEqual([
      pair.id,
    ]);
  });

  it("RS-040: partial ImmichAlbumActionResult prunes only confirmed shots, reports actual succeededCount, and surfaces errors", async () => {
    const shotOk = makeImmichSingle("asset-ok", "standard", "IMG001", { flag: "reject" });
    const shotDenied = makeImmichSingle("asset-denied", "standard", "IMG002", { flag: "reject" });
    const pairPartial = makeImmichPair("pair-raw", "pair-jpg", "IMG003", { flag: "reject" });

    await openImmichSession([shotOk, shotDenied, pairPartial], 2, 11);

    const rejectedShots = useGalleryStore.getState().shots;
    const requestedPaths = collectAlbumTargetPaths(rejectedShots);
    expect(requestedPaths).toEqual([
      "immich://asset-ok",
      "immich://asset-denied",
      "immich://pair-raw",
      "immich://pair-jpg",
    ]);

    const partialRemove: ImmichAlbumActionResult = {
      succeededPaths: ["immich://asset-ok", "immich://pair-raw"],
      failedPaths: ["immich://asset-denied", "immich://pair-jpg"],
      succeededCount: 2,
      failedCount: 2,
      errors: ["immich://asset-denied: no_permission", "immich://pair-jpg: no_permission"],
    };

    const removeOutcome = evaluateAlbumRemoveResult(
      rejectedShots,
      requestedPaths,
      partialRemove,
      "photos removed from current album",
    );

    // Only shotOk had ALL physical paths confirmed; pairPartial stays because pair-jpg failed!
    expect(removeOutcome.removedShotIds).toEqual([shotOk.id]);
    expect(removeOutcome.doneMessage).toBe("2 photos removed from current album");
    expect(removeOutcome.errorMessage).toContain("no_permission");
    expect(removeOutcome.toastMessage).toBeNull();

    useGalleryStore.getState().removeShotsLocally(removeOutcome.removedShotIds);
    expect(useGalleryStore.getState().shots.map((s) => s.id)).toEqual([
      shotDenied.id,
      pairPartial.id,
    ]);

    // Partial add failure also displays actual succeededCount and surfaces failure details
    const partialAdd: ImmichAlbumActionResult = {
      succeededPaths: ["immich://asset-ok"],
      failedPaths: ["immich://asset-denied"],
      succeededCount: 1,
      failedCount: 1,
      errors: ["immich://asset-denied: no_permission"],
    };
    const addOutcome = evaluateAlbumAddResult(
      ["immich://asset-ok", "immich://asset-denied"],
      partialAdd,
      "Favorites",
      "photos added to",
    );
    expect(addOutcome.doneMessage).toBe('1 photos added to "Favorites"');
    expect(addOutcome.errorMessage).toContain("no_permission");
    expect(addOutcome.toastMessage).toBeNull();

    // Total failure suppresses doneMessage and toastMessage while showing the error
    const totalFailure: ImmichAlbumActionResult = {
      succeededPaths: [],
      failedPaths: ["immich://asset-denied"],
      succeededCount: 0,
      failedCount: 1,
      errors: ["immich://asset-denied: no_permission"],
    };
    const totalFailOutcome = evaluateAlbumRemoveResult(
      [shotDenied],
      ["immich://asset-denied"],
      totalFailure,
      "photos removed from current album",
    );
    expect(totalFailOutcome.removedShotIds).toEqual([]);
    expect(totalFailOutcome.doneMessage).toBeNull();
    expect(totalFailOutcome.toastMessage).toBeNull();
    expect(totalFailOutcome.errorMessage).toContain("no_permission");
  });

  it("RS-039/RS-040: partial pair album removal downgrades RAW-removed/JPG-failed pair to standalone JPG preserving jpgSummary and selection", async () => {
    const rawPath = "immich://pair-raw-1";
    const jpgPath = "immich://pair-jpg-1";
    const pair = makeImmichPair("pair-raw-1", "pair-jpg-1", "DSC0500", {
      flag: "reject",
      rating: 4,
      colorLabel: "red",
      hasEdits: true,
      rawSummary: { flag: "reject", rating: 4, colorLabel: "red", hasEdits: true },
      jpgSummary: { flag: "pick", rating: 3, colorLabel: "blue", hasEdits: false },
    });
    const other = makeImmichSingle("other-1", "standard", "DSC0501", { flag: "reject" });

    // Pure helper verification
    const pureRes = reconcileShotsAfterAlbumRemoval([pair, other], [rawPath, other.primaryPath]);
    expect(pureRes.removedIds.has(other.id)).toBe(true);
    expect(pureRes.idReplacements.get(pair.id)).toBe(jpgPath);
    expect(pureRes.shots).toHaveLength(1);
    expect(pureRes.shots[0]).toMatchObject({
      id: jpgPath,
      displayName: "DSC0500.JPG",
      stem: "DSC0500",
      primaryPath: jpgPath,
      previewPath: jpgPath,
      rawFile: null,
      isPair: false,
      rawSummary: null,
      jpgSummary: { flag: "pick", rating: 3, colorLabel: "blue", hasEdits: false },
      flag: "pick",
      rating: 3,
      colorLabel: "blue",
      hasEdits: false,
      sizeBytes: pair.jpgFile!.sizeBytes,
    });
    expect(pureRes.shots[0].jpgFile?.path).toBe(jpgPath);

    // Store action verification with active selection and compareSecondId
    const keeper = makeImmichSingle("keeper-1", "standard", "DSC0502");
    await openImmichSession([pair, other, keeper], 12, 50);
    useGalleryStore.setState({
      activeId: pair.id,
      selectedIds: [pair.id, keeper.id],
      compareSecondId: keeper.id,
    });

    // RAW confirmed removed, JPG failed (no_permission), other single confirmed removed
    useGalleryStore.getState().applyImmichAlbumRemovals([rawPath, other.primaryPath]);

    const after = useGalleryStore.getState();
    expect(after.shots.map((s) => s.id)).toEqual([jpgPath, keeper.id]);
    const downgraded = after.shots[0];
    expect(downgraded.isPair).toBe(false);
    expect(downgraded.rawFile).toBeNull();
    expect(downgraded.jpgFile?.path).toBe(jpgPath);
    expect(downgraded.primaryPath).toBe(jpgPath);
    expect(downgraded.previewPath).toBe(jpgPath);
    expect(downgraded.flag).toBe("pick");
    expect(downgraded.rating).toBe(3);
    expect(downgraded.colorLabel).toBe("blue");
    expect(downgraded.hasEdits).toBe(false);
    expect(downgraded.jpgSummary).toEqual({
      flag: "pick",
      rating: 3,
      colorLabel: "blue",
      hasEdits: false,
    });
    expect(downgraded.rawSummary).toBeNull();
    expect(after.activeId).toBe(jpgPath);
    expect(after.selectedIds).toEqual([jpgPath, keeper.id]);
    expect(after.compareSecondId).toBe(keeper.id);
  });

  it("RS-039/RS-040: partial pair album removal downgrades JPG-removed/RAW-failed pair to standalone RAW preserving rawSummary and selection", async () => {
    const rawPath = "immich://pair-raw-2";
    const jpgPath = "immich://pair-jpg-2";
    const pair = makeImmichPair("pair-raw-2", "pair-jpg-2", "DSC0600", {
      flag: "reject",
      rating: 5,
      colorLabel: "green",
      hasEdits: true,
      rawSummary: { flag: "reject", rating: 5, colorLabel: "green", hasEdits: true },
      jpgSummary: { flag: null, rating: 1, colorLabel: "yellow", hasEdits: false },
    });
    const keeper = makeImmichSingle("keeper-2", "raw", "DSC0601");

    await openImmichSession([keeper, pair], 13, 51);
    useGalleryStore.setState({
      activeId: pair.id,
      selectedIds: [pair.id],
      compareSecondId: keeper.id,
    });

    // JPG confirmed removed, RAW failed (no_permission)
    useGalleryStore.getState().applyImmichAlbumRemovals([jpgPath]);

    const after = useGalleryStore.getState();
    expect(after.shots.map((s) => s.id)).toEqual([keeper.id, rawPath]);
    const downgraded = after.shots[1];
    expect(downgraded.isPair).toBe(false);
    expect(downgraded.jpgFile).toBeNull();
    expect(downgraded.rawFile?.path).toBe(rawPath);
    expect(downgraded.primaryPath).toBe(rawPath);
    expect(downgraded.previewPath).toBe(rawPath);
    expect(downgraded.displayName).toBe("DSC0600.ARW");
    expect(downgraded.sizeBytes).toBe(pair.rawFile!.sizeBytes);
    expect(downgraded.flag).toBe("reject");
    expect(downgraded.rating).toBe(5);
    expect(downgraded.colorLabel).toBe("green");
    expect(downgraded.hasEdits).toBe(true);
    expect(downgraded.rawSummary).toEqual({
      flag: "reject",
      rating: 5,
      colorLabel: "green",
      hasEdits: true,
    });
    expect(downgraded.jpgSummary).toBeNull();
    expect(after.activeId).toBe(rawPath);
    expect(after.selectedIds).toEqual([rawPath]);
    expect(after.compareSecondId).toBe(keeper.id);
  });

  it("RS-046: refreshImmichSource calls open_immich_source with clearCache: true", async () => {
    const shot = makeImmichSingle("asset-1", "standard", "DSC0001");
    await openImmichSession([shot], 3, 20);

    mockedInvoke.mockClear();
    mockedInvoke.mockResolvedValueOnce({
      sourceLabel: "Trip Album",
      albumId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
      shots: [shot],
      generation: 4,
      sourceGeneration: 21,
      totalMetadataTargets: 1,
    });

    await useGalleryStore.getState().refreshImmichSource();

    expect(mockedInvoke).toHaveBeenCalledWith("open_immich_source", {
      filter: {
        kind: "album",
        albumId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        albumName: "Trip Album",
      },
      viewMode: "smartPair",
      sortBy: "nameAsc",
      clearCache: true,
    });
  });

  it("RS-047 (a): openInRapidRaw waits for in-flight Immich set_flag before launching, and aborts with error if it fails", async () => {
    const shot = makeImmichSingle("asset-rapidraw", "raw", "DSC0010");
    await openImmichSession([shot], 5, 30);

    // 1. Successful in-flight write: open_in_rapidraw must wait for set_flag to finish first
    const order: string[] = [];
    let notifyFlagStarted!: () => void;
    const flagStarted = new Promise<void>((resolve) => {
      notifyFlagStarted = resolve;
    });
    let releaseFlagOk!: () => void;
    const flagGateOk = new Promise<void>((resolve) => {
      releaseFlagOk = resolve;
    });

    mockedInvoke.mockImplementation((cmd) => {
      if (cmd === "set_flag") {
        order.push("set_flag:start");
        notifyFlagStarted();
        return flagGateOk.then(() => {
          order.push("set_flag:end");
          return {
            succeeded: [
              [shot.primaryPath, { flag: "pick", rating: 0, colorLabel: null, hasEdits: false }],
            ],
            previous: [
              [shot.primaryPath, { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
            ],
            failed: [],
            errors: [],
          };
        });
      }
      if (cmd === "open_in_rapidraw") {
        order.push("open_in_rapidraw");
        return Promise.resolve(undefined);
      }
      return Promise.resolve(undefined);
    });

    const flagPromise = useGalleryStore.getState().setFlagForShot(shot.id, "pick");
    const openPromise = useGalleryStore.getState().openInRapidRaw("current");

    await flagStarted;
    expect(order).toEqual(["set_flag:start"]);
    releaseFlagOk();
    await Promise.all([flagPromise, openPromise]);

    expect(order).toEqual(["set_flag:start", "set_flag:end", "open_in_rapidraw"]);
    expect(useGalleryStore.getState().error).toBeNull();
    expect(useGalleryStore.getState().toast).toContain("Opening RapidRAW");

    // 2. Failing in-flight write: openInRapidRaw must abort launch with an error and NOT show the "saved" toast
    useGalleryStore.setState({ toast: null, error: null });
    let rejectFlag!: (err: Error) => void;
    const flagGateFail = new Promise<never>((_resolve, reject) => {
      rejectFlag = reject;
    });

    const openSpy = vi.fn().mockResolvedValue(undefined);
    mockedInvoke.mockImplementation((cmd, args) => {
      if (cmd === "set_flag") return flagGateFail;
      if (cmd === "open_in_rapidraw") return openSpy(args);
      return Promise.resolve(undefined);
    });

    const failingFlagPromise = useGalleryStore.getState().setFlagForShot(shot.id, "reject");
    const abortedOpenPromise = useGalleryStore.getState().openInRapidRaw("current");

    rejectFlag(new Error("Immich HTTP 503"));
    await Promise.all([failingFlagPromise, abortedOpenPromise]);

    expect(openSpy).not.toHaveBeenCalled();
    expect(useGalleryStore.getState().toast).toBeNull();
    expect(useGalleryStore.getState().error).toContain("Immich HTTP 503");

    // 3. Partial batch failure also marks flush as failed and aborts RapidRAW launch
    useGalleryStore.setState({ toast: null, error: null });
    mockedInvoke.mockImplementation((cmd, args) => {
      if (cmd === "set_flag") {
        return Promise.resolve({
          succeeded: [],
          previous: [],
          failed: [shot.primaryPath],
          errors: ["asset-rapidraw: forbidden"],
        });
      }
      if (cmd === "open_in_rapidraw") return openSpy(args);
      return Promise.resolve(undefined);
    });

    await useGalleryStore.getState().setFlagForShot(shot.id, "reject");
    await useGalleryStore.getState().openInRapidRaw("current");
    expect(openSpy).not.toHaveBeenCalled();
    expect(useGalleryStore.getState().toast).toBeNull();
    expect(useGalleryStore.getState().error).toContain("forbidden");

    // Opening a new source resets queue failure tracking cleanly
    await openImmichSession([shot], 6, 31);
    const cleanFlush = await flushSidecarQueue();
    expect(cleanFlush).toEqual({ failed: false, lastError: null });
  });

  it("RS-047 (c): fail then retry succeed on the same shot clears unresolved failure so openInRapidRaw launches cleanly", async () => {
    const shot = makeImmichSingle("retry-shot", "raw", "DSC0200");
    await openImmichSession([shot], 14, 60);

    const openSpy = vi.fn().mockResolvedValue(undefined);
    let setFlagAttempt = 0;
    mockedInvoke.mockImplementation((cmd, args) => {
      if (cmd === "set_flag") {
        setFlagAttempt += 1;
        if (setFlagAttempt === 1) {
          return Promise.reject(new Error("Transient 503"));
        }
        return Promise.resolve({
          succeeded: [
            [shot.primaryPath, { flag: "pick", rating: 0, colorLabel: null, hasEdits: false }],
          ],
          previous: [
            [shot.primaryPath, { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
          ],
          failed: [],
          errors: [],
        });
      }
      if (cmd === "open_in_rapidraw") return openSpy(args);
      return Promise.resolve(undefined);
    });

    // Write #1 fails
    await useGalleryStore.getState().setFlagForShot(shot.id, "pick");
    expect(useGalleryStore.getState().error).toContain("Transient 503");

    // Retry Write #2 succeeds on the same shot
    useGalleryStore.setState({ error: null, toast: null });
    await useGalleryStore.getState().setFlagForShot(shot.id, "pick");
    expect(useGalleryStore.getState().error).toBeNull();
    expect(useGalleryStore.getState().shots[0].flag).toBe("pick");

    // openInRapidRaw must succeed and NOT leak stale failure from Write #1
    await useGalleryStore.getState().openInRapidRaw("current");
    expect(openSpy).toHaveBeenCalledTimes(1);
    expect(useGalleryStore.getState().error).toBeNull();
    expect(useGalleryStore.getState().toast).toContain("Opening RapidRAW");
  });

  it("RS-047 (d): Write #2 enqueued while openInRapidRaw awaits Write #1 is also drained and aborts launch if Write #2 fails", async () => {
    const shot1 = makeImmichSingle("chain-1", "raw", "DSC0300");
    const shot2 = makeImmichSingle("chain-2", "raw", "DSC0301");
    await openImmichSession([shot1, shot2], 15, 61);

    const order: string[] = [];
    let notifyWrite1Started!: () => void;
    const write1Started = new Promise<void>((resolve) => {
      notifyWrite1Started = resolve;
    });
    let releaseWrite1!: () => void;
    const write1Gate = new Promise<void>((resolve) => {
      releaseWrite1 = resolve;
    });
    let notifyWrite2Started!: () => void;
    const write2Started = new Promise<void>((resolve) => {
      notifyWrite2Started = resolve;
    });
    let rejectWrite2!: (err: Error) => void;
    const write2Gate = new Promise<never>((_resolve, reject) => {
      rejectWrite2 = reject;
    });

    const openSpy = vi.fn().mockResolvedValue(undefined);
    let callCount = 0;
    mockedInvoke.mockImplementation((cmd, args) => {
      if (cmd === "set_flag") {
        callCount += 1;
        if (callCount === 1) {
          order.push("write1:start");
          notifyWrite1Started();
          return write1Gate.then(() => {
            order.push("write1:end");
            return {
              succeeded: [
                [shot1.primaryPath, { flag: "pick", rating: 0, colorLabel: null, hasEdits: false }],
              ],
              previous: [
                [shot1.primaryPath, { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
              ],
              failed: [],
              errors: [],
            };
          });
        }
        order.push("write2:start");
        notifyWrite2Started();
        return write2Gate;
      }
      if (cmd === "open_in_rapidraw") {
        order.push("open_in_rapidraw");
        return openSpy(args);
      }
      return Promise.resolve(undefined);
    });

    const write1Promise = useGalleryStore.getState().setFlagForShot(shot1.id, "pick");
    await write1Started;

    // Start openInRapidRaw while Write #1 is in flight
    const openPromise = useGalleryStore.getState().openInRapidRaw("current");

    // Enqueue Write #2 while openInRapidRaw is awaiting Write #1
    const write2Promise = useGalleryStore.getState().setFlagForShot(shot2.id, "reject");

    // Finish Write #1; openInRapidRaw MUST NOT launch yet because Write #2 is now queued
    releaseWrite1();
    await write1Promise;
    await write2Started;
    expect(openSpy).not.toHaveBeenCalled();
    expect(order).toEqual(["write1:start", "write1:end", "write2:start"]);

    // Now fail Write #2; openInRapidRaw must see the failure and abort cleanly
    rejectWrite2(new Error("Write #2 disk error"));
    await Promise.all([write2Promise, openPromise]);

    expect(openSpy).not.toHaveBeenCalled();
    expect(useGalleryStore.getState().toast).toBeNull();
    expect(useGalleryStore.getState().error).toContain("Write #2 disk error");
  });

  it("RS-047 (e): source switch during openInRapidRaw flush aborts launch cleanly without invoking open_in_rapidraw on the new source", async () => {
    const shotA = makeImmichSingle("source-a-shot", "raw", "DSC0400");
    const shotB = makeImmichSingle("source-b-shot", "raw", "DSC0401");
    await openImmichSession([shotA], 16, 70);

    let notifyWriteStarted!: () => void;
    const writeStarted = new Promise<void>((resolve) => {
      notifyWriteStarted = resolve;
    });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => {
      releaseWrite = resolve;
    });

    const openRapidRawSpy = vi.fn().mockResolvedValue(undefined);
    mockedInvoke.mockImplementation((cmd, args) => {
      if (cmd === "set_flag") {
        notifyWriteStarted();
        return writeGate.then(() => ({
          succeeded: [
            [shotA.primaryPath, { flag: "pick", rating: 0, colorLabel: null, hasEdits: false }],
          ],
          previous: [
            [shotA.primaryPath, { flag: null, rating: 0, colorLabel: null, hasEdits: false }],
          ],
          failed: [],
          errors: [],
        }));
      }
      if (cmd === "scan_folder") {
        return Promise.resolve({
          folderPath: "/photos/local-b",
          shots: [
            {
              ...shotB,
              id: "/photos/local-b/DSC0401.ARW",
              primaryPath: "/photos/local-b/DSC0401.ARW",
              previewPath: "/photos/local-b/DSC0401.ARW",
            },
          ],
          sourceGeneration: 71,
        });
      }
      if (cmd === "open_in_rapidraw") {
        return openRapidRawSpy(args);
      }
      return Promise.resolve(undefined);
    });

    const writePromise = useGalleryStore.getState().setFlagForShot(shotA.id, "pick");
    await writeStarted;

    // Trigger openInRapidRaw against Source A (Immich gen 70) while write is in flight
    const openPromise = useGalleryStore.getState().openInRapidRaw("current");

    // User switches to a local folder (gen 71) before the flush completes
    await useGalleryStore.getState().openFolder("/photos/local-b");
    expect(useGalleryStore.getState().sourceMode).toBe("local");
    expect(useGalleryStore.getState().sourceGeneration).toBe(71);

    // Release Source A's pending write so openInRapidRaw's flush resolves
    releaseWrite();
    await Promise.all([writePromise, openPromise]);

    expect(openRapidRawSpy).not.toHaveBeenCalled();
    expect(useGalleryStore.getState().toast).toBeNull();
    expect(useGalleryStore.getState().error).toBeNull();
  });

  it("RS-047 (b): Immich undo/redo protects undone/redone values from background metadata batches and unmarks newly marked paths on failure", async () => {
    const shot1 = makeImmichSingle("undo-1", "raw", "DSC0100", { flag: "pick", rating: 4 });
    const shot2 = makeImmichSingle("undo-2", "raw", "DSC0101", { flag: null, rating: 0 });
    await openImmichSession([shot1, shot2], 9, 40);

    // Seed an undo entry directly (simulating a history step whose paths are NOT yet marked mutated)
    useGalleryStore.setState({
      undoStack: [
        {
          kind: "flag",
          items: [
            {
              shotId: shot1.id,
              primaryPath: shot1.primaryPath,
              paths: [shot1.primaryPath],
              prevFlag: null,
              nextFlag: "pick",
              prevRating: 4,
              nextRating: 4,
              prevColor: null,
              nextColor: null,
            },
          ],
        },
      ],
    });

    // 1. In-flight undo: background immich-metadata-batch arriving mid-flight & post-success must NOT overwrite undone flag
    let notifyUndoStarted!: () => void;
    const undoStarted = new Promise<void>((resolve) => {
      notifyUndoStarted = resolve;
    });
    let resolveUndo!: (val: unknown) => void;
    const undoGate = new Promise((resolve) => {
      resolveUndo = resolve;
    });
    mockedInvoke.mockImplementationOnce(() => {
      notifyUndoStarted();
      return undoGate;
    });

    const undoPromise = useGalleryStore.getState().undo();
    await undoStarted;

    expect(useGalleryStore.getState().shots[0].flag).toBeNull();

    // Background metadata batch arrives while undo IPC is STILL in flight with stale server value "pick"
    useGalleryStore.getState().applyImmichMetadataBatch(
      9,
      [
        {
          path: shot1.primaryPath,
          summary: { flag: "pick", rating: 4, colorLabel: "red", hasEdits: true },
        },
      ],
      false,
      0,
    );
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();

    resolveUndo({
      succeeded: [
        [shot1.primaryPath, { flag: null, rating: 4, colorLabel: null, hasEdits: false }],
      ],
      failed: [],
      errors: [],
    });
    await undoPromise;

    // Background metadata batch arriving right AFTER undo succeeds still cannot overwrite shot1
    useGalleryStore.getState().applyImmichMetadataBatch(
      9,
      [
        {
          path: shot1.primaryPath,
          summary: { flag: "pick", rating: 1, colorLabel: "blue", hasEdits: false },
        },
      ],
      false,
      0,
    );
    expect(useGalleryStore.getState().shots[0].flag).toBeNull();
    expect(useGalleryStore.getState().shots[0].rating).toBe(4);

    // 2. Redo also protects against background batch
    mockedInvoke.mockResolvedValueOnce({
      succeeded: [
        [shot1.primaryPath, { flag: "pick", rating: 4, colorLabel: null, hasEdits: false }],
      ],
      failed: [],
      errors: [],
    });
    await useGalleryStore.getState().redo();
    expect(useGalleryStore.getState().shots[0].flag).toBe("pick");

    useGalleryStore.getState().applyImmichMetadataBatch(
      9,
      [
        {
          path: shot1.primaryPath,
          summary: { flag: "reject", rating: 1, colorLabel: null, hasEdits: false },
        },
      ],
      false,
      0,
    );
    expect(useGalleryStore.getState().shots[0].flag).toBe("pick");

    // 3. Failed undo on a newly marked path unmarks it so background metadata sync is NOT permanently blocked,
    //    while keeping an ALREADY-mutated path (shot1) protected!
    useGalleryStore.setState({
      undoStack: [
        {
          kind: "rating",
          items: [
            {
              shotId: shot1.id,
              primaryPath: shot1.primaryPath,
              paths: [shot1.primaryPath],
              prevFlag: "pick",
              nextFlag: "pick",
              prevRating: 2,
              nextRating: 4,
              prevColor: null,
              nextColor: null,
            },
            {
              shotId: shot2.id,
              primaryPath: shot2.primaryPath,
              paths: [shot2.primaryPath],
              prevFlag: null,
              nextFlag: null,
              prevRating: 2,
              nextRating: 0,
              prevColor: null,
              nextColor: null,
            },
          ],
        },
      ],
    });

    mockedInvoke.mockRejectedValueOnce(new Error("Immich timeout on undo"));
    await useGalleryStore.getState().undo();
    expect(useGalleryStore.getState().error).toContain("Immich timeout on undo");

    // Background batch arrives after the failed undo:
    // - shot2 was newly marked by the failed undo -> unmarked -> receives background sync (rating=5, flag="pick")
    // - shot1 was ALREADY mutated before the failed undo -> stays protected (keeps rating=4, flag="pick")
    useGalleryStore.getState().applyImmichMetadataBatch(
      9,
      [
        {
          path: shot1.primaryPath,
          summary: { flag: "reject", rating: 1, colorLabel: "red", hasEdits: false },
        },
        {
          path: shot2.primaryPath,
          summary: { flag: "pick", rating: 5, colorLabel: "green", hasEdits: true },
        },
      ],
      true,
      0,
    );

    const afterBatch = useGalleryStore.getState();
    expect(afterBatch.shots[0].flag).toBe("pick");
    expect(afterBatch.shots[0].rating).toBe(4);
    expect(afterBatch.shots[1].flag).toBe("pick");
    expect(afterBatch.shots[1].rating).toBe(5);
    expect(afterBatch.shots[1].colorLabel).toBe("green");
    expect(afterBatch.immichSyncingMetadata).toBe(false);
  });

  it("RS-049: buildGeneralSettingsPatch omits immichUrl and immichAllowInvalidCerts so save_immich_config remains sole mutator", () => {
    const baseSettings: AppSettings = {
      rapidrawCommand: "/usr/bin/rapidraw",
      defaultViewMode: "smartPair",
      syncJpgSidecar: true,
      enableXmpSync: false,
      autoAdvance: true,
      confirmDelete: false,
      includeSubfolders: true,
      language: "en",
      theme: "light",
      recentFolders: [],
      immichUrl: "https://immich.example.com",
      immichAllowInvalidCerts: true,
      seriesEnabled: true,
      shootingProfile: "landscape",
      seriesOverrides: { cut: 0.4 },
      filmstripStackMode: "collapsed",
      shootingProfileAsked: true,
    };

    const draft = buildSettingsDraft(baseSettings, {
      serverUrl: "https://immich.example.com",
      allowInvalidCerts: true,
      hasApiKey: true,
      apiKeyPreview: "abcd…1234",
      configured: true,
    });
    const patch = buildGeneralSettingsPatch(draft);

    expect("immichUrl" in patch).toBe(false);
    expect("immichAllowInvalidCerts" in patch).toBe(false);
    expect(patch.rapidrawCommand).toBe("/usr/bin/rapidraw");
    expect(patch.theme).toBe("light");
    expect(patch.shootingProfile).toBe("landscape");
  });
});
