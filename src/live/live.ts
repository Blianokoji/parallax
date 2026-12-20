// OWNER: Neon. Entry for live.html.
import { SCENES, mountScene, type SceneHandle, type SpanView } from "./scenes";

type FitMode = "cover" | "contain" | "fill";

const VALID_FITS = new Set<FitMode>(["cover", "contain", "fill"]);
const VALID_SCENE_IDS = new Set<string>(SCENES.map((scene) => scene.id));

function parseFit(raw: string | null): FitMode {
  if (!raw) return "cover";
  if (VALID_FITS.has(raw as FitMode)) return raw as FitMode;
  console.warn(`[parallax-live] unknown fit "${raw}", defaulting to "cover"`);
  return "cover";
}

/** Span member parameters from src-tauri/src/live.rs `span_query`; null for a single display. */
function parseSpan(params: URLSearchParams): SpanView | null {
  if (!params.has("spanW")) return null;
  const [x, y, width, height, monW, monH, epochMs] = ["spanX", "spanY", "spanW", "spanH", "monW", "monH", "spanEpochMs"].map((k) => Number(params.get(k)));
  if (![x, y, width, height, monW, monH, epochMs].every(Number.isFinite) || width <= 0 || height <= 0 || monW <= 0 || monH <= 0) {
    console.warn("[parallax-live] invalid span parameters, showing this display alone");
    return null;
  }
  return { x, y, width, height, monW, monH, epochMs };
}

declare global {
  interface Window {
    /** Called by the host with `window.eval`; this page has no IPC and never talks back. */
    __parallaxSetActive?: (active: boolean, rev?: number) => void;
  }
}

/** The host (occlusion / session-lock watcher) pauses a covered or locked display. One
 * predicate combines it with page visibility so every consumer agrees. */
let hostActive = true;
let hostRev = -1;
const activityListeners = new Set<() => void>();
const isActive = (): boolean => hostActive && !document.hidden;
const onActivity = (fn: () => void): (() => void) => {
  activityListeners.add(fn);
  document.addEventListener("visibilitychange", fn);
  return () => {
    activityListeners.delete(fn);
    document.removeEventListener("visibilitychange", fn);
  };
};

/** Idempotent; a revision lower than the highest seen is a stale, reordered call. */
window.__parallaxSetActive = (active: boolean, rev?: number): void => {
  if (rev !== undefined) {
    if (rev < hostRev) return;
    hostRev = rev;
  }
  if (hostActive === active) return;
  hostActive = active;
  activityListeners.forEach((fn) => fn());
};

/** Drift beyond this nudges playback speed; beyond SEEK_DRIFT it jumps. */
const MAX_DRIFT = 0.04;
const SEEK_DRIFT = 1;
/** No rate nudges or seeks this soon after startup/a seek, nor this close to the loop wrap. */
const SETTLE_SEC = 0.5;

/** Crops one member's part of the union: the video is laid out at union size inside an
 * overflow-hidden viewport the size of this display, offset by the member's position. */
function layoutSpan(video: HTMLVideoElement, span: SpanView): () => void {
  const viewport = document.createElement("div");
  Object.assign(viewport.style, { position: "fixed", inset: "0", overflow: "hidden", background: "#0e1013" });
  video.style.position = "absolute";
  const place = () => {
    // CSS pixels per physical pixel (1 / devicePixelRatio, measured so rounding can't drift).
    const k = window.innerWidth > 0 ? window.innerWidth / span.monW : 1 / (window.devicePixelRatio || 1);
    Object.assign(video.style, { left: `${-span.x * k}px`, top: `${-span.y * k}px`, width: `${span.width * k}px`, height: `${span.height * k}px` });
  };
  place();
  window.addEventListener("resize", place);
  document.body.appendChild(viewport);
  viewport.appendChild(video);
  return () => {
    window.removeEventListener("resize", place);
    viewport.remove();
  };
}

/** Keeps every member on the shared wall clock: position = (now - epoch) mod duration. */
function spanClockPos(epochMs: number, duration: number): number {
  return ((((Date.now() - epochMs) / 1000) % duration) + duration) % duration;
}

function clockSync(video: HTMLVideoElement, epochMs: number, settledAt: () => number): () => void {
  const correct = () => {
    const d = video.duration;
    if (!isActive() || !Number.isFinite(d) || d <= 0 || video.paused || video.seeking || video.readyState < 3) return;
    // Right after startup/a seek the clock is still catching up, and a nudge near the wrap
    // point reads as loop-boundary judder: let playback settle first.
    if (performance.now() < settledAt() || video.currentTime < SETTLE_SEC || d - video.currentTime < SETTLE_SEC) return;
    const target = spanClockPos(epochMs, d);
    let drift = video.currentTime - target;
    if (drift > d / 2) drift -= d; // across the loop point
    if (drift < -d / 2) drift += d;
    if (Math.abs(drift) > SEEK_DRIFT) {
      video.currentTime = target;
      video.playbackRate = 1;
    } else if (Math.abs(drift) > MAX_DRIFT) {
      video.playbackRate = drift > 0 ? 0.95 : 1.05;
    } else {
      video.playbackRate = 1;
    }
  };
  const timer = window.setInterval(correct, 250);
  video.addEventListener("playing", correct);
  return () => {
    window.clearInterval(timer);
    video.removeEventListener("playing", correct);
  };
}

