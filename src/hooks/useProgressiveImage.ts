import { useEffect, useRef, useState } from "react";
import { mediaUrl } from "../types/gallery";

export type ProgressiveTargetKind = "thumb" | "preview";

/** Builds a composite cache/readiness key separating `thumb` and `preview` for the same path. */
export function progressiveCacheKey(targetKind: ProgressiveTargetKind, path: string): string {
  return `${targetKind}::${path}`;
}

/** Pure readiness check requiring both `(path, targetKind)` to match the loaded key or cache entry. */
export function isProgressiveImageReady(
  path: string | null,
  targetKind: ProgressiveTargetKind,
  enabled: boolean,
  loadedKey: string | null,
  cacheSet?: ReadonlySet<string>,
): boolean {
  if (!path || !enabled) return false;
  const key = progressiveCacheKey(targetKind, path);
  return loadedKey === key || Boolean(cacheSet?.has(key));
}

/** Pure error check scoped strictly to the active `(path, targetKind)` pair. */
export function isProgressiveImageError(
  path: string | null,
  targetKind: ProgressiveTargetKind,
  enabled: boolean,
  failedKey: string | null,
): boolean {
  if (!path || !enabled) return false;
  return failedKey === progressiveCacheKey(targetKind, path);
}

interface ProgressiveImageOptions {
  path: string | null;
  targetKind: ProgressiveTargetKind;
  enabled?: boolean;
  delayMs?: number;
  rapidScrubDelayMs?: number;
  maxRetries?: number;
  crossOrigin?: "anonymous";
  cacheSet?: Set<string>;
}

/**
 * Loads a higher-resolution `thumb` or `preview` image asynchronously with cancellation,
 * retry on transient abort, optional rapid-scrub/scroll settle delay, and in-session cache awareness.
 */
export function useProgressiveImage({
  path,
  targetKind,
  enabled = true,
  delayMs = 0,
  rapidScrubDelayMs,
  maxRetries = 2,
  crossOrigin,
  cacheSet,
}: ProgressiveImageOptions) {
  const key = path ? progressiveCacheKey(targetKind, path) : null;
  const isCached = Boolean(key && enabled && cacheSet?.has(key));
  const [loadedKey, setLoadedKey] = useState<string | null>(isCached ? key : null);
  const [failedKey, setFailedKey] = useState<string | null>(null);
  const lastChangeTsRef = useRef<number>(0);

  useEffect(() => {
    setFailedKey(null);

    if (!path || !key || !enabled) {
      setLoadedKey(null);
      return;
    }
    if (cacheSet?.has(key)) {
      setLoadedKey(key);
      return;
    }

    setLoadedKey(null);

    let effectiveDelay = delayMs;
    if (rapidScrubDelayMs !== undefined) {
      const now = performance.now();
      const rapid = now - lastChangeTsRef.current < 130;
      lastChangeTsRef.current = now;
      effectiveDelay = rapid ? rapidScrubDelayMs : delayMs;
    }

    let cancelled = false;
    let retryTimer: number | null = null;
    let activeLoader: HTMLImageElement | null = null;

    const startLoad = (attempt: number) => {
      if (cancelled) return;
      const loader = new Image();
      activeLoader = loader;
      if (crossOrigin) {
        loader.crossOrigin = crossOrigin;
      }
      loader.decoding = "async";
      loader.onload = () => {
        if (cancelled) return;
        cacheSet?.add(key);
        setLoadedKey(key);
        setFailedKey((cur) => (cur === key ? null : cur));
      };
      loader.onerror = () => {
        if (cancelled) return;
        if (attempt < maxRetries) {
          retryTimer = window.setTimeout(() => startLoad(attempt + 1), 220);
        } else {
          setLoadedKey((cur) => (cur === key ? null : cur));
          setFailedKey(key);
        }
      };
      const base = mediaUrl(targetKind, path);
      loader.src = attempt === 0 ? base : `${base}&r=${attempt}`;
    };

    const delayTimer = window.setTimeout(() => startLoad(0), effectiveDelay);

    return () => {
      cancelled = true;
      window.clearTimeout(delayTimer);
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      if (activeLoader) {
        activeLoader.onload = null;
        activeLoader.onerror = null;
        activeLoader.src = "";
      }
    };
  }, [path, key, targetKind, enabled, delayMs, rapidScrubDelayMs, maxRetries, crossOrigin, cacheSet]);

  return {
    isReady: isProgressiveImageReady(path, targetKind, enabled, loadedKey, cacheSet),
    error: isProgressiveImageError(path, targetKind, enabled, failedKey),
  };
}
