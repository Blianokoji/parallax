// Typed bridge to the Rust commands in src-tauri/src/lib.rs.
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { mockApi } from "./mock";

export type OnlineSource = "wallhaven" | "wikimedia" | "cma" | "pixabay";
export type Kind = "image" | "video" | "scene";
export type Fit = "cover" | "contain" | "fill";
export type Orientation = "landscape" | "portrait" | "square";

export interface Monitor {
  id: string;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  scale: number;
  primary: boolean;
  orientation: Orientation;
  ratio: string;
  ratioQuery: string;
}

export interface Item {
  id: string;
  kind: Kind;
  title: string;
  thumb: string;
  src: string;
  width: number;
  height: number;
  origin: OnlineSource | "local" | "builtin";
  score?: number | null;
}

export interface Assignment {
  item: Item;
  fit: Fit;
  /** Unix ms of the last apply; 0 for wallpapers applied before history existed. */
  appliedAt: number;
}

/** One logged apply. `missing` = a local file that is no longer on disk. */
export interface RecentEntry {
  item: Item;
  monitorId: string;
  monitorName: string;
  fit: Fit;
  appliedAt: number;
  missing: boolean;
}

export interface Page {
  items: Item[];
  lastPage: number;
}

export const inTauri = "__TAURI_INTERNALS__" in window;

const real = {
  monitors: () => invoke<Monitor[]>("get_monitors"),
  searchOnline: (source: OnlineSource, query: string, width: number, height: number, matchRatio: boolean, page: number) =>
    invoke<Page>("search_online", { source, query, width, height, matchRatio, page }),
  getPixabayKey: () => invoke<boolean>("get_pixabay_key"),
  setPixabayKey: (key: string) => invoke<void>("set_pixabay_key", { key }),
  local: (width: number, height: number) => invoke<Item[]>("get_local", { width, height }),
  removeLocal: (id: string) => invoke<void>("remove_local", { id }),
  assignments: () => invoke<Record<string, Assignment>>("get_assignments"),
  recent: (width: number, height: number) => invoke<RecentEntry[]>("get_recent", { width, height }),
  removeRecent: (appliedAt: number, itemId: string, monitorId: string) => invoke<void>("remove_recent", { appliedAt, itemId, monitorId }),
  clearRecent: () => invoke<void>("clear_recent"),
  getAutostart: () => invoke<boolean>("get_autostart"),
  setAutostart: (enabled: boolean) => invoke<void>("set_autostart", { enabled }),
  desktopReady: () => invoke<boolean>("desktop_status"),
  apply: (monitorId: string, item: Item, fit: Fit) => invoke<void>("apply", { monitorId, item, fit }),
  clear: (monitorId: string) => invoke<void>("clear", { monitorId }),
  // The file picker runs in Rust so the webview can never name arbitrary paths.
  importFiles: () => invoke<Item[]>("import_files"),
  mediaBase: () => invoke<string>("get_media_base"),
};

export const api: typeof real = inTauri ? real : mockApi;

let mediaBase = "";
/** Loopback streaming server (`http://127.0.0.1:<port>/media/<token>`); call once before rendering. */
export async function initMedia(): Promise<void> {
  if (inTauri) mediaBase = await real.mediaBase().catch(() => "");
}

/** True when `item.thumb` is a separate poster image rather than the source file itself. */
export const hasPoster = (item: Item) => !!item.thumb && item.thumb !== item.src;

/** URL the webview can load for an item's thumbnail or full source. */
export function mediaUrl(item: Item, which: "thumb" | "src"): string {
  const value = item[which];
  if (item.origin !== "local" || !inTauri) return value;
  // Local files stream from the loopback server (ids registered by the backend);
  // asset:// is only a fallback because it bounces every chunk through the UI thread.
  if (mediaBase) return `${mediaBase}/${which === "thumb" && hasPoster(item) ? "thumb-" : ""}${item.id}`;
  return convertFileSrc(value);
}

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return "Something went wrong.";
}
