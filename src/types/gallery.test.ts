import { describe, expect, it } from "vitest";
import {
  baseName,
  colorDotClass,
  formatBytes,
  IMMICH_PATH_PREFIX,
  isImmichPath,
  mediaUrl,
  parentDir,
  pathsEqual,
  splitFolderDisplay,
} from "./gallery";

describe("gallery utilities", () => {
  it("detects Immich virtual paths strictly", () => {
    expect(isImmichPath(`${IMMICH_PATH_PREFIX}550e8400-e29b-41d4-a716-446655440000`)).toBe(true);
    expect(isImmichPath("/home/user/photos/DSC0001.ARW")).toBe(false);
    expect(isImmichPath("")).toBe(false);
    expect(isImmichPath(null)).toBe(false);
    expect(isImmichPath(undefined)).toBe(false);
  });

  it("builds encoded local and Immich custom-protocol URLs", () => {
    const local = mediaUrl("thumb", "/photos/summer #1/DSC 0001.ARW");
    expect(local).toBe(
      "rapidselect://localhost/thumb?path=%2Fphotos%2Fsummer%20%231%2FDSC%200001.ARW",
    );

    const uuid = "550e8400-e29b-41d4-a716-446655440000";
    expect(mediaUrl("strip", `immich://${uuid}`)).toBe(
      `rapidselect://localhost/immich/strip?id=${uuid}`,
    );
    expect(mediaUrl("preview", `immich://${uuid}`)).toBe(
      `rapidselect://localhost/immich/preview?id=${uuid}`,
    );
  });

  it("extracts base names across POSIX and Windows paths", () => {
    expect(baseName("/home/user/photos/DSC0001.ARW")).toBe("DSC0001.ARW");
    expect(baseName("/home/user/photos/")).toBe("photos");
    expect(baseName("C:\\Users\\Alice\\Pictures\\IMG_001.CR3")).toBe("IMG_001.CR3");
    expect(baseName("single.jpg")).toBe("single.jpg");
  });

  it("splits folder paths with parent context to disambiguate identical date folders", () => {
    expect(splitFolderDisplay("/home/user/Pictures/Exports/2026-11-13")).toEqual({
      name: "2026-11-13",
      parent: "Exports",
      parentTrail: "…/Pictures/Exports",
    });
    expect(splitFolderDisplay("/home/user/Pictures/Camera/2026/2026-11-13/")).toEqual({
      name: "2026-11-13",
      parent: "2026",
      parentTrail: "…/Camera/2026",
    });
    expect(splitFolderDisplay("C:\\Users\\Alice\\Photos\\2026-11-13")).toEqual({
      name: "2026-11-13",
      parent: "Photos",
      parentTrail: "…/Alice/Photos",
    });
    expect(splitFolderDisplay("/photos")).toEqual({
      name: "photos",
      parent: null,
      parentTrail: null,
    });
  });

  it("computes parent directories across POSIX, Windows, and UNC paths", () => {
    expect(parentDir("/home/user/Pictures/2026/2026-11-13")).toBe("/home/user/Pictures/2026");
    expect(parentDir("/home/user/Pictures/2026/2026-11-13/")).toBe("/home/user/Pictures/2026");
    expect(parentDir("/photos")).toBe("/");
    expect(parentDir("/")).toBeUndefined();
    expect(parentDir("C:\\Users\\Alice\\Pictures\\2026-11-13")).toBe("C:\\Users\\Alice\\Pictures");
    expect(parentDir("C:\\Users\\Alice\\Pictures\\2026-11-13\\")).toBe("C:\\Users\\Alice\\Pictures");
    expect(parentDir("C:\\Photos")).toBe("C:\\");
    expect(parentDir("C:\\")).toBeUndefined();
    expect(parentDir("\\\\nas\\photos\\2026")).toBe("\\\\nas\\photos");
    expect(parentDir("\\\\nas\\photos")).toBeUndefined();
    expect(parentDir(null)).toBeUndefined();
    expect(parentDir(undefined)).toBeUndefined();
  });

  it("formats byte sizes cleanly", () => {
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1024)).toBe("1 KB");
    expect(formatBytes(2.5 * 1024 * 1024)).toBe("2.5 MB");
    expect(formatBytes(1.5 * 1024 * 1024 * 1024)).toBe("1.50 GB");
  });

  it("maps known color labels to dot classes and rejects unknown labels", () => {
    expect(colorDotClass("red")).toBe("bg-red-500");
    expect(colorDotClass("green")).toBe("bg-emerald-500");
    expect(colorDotClass("purple")).toBe("bg-purple-500");
    expect(colorDotClass("unknown")).toBeNull();
    expect(colorDotClass(null)).toBeNull();
  });

  it("compares paths safely when missing values are passed", () => {
    expect(pathsEqual("/a/b", "/a/b")).toBe(true);
    expect(pathsEqual("/a/b", "/a/c")).toBe(false);
    expect(pathsEqual(null, "/a/b")).toBe(false);
    expect(pathsEqual("/a/b", undefined)).toBe(false);
  });
});
