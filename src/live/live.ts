// OWNER: Neon. Entry for live.html.
import { SCENES, mountScene, type SceneHandle } from "./scenes";

type FitMode = "cover" | "contain" | "fill";

const VALID_FITS = new Set<FitMode>(["cover", "contain", "fill"]);
const VALID_SCENE_IDS = new Set<string>(SCENES.map((scene) => scene.id));

function parseFit(raw: string | null): FitMode {
  if (!raw) return "cover";
  if (VALID_FITS.has(raw as FitMode)) return raw as FitMode;
  console.warn(`[parallax-live] unknown fit "${raw}", defaulting to "cover"`);
  return "cover";
}

function mountVideo(src: string, fit: FitMode): () => void {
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
  document.body.appendChild(video);
  syncPlayback();

  return () => {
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

  let cleanup: (() => void) | null = null;

  if (kind === "scene") {
    const id = params.get("id")?.trim() ?? "";
    if (!id || !VALID_SCENE_IDS.has(id)) {
      console.error(`[parallax-live] missing or unknown scene id: "${id}"`);
      return;
    }
    const canvas = document.createElement("canvas");
    document.body.appendChild(canvas);
    const handle: SceneHandle = mountScene(canvas, id);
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
    cleanup = mountVideo(src, fit);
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
