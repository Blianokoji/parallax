// Browser-only fixture so the UI can be designed and checked with `npm run dev`
// outside Tauri. Never used inside the app (see `inTauri` in api.ts).
import type { Assignment, Fit, Item, Monitor, OnlineSource, Page, RecentEntry, SpanAssignment, SpanGroup } from "./api";

function art(w: number, h: number, hue: number): string {
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${w} ${h}">
<defs><linearGradient id="g" x1="0" y1="0" x2="0.4" y2="1">
<stop offset="0" stop-color="hsl(${hue} 45% 22%)"/><stop offset="0.6" stop-color="hsl(${hue + 30} 55% 42%)"/>
<stop offset="1" stop-color="hsl(${hue + 60} 60% 70%)"/></linearGradient></defs>
<rect width="100%" height="100%" fill="url(#g)"/>
<circle cx="${w * 0.62}" cy="${h * 0.38}" r="${Math.min(w, h) * 0.16}" fill="hsl(${hue + 40} 80% 85% / .8)"/>
<path d="M0 ${h * 0.78} Q ${w * 0.3} ${h * 0.6} ${w * 0.55} ${h * 0.75} T ${w} ${h * 0.7} V ${h} H 0Z" fill="hsl(${hue} 40% 10%)"/></svg>`;
  return `data:image/svg+xml;utf8,${encodeURIComponent(svg)}`;
}

const SIZES: [number, number][] = [
  [3840, 2160], [2560, 1440], [1080, 1920], [3440, 1440], [2560, 1600], [1440, 2560], [5120, 1440], [1920, 1080], [1200, 1920], [2880, 1800], [1080, 2340], [3840, 1600],
  [3840, 1080], [3200, 900], [7680, 2160], [2560, 1080], [5760, 1080],
];

function score(iw: number, ih: number, sw: number, sh: number): number {
  const ai = iw / ih, as = sw / sh;
  const kept = Math.min(ai / as, as / ai);
  const res = Math.sqrt(Math.min((iw * ih * kept) / (sw * sh), 1));
  return kept * (0.6 + 0.4 * res);
}

// Two 1920x1080 landscapes side by side (a 32:9 span) plus an independent portrait.
const monitors: Monitor[] = [
  { id: "D1", name: "\\\\.\\DISPLAY1", x: 0, y: 0, width: 1920, height: 1080, scale: 1, primary: true, orientation: "landscape", ratio: "16:9", ratioQuery: "16x9" },
  { id: "D2", name: "\\\\.\\DISPLAY2", x: 1920, y: 0, width: 1920, height: 1080, scale: 1.25, primary: false, orientation: "landscape", ratio: "16:9", ratioQuery: "16x9" },
  { id: "D3", name: "\\\\.\\DISPLAY3", x: 3840, y: -420, width: 1080, height: 1920, scale: 1, primary: false, orientation: "portrait", ratio: "9:16", ratioQuery: "9x16" },
];
// What src-tauri/src/monitors.rs detect_spans returns for this layout.
const spans: SpanGroup[] = [
  { id: "span:D1|D2", monitorIds: ["D1", "D2"], bounds: { x: 0, y: 0, width: 3840, height: 1080 }, axis: "horizontal", orientation: "landscape", label: "Display 1 + Display 2", ratio: "32:9", ratioQuery: "32x9" },
];

const MIN = 60_000;
const assignments: Record<string, Assignment> = {
  D3: { fit: "cover", appliedAt: Date.now() - 2 * MIN, item: { id: "scene-aurora", kind: "scene", title: "Aurora", thumb: "aurora", src: "aurora", width: 0, height: 0, origin: "builtin" } },
  D1: { fit: "cover", appliedAt: Date.now() - 38 * MIN, item: { id: "wh-mockcur", kind: "image", title: "Dusk ridge", thumb: art(3840, 2160, 18), src: art(3840, 2160, 18), width: 3840, height: 2160, origin: "wallhaven" } },
};
const spanAssignments: Record<string, SpanAssignment> = {};
/** Individual assignments a span displaced, restored on split. */
const fallbacks: Record<string, Record<string, Assignment>> = {};

const wh = (id: string, title: string, w: number, h: number, hue: number): Item => ({ id, kind: "image", title, thumb: art(w, h, hue), src: art(w, h, hue), width: w, height: h, origin: "wallhaven" });
const recentLog: Omit<RecentEntry, "missing">[] = [
  { item: assignments.D3.item, monitorId: "D3", monitorName: "\\\\.\\DISPLAY3", fit: "cover", appliedAt: assignments.D3.appliedAt },
  { item: assignments.D1.item, monitorId: "D1", monitorName: "\\\\.\\DISPLAY1", fit: "cover", appliedAt: assignments.D1.appliedAt },
  { item: wh("wh-mockpano", "Ridge panorama", 5120, 1440, 30), monitorId: "span:D1|D2", monitorName: "Display 1 + Display 2", targetKind: "span", targetId: "span:D1|D2", fit: "cover", appliedAt: Date.now() - 90 * MIN },
  { item: wh("wh-mockrec1", "Harbour fog", 1080, 1920, 200), monitorId: "D3", monitorName: "\\\\.\\DISPLAY3", fit: "cover", appliedAt: Date.now() - 3 * 60 * MIN },
  { item: wh("wh-mockrec2", "Salt flats", 2560, 1440, 120), monitorId: "D1", monitorName: "\\\\.\\DISPLAY1", fit: "contain", appliedAt: Date.now() - 26 * 60 * MIN },
  { item: { ...wh("local-9", "Holiday panorama", 5120, 1440, 300), origin: "local" }, monitorId: "D2", monitorName: "\\\\.\\DISPLAY2", fit: "cover", appliedAt: Date.now() - 3 * 24 * 60 * MIN },
];
const missingIds = new Set(["local-9"]);

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

let pixabayConfigured = false;
let autostart = false;
let optimizeVideos = true;
let autostartInitialized = false;

function dissolve(spanId: string, except?: string) {
  for (const [id, a] of Object.entries(fallbacks[spanId] ?? {})) if (id !== except) assignments[id] = a;
  delete fallbacks[spanId];
  delete spanAssignments[spanId];
}

function log(entry: Omit<RecentEntry, "missing">) {
  const key = (e: { item: Item; monitorId: string }) => `${e.item.id || e.item.src}|${e.monitorId}`;
  const rest = recentLog.filter((e) => key(e) !== key(entry));
  recentLog.splice(0, recentLog.length, entry, ...rest.slice(0, 49));
  if (!autostartInitialized) {
    autostart = true;
    autostartInitialized = true;
  }
}

export const mockApi = {
  monitors: async () => monitors,
  async searchOnline(source: OnlineSource, query: string, width: number, height: number, matchRatio: boolean, page: number): Promise<Page> {
    await wait(350);
    if (source === "pixabay" && !pixabayConfigured) throw new Error("Add a Pixabay API key to search videos.");
    // Mirrors suggest::rank: ratio matches (>= 90% kept, >= 80% coverage), native first.
    const kept = (w: number, h: number) => Math.min(w / h / (width / height), width / height / (w / h));
    const matches = (w: number, h: number) => kept(w, h) >= 0.9 && Math.min(w / width, h / height) >= 0.8;
    const native = (w: number, h: number) => w >= width && h >= height;
    const items: Item[] = SIZES.map(([w, h], i) => ({ w, h, i }))
      .filter(({ w, h }) => !matchRatio || matches(w, h))
      .sort((a, b) => Number(matches(b.w, b.h)) - Number(matches(a.w, a.h)) || Number(native(b.w, b.h)) - Number(native(a.w, a.h)) || kept(b.w, b.h) - kept(a.w, a.h) || a.i - b.i)
      .map(({ w, h, i }) => ({
        id: `${source}-mock${page}${i}`,
        kind: source === "pixabay" ? "video" : "image",
        title: `${query || source} · sample ${i + 1}`,
        thumb: art(w, h, (i * 47 + page * 90) % 360),
        src: art(w, h, (i * 47 + page * 90) % 360),
        width: w,
        height: h,
        origin: source,
        score: score(w, h, width, height),
      }));
    return { items: [...items, ...items.map((it) => ({ ...it, id: it.id + "b" }))], lastPage: 3, broad: false };
  },
  getPixabayKey: async () => pixabayConfigured,
  setPixabayKey: async (key: string) => { pixabayConfigured = Boolean(key.trim()); },
  spans: async () => spans,
  local: async (width: number, height: number) =>
    [[1920, 1080], [1080, 1920], [3840, 1080]].map(([w, h], i) => ({
      id: `local-${i}`, kind: "image" as const, title: `Photo ${i + 1}`, thumb: art(w, h, 200 + i * 60), src: art(w, h, 200 + i * 60), width: w, height: h, origin: "local" as const, score: score(w, h, width, height),
    })),
  removeLocal: async (_id: string) => {},
  assignments: async () => assignments,
  spanAssignments: async () => spanAssignments,
  recent: async (width: number, height: number): Promise<RecentEntry[]> =>
    recentLog.map((e) => ({
      ...e,
      missing: missingIds.has(e.item.id),
      item: { ...e.item, score: e.item.width ? score(e.item.width, e.item.height, width, height) : null },
    })),
  async removeRecent(appliedAt: number, itemId: string, monitorId: string) {
    const i = recentLog.findIndex((e) => e.appliedAt === appliedAt && e.item.id === itemId && e.monitorId === monitorId);
    if (i >= 0) recentLog.splice(i, 1);
  },
  clearRecent: async () => {
    recentLog.length = 0;
  },
  getAutostart: async () => autostart,
  setAutostart: async (enabled: boolean) => {
    autostart = enabled;
    autostartInitialized = true;
  },
  getOptimizeLiveVideos: async () => optimizeVideos,
  setOptimizeLiveVideos: async (enabled: boolean) => {
    optimizeVideos = enabled;
  },
  desktopReady: async () => true,
  async apply(monitorId: string, item: Item, fit: Fit) {
    await wait(600);
    const owner = Object.keys(spanAssignments).find((id) => spanAssignments[id].monitorIds.includes(monitorId));
    if (owner) dissolve(owner, monitorId);
    const appliedAt = Date.now();
    assignments[monitorId] = { item, fit, appliedAt };
    const m = monitors.find((x) => x.id === monitorId);
    log({ item: { ...item, score: null }, monitorId, monitorName: m?.name ?? monitorId, targetKind: "monitor", targetId: monitorId, fit, appliedAt });
  },
  async clear(monitorId: string) {
    const owner = Object.keys(spanAssignments).find((id) => spanAssignments[id].monitorIds.includes(monitorId));
    if (owner) dissolve(owner);
    else delete assignments[monitorId];
  },
  async applySpan(spanId: string, item: Item, fit: Fit) {
    await wait(900);
    const span = spans.find((s) => s.id === spanId);
    if (!span) throw new Error("Those displays can't be spanned any more. Re-detect displays and try again.");
    const kept = fallbacks[spanId] ?? {};
    for (const id of span.monitorIds) {
      if (assignments[id]) kept[id] = assignments[id];
      delete assignments[id];
    }
    fallbacks[spanId] = kept;
    const appliedAt = Date.now();
    spanAssignments[spanId] = { item, fit, appliedAt, monitorIds: span.monitorIds, axis: span.axis, bounds: span.bounds, suspended: false };
    log({ item: { ...item, score: null }, monitorId: spanId, monitorName: span.label, targetKind: "span", targetId: spanId, fit, appliedAt });
  },
  async splitSpan(spanId: string) {
    await wait(300);
    dissolve(spanId);
  },
  importFiles: async () => [] as Item[],
  mediaBase: async () => "",
};
