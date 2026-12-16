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
  video.style.objectFit = fit;
  video.src = src;

  const onError = () => {
    console.error(`[parallax-live] failed to load video: ${src}`);
  };

  const syncPlayback = () => {
    if (document.hidden) {
      video.pause();
    } else {
      void video.play().catch((err) => {
        console.error("[parallax-live] video playback failed:", err);
      });
    }
  };

  video.addEventListener("error", onError);
  document.addEventListener("visibilitychange", syncPlayback);
  document.body.appendChild(video);
  syncPlayback();

  return () => {
    document.removeEventListener("visibilitychange", syncPlayback);
    video.removeEventListener("error", onError);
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
