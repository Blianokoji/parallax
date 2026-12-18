// Typed bridge to the Rust commands in src-tauri/src/lib.rs.
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { mockApi } from "./mock";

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
  origin: "wallhaven" | "local" | "builtin";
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
  searchWallhaven: (query: string, width: number, height: number, matchRatio: boolean, page: number) =>
    invoke<Page>("search_wallhaven", { query, width, height, matchRatio, page }),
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
};

export const api: typeof real = inTauri ? real : mockApi;

/** URL the webview can load for an item's thumbnail or full source. */
export function mediaUrl(item: Item, which: "thumb" | "src"): string {
  const value = item[which];
  if (item.origin === "local" && inTauri) return convertFileSrc(value);
  return value;
}

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return "Something went wrong.";
}
