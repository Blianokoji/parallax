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