/** `sliced`: the file is already this display's slice of the span (see src-tauri/src/proxy.rs),
 * so it fills the viewport and only the shared clock is kept. */
function mountVideo(src: string, fit: FitMode, span: SpanView | null, sliced: boolean): () => void {
  const video = document.createElement("video");
  video.muted = true;
  video.setAttribute("muted", "");
  video.loop = true;
  video.autoplay = true;
  video.playsInline = true;
  video.setAttribute("playsinline", "");
  video.preload = "auto";
  video.disablePictureInPicture = true;
  video.disableRemotePlayback = true;
  video.style.objectFit = sliced ? "fill" : fit;
  video.src = src;
  let settledAt = performance.now() + SETTLE_SEC * 1000;
  const settle = () => {
    settledAt = performance.now() + SETTLE_SEC * 1000;
  };

  // Brief buffering or a dropped connection must never freeze the wallpaper:
  // reload from the same position, backing off up to 30 s between attempts.
  let failures = 0;
  let timer: number | undefined;
  let resumeAt: number | undefined;
  const reload = () => {
    if (!video.error && video.readyState >= 3) return; // recovered by itself
    resumeAt = video.currentTime;
    failures++;
    video.load();
  };
  // One listener for every reload, so repeated failures never stack callbacks.
  const onMetadata = () => {
    if (span && Number.isFinite(video.duration) && video.duration > 0) resumeAt = spanClockPos(span.epochMs, video.duration);
    if (resumeAt === undefined) return;
    video.currentTime = resumeAt;
    resumeAt = undefined;
    settle();
    if (isActive()) void video.play().catch(() => {});
  };
  /** `stalledAt`: a stall only reloads if playback still hasn't moved, which a healthy
   * shallow buffer on a large clip usually has. An error always reloads (on resume, if paused). */
  const recover = (delay: number, stalledAt?: number) => {
    if (timer !== undefined) return;
    timer = window.setTimeout(() => {
      timer = undefined;
      if (!isActive()) return; // syncPlayback reloads on resume if the video is in error
      if (stalledAt !== undefined && (video.paused || Math.abs(video.currentTime - stalledAt) >= 0.05)) return;
      reload();
    }, delay);
  };
  const onError = () => {
    console.error(`[parallax-live] video error, retrying: ${src}`);
    recover(Math.min(1000 * 2 ** failures, 30_000));
  };
  const onStalled = () => recover(3000, video.currentTime);
  const onPlaying = () => {
    failures = 0;
  };
  const onSeeked = settle;

  const syncPlayback = () => {
    if (!isActive()) {
      // Pause but keep the frame painted (never blank or drop `src`): revealing is instant.
      video.pause();
      window.clearTimeout(timer);
      timer = undefined;
      return;
    }
    settle();
    if (video.error) {
      reload();
      return;
    }
    // After a pause a span member is far off the shared clock: jump there once.
    if (span && video.paused && Number.isFinite(video.duration) && video.duration > 0) video.currentTime = spanClockPos(span.epochMs, video.duration);
    void video.play().catch((err) => {
      console.error("[parallax-live] video playback failed:", err);
    });
  };

  video.addEventListener("error", onError);
  video.addEventListener("loadedmetadata", onMetadata);
  video.addEventListener("stalled", onStalled);
  video.addEventListener("playing", onPlaying);
  video.addEventListener("seeked", onSeeked);
  const offActivity = onActivity(syncPlayback);
  const unlayout = span && !sliced ? layoutSpan(video, span) : (document.body.appendChild(video), () => {});
  const unsync = span ? clockSync(video, span.epochMs, () => settledAt) : () => {};
  syncPlayback();

  return () => {
    unsync();
    unlayout();
    offActivity();
    video.removeEventListener("seeked", onSeeked);
    video.removeEventListener("error", onError);
    video.removeEventListener("loadedmetadata", onMetadata);
    video.removeEventListener("stalled", onStalled);
    video.removeEventListener("playing", onPlaying);
    window.clearTimeout(timer);
    video.pause();
    video.removeAttribute("src");
    video.load();
    video.remove();
  };
}

function bootstrap(): void {
  const params = new URLSearchParams(window.location.search);
  const kind = params.get("kind");
  const span = parseSpan(params);

  let cleanup: (() => void) | null = null;

  if (kind === "scene") {
    const id = params.get("id")?.trim() ?? "";
    if (!id || !VALID_SCENE_IDS.has(id)) {
      console.error(`[parallax-live] missing or unknown scene id: "${id}"`);
      return;
    }
    const canvas = document.createElement("canvas");
    document.body.appendChild(canvas);
    const handle: SceneHandle = mountScene(canvas, id, span ?? undefined);
    const offActivity = onActivity(() => handle.setActive(hostActive));
    handle.setActive(hostActive);
    cleanup = () => {
      offActivity();
      handle.dispose();
      canvas.remove();
    };
  } else if (kind === "video") {
    const src = params.get("src")?.trim() ?? "";
    if (!src) {
      console.error("[parallax-live] missing video src parameter");
      return;
    }
    const fit = parseFit(params.get("fit"));
    cleanup = mountVideo(src, fit, span, span !== null && params.get("sliced") === "1");
  } else {
    console.error(
      `[parallax-live] missing or unsupported kind parameter: "${kind ?? ""}"`
    );
    return;
  }

  window.addEventListener("pagehide", () => {
    cleanup?.();
    cleanup = null;
  });
}

bootstrap();
