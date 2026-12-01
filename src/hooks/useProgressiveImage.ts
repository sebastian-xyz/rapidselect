import { useEffect, useRef, useState } from "react";
import { mediaUrl } from "../types/gallery";

interface ProgressiveImageOptions {
  path: string | null;
  targetKind: "thumb" | "preview";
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
  const isCached = Boolean(path && cacheSet?.has(path));
  const [loadedPath, setLoadedPath] = useState<string | null>(isCached ? path : null);
  const [error, setError] = useState(false);
  const lastChangeTsRef = useRef<number>(0);

  useEffect(() => {
    setError(false);

    if (!path || !enabled) {
      setLoadedPath(null);
      return;
    }
    if (cacheSet?.has(path)) {
      setLoadedPath(path);
      return;
    }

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
        cacheSet?.add(path);
        setLoadedPath(path);
        setError(false);
      };
      loader.onerror = () => {
        if (cancelled) return;
        if (attempt < maxRetries) {
          retryTimer = window.setTimeout(() => startLoad(attempt + 1), 220);
        } else {
          setError(true);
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
  }, [path, targetKind, enabled, delayMs, rapidScrubDelayMs, maxRetries, crossOrigin, cacheSet]);

  return {
    isReady: Boolean(path && loadedPath === path),
    error,
  };
}
