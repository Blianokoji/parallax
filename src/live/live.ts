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

/** Drift beyond this nudges playback speed; beyond SEEK_DRIFT it jumps. */
const MAX_DRIFT = 0.04;
const SEEK_DRIFT = 1;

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

function clockSync(video: HTMLVideoElement, epochMs: number): () => void {
  const correct = () => {
    const d = video.duration;
    if (!Number.isFinite(d) || d <= 0 || video.paused || video.seeking || video.readyState < 2) return;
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

function mountVideo(src: string, fit: FitMode, span: SpanView | null): () => void {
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
  video.style.objectFit = fit;
  // Own compositor layer: frames go straight to the GPU instead of repainting the page.
  video.style.willChange = "transform";
  video.style.transform = "translateZ(0)";
  video.src = src;

  // Brief buffering or a dropped connection must never freeze the wallpaper:
  // reload from the same position, backing off up to 30 s between attempts.
  let failures = 0;
  let timer: number | undefined;
  let deferred = false; // a retry came due while hidden; run it when visible again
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
    if (!document.hidden) void video.play().catch(() => {});
  };
  const recover = (delay: number) => {
    if (timer !== undefined) return;
    timer = window.setTimeout(() => {
      timer = undefined;
      if (document.hidden) deferred = true;
      else reload();
    }, delay);
  };
  const onError = () => {
    console.error(`[parallax-live] video error, retrying: ${src}`);
    recover(Math.min(1000 * 2 ** failures, 30_000));
  };
  const onStalled = () => recover(3000);
  const onPlaying = () => {
    failures = 0;
  };

  const syncPlayback = () => {
    if (document.hidden) {
      video.pause();
    } else {
      if (deferred) {
        deferred = false;
        reload();
      }
      void video.play().catch((err) => {
        console.error("[parallax-live] video playback failed:", err);
      });
    }
  };

  video.addEventListener("error", onError);
  video.addEventListener("loadedmetadata", onMetadata);
  video.addEventListener("stalled", onStalled);
  video.addEventListener("playing", onPlaying);
  document.addEventListener("visibilitychange", syncPlayback);
  const unlayout = span ? layoutSpan(video, span) : (document.body.appendChild(video), () => {});
  const unsync = span ? clockSync(video, span.epochMs) : () => {};
  syncPlayback();

  return () => {
    unsync();
    unlayout();
    document.removeEventListener("visibilitychange", syncPlayback);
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
    cleanup = () => {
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
    cleanup = mountVideo(src, fit, span);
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
