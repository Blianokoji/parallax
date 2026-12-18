// Browser-only fixture so the UI can be designed and checked with `npm run dev`
// outside Tauri. Never used inside the app (see `inTauri` in api.ts).
import type { Assignment, Fit, Item, Monitor, OnlineSource, Page } from "./api";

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
];

function score(iw: number, ih: number, sw: number, sh: number): number {
  const ai = iw / ih, as = sw / sh;
  const kept = Math.min(ai / as, as / ai);
  const res = Math.sqrt(Math.min((iw * ih * kept) / (sw * sh), 1));
  return kept * (0.6 + 0.4 * res);
}

const monitors: Monitor[] = [
  { id: "D2@-1080,-420", name: "\\\\.\\DISPLAY2", x: -1080, y: -420, width: 1080, height: 1920, scale: 1, primary: false, orientation: "portrait", ratio: "9:16", ratioQuery: "9x16" },
  { id: "D1@0,0", name: "\\\\.\\DISPLAY1", x: 0, y: 0, width: 2560, height: 1440, scale: 1.25, primary: true, orientation: "landscape", ratio: "16:9", ratioQuery: "16x9" },
  { id: "D3@2560,180", name: "\\\\.\\DISPLAY3", x: 2560, y: 180, width: 1920, height: 1080, scale: 1, primary: false, orientation: "landscape", ratio: "16:9", ratioQuery: "16x9" },
];

const assignments: Record<string, Assignment> = {
  "D3@2560,180": { fit: "cover", item: { id: "scene-aurora", kind: "scene", title: "Aurora", thumb: "aurora", src: "aurora", width: 0, height: 0, origin: "builtin" } },
};

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

let pixabayConfigured = false;
let autostart = false;
let autostartInitialized = false;

export const mockApi = {
  monitors: async () => monitors,
  async searchOnline(source: OnlineSource, query: string, width: number, height: number, matchRatio: boolean, page: number): Promise<Page> {
    await wait(350);
    if (source === "pixabay" && !pixabayConfigured) throw new Error("Add a Pixabay API key to search videos.");
    const want = width / height;
    const items: Item[] = SIZES.map(([w, h], i) => ({ w, h, i }))
      .filter(({ w, h }) => !matchRatio || Math.abs(Math.log(w / h / want)) < 0.12)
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
    return { items: [...items, ...items.map((it) => ({ ...it, id: it.id + "b" }))], lastPage: 3 };
  },
  getPixabayKey: async () => pixabayConfigured,
  setPixabayKey: async (key: string) => { pixabayConfigured = Boolean(key.trim()); },
  local: async (width: number, height: number) =>
    [[1920, 1080], [1080, 1920]].map(([w, h], i) => ({
      id: `local-${i}`, kind: "image" as const, title: `Photo ${i + 1}`, thumb: art(w, h, 200 + i * 60), src: art(w, h, 200 + i * 60), width: w, height: h, origin: "local" as const, score: score(w, h, width, height),
    })),
  removeLocal: async (_id: string) => {},
  assignments: async () => assignments,
  getAutostart: async () => autostart,
  setAutostart: async (enabled: boolean) => {
    autostart = enabled;
    autostartInitialized = true;
  },
  desktopReady: async () => true,
  async apply(monitorId: string, item: Item, fit: Fit) {
    await wait(600);
    assignments[monitorId] = { item, fit };
    if (!autostartInitialized) {
      autostart = true;
      autostartInitialized = true;
    }
  },
  async clear(monitorId: string) {
    delete assignments[monitorId];
  },
  importFiles: async () => [] as Item[],
  mediaBase: async () => "",
};
