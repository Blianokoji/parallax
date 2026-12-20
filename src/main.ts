import "@fontsource/ibm-plex-sans/400.css";
import "@fontsource/ibm-plex-sans/500.css";
import "@fontsource/ibm-plex-sans/600.css";
import "@fontsource/ibm-plex-mono/400.css";
import "@fontsource/ibm-plex-mono/500.css";
import "./styles.css";
import { listen } from "@tauri-apps/api/event";
import { api, errorText, hasPoster, inTauri, initMedia, mediaUrl, type Assignment, type Fit, type Item, type Monitor, type OnlineSource, type Orientation, type ProxyState, type ProxyStatus, type Rect, type RecentEntry, type SpanAssignment, type SpanGroup } from "./api";
import { icon } from "./icons";
import { SCENES, mountScene, type SceneHandle } from "./live/scenes";

type Tab = "online" | "local" | "scenes" | "recent";
type Region = "map" | "library" | "inspector";

const state = {
  monitors: [] as Monitor[],
  spans: [] as SpanGroup[],
  /** A monitor id or a span id (`span:…`). */
  selected: null as string | null,
  assignments: {} as Record<string, Assignment>,
  spanAssignments: {} as Record<string, SpanAssignment>,
  tab: "online" as Tab,
  source: "wallhaven" as OnlineSource,
  pixabayConfigured: false,
  editingPixabayKey: false,
  query: "",
  matchRatio: true,
  page: 1,
  lastPage: 1,
  broad: false,
  results: [] as Item[],
  local: [] as Item[],
  recent: [] as RecentEntry[],
  loading: false,
  libraryError: null as { message: string; page: number } | null,
  preview: null as Item | null,
  fit: "cover" as Fit,
  busy: false,
  status: null as { tone: "ok" | "err"; text: string } | null,
  desktopReady: true,
  /** Latest optimization status per monitor or span id. */
  proxy: {} as Record<string, ProxyStatus>,
};

const SOURCE_LABEL: Record<OnlineSource, string> = {
  wallhaven: "Wallhaven",
  wikimedia: "Wikimedia",
  cma: "Cleveland Art",
  pixabay: "Pixabay Video",
};

const FIT_LABEL: Record<Fit, string> = { cover: "Fill", contain: "Fit", fill: "Stretch" };
const FIT_HINT: Record<Fit, string> = {
  cover: "Fills the screen; edges outside the ratio are cropped.",
  contain: "Shows the whole image; empty bands where ratios differ.",
  fill: "Stretches to the screen; may distort.",
};
const sceneItems: Item[] = SCENES.map((s) => ({ id: `scene-${s.id}`, kind: "scene", title: s.name, thumb: s.id, src: s.id, width: 0, height: 0, origin: "builtin" }));

// ---------- helpers ----------
const $ = <T extends HTMLElement>(sel: string) => document.querySelector(sel) as T;
const esc = (s: string) => s.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
const fmt = (n: number) => n.toLocaleString("en-US").replace(/,/g, " ");
const selectedMonitor = () => state.monitors.find((m) => m.id === state.selected) ?? null;
const selectedSpan = () => state.spans.find((s) => s.id === state.selected) ?? null;

/** What the library is scored for: one display, or a span's union bounds. */
interface Target {
  id: string;
  kind: "monitor" | "span";
  label: string;
  width: number;
  height: number;
  ratio: string;
  orientation: Orientation;
}
function selectedTarget(): Target | null {
  const sp = selectedSpan();
  if (sp) return { id: sp.id, kind: "span", label: sp.label, width: sp.bounds.width, height: sp.bounds.height, ratio: sp.ratio, orientation: sp.orientation };
  const m = selectedMonitor();
  return m ? { id: m.id, kind: "monitor", label: displayName(m), width: m.width, height: m.height, ratio: m.ratio, orientation: m.orientation } : null;
}
/** Requests made for one target must not land on another, even one with the same id. */
const targetKey = (t: Target | null) => (t ? `${t.id}|${t.width}x${t.height}` : "");

/** The span (active or suspended) that owns a display. */
function owningSpan(monitorId: string): [string, SpanAssignment] | null {
  return Object.entries(state.spanAssignments).find(([, s]) => s.monitorIds.includes(monitorId)) ?? null;
}
function spanLabel(id: string, s?: { monitorIds: string[] }): string {
  const group = state.spans.find((g) => g.id === id);
  if (group) return group.label;
  return (s?.monitorIds ?? [])
    .map((m) => {
      const mon = state.monitors.find((x) => x.id === m);
      return mon ? displayName(mon) : "Disconnected display";
    })
    .join(" + ");
}
const entryLabel = (e: RecentEntry) => (e.targetKind === "span" ? e.monitorName : displayName({ name: e.monitorName }));
const pct = (s: number) => `${Math.round(s * 100)}%`;

const KIND_LABEL = { image: "Image", video: "Live video", scene: "Live scene" } as const;

/** "Just now", "2m ago", "3h ago", "4d ago"; 0 = applied before history existed. */
function ago(ms: number): string {
  if (!ms) return "Earlier";
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 45) return "Just now";
  if (s < 3600) return `${Math.max(1, Math.round(s / 60))}m ago`;
  if (s < 86400) return `${Math.round(s / 3600)}h ago`;
  return `${Math.round(s / 86400)}d ago`;
}
const timeTag = (ms: number) => `<span class="mono" data-at="${ms}">${ago(ms)}</span>`;

function displayName(m: { name: string }): string {
  const n = /DISPLAY(\d+)/i.exec(m.name);
  return n ? `Display ${n[1]}` : m.name;
}

const handles: Record<Region, SceneHandle[]> = { map: [], library: [], inspector: [] };
const REGION_ROOT: Record<Region, string> = { map: "#drawing", library: "#grid", inspector: "#inspector" };

/** Releases the decoder and buffers now; detached <video> elements otherwise linger until GC. */
function releaseVideo(v: HTMLVideoElement) {
  v.pause();
  v.removeAttribute("src");
  v.load();
}

function disposeRegion(r: Region) {
  handles[r].forEach((h) => h.dispose());
  handles[r] = [];
  document.querySelectorAll<HTMLVideoElement>(`${REGION_ROOT[r]} video`).forEach(releaseVideo);
}

// A hidden window shouldn't keep decoding the inspector preview.
document.addEventListener("visibilitychange", () => {
  document.querySelectorAll<HTMLVideoElement>("#inspector video").forEach((v) => (document.hidden ? v.pause() : void v.play().catch(() => {})));
});

/** Media element for an item at a given fit. Scenes get a live canvas. */
function media(item: Item, fit: Fit, region: Region, opts: { full?: boolean } = {}): HTMLElement {
  if (item.kind === "scene") {
    const c = document.createElement("canvas");
    c.className = "media";
    requestAnimationFrame(() => {
      if (c.isConnected) handles[region].push(mountScene(c, item.src));
    });
    return c;
  }
  const playing = item.kind === "video" && item.origin !== "pixabay" && region === "inspector";
  if (item.kind === "video" && item.origin !== "pixabay" && !playing && !hasPoster(item)) {
    // No poster image (ffmpeg missing): a paused first frame. Grid and map never play video.
    const v = document.createElement("video");
    Object.assign(v, { muted: true, playsInline: true, preload: "metadata", disablePictureInPicture: true });
    v.src = `${mediaUrl(item, "src")}#t=0.1`;
    v.className = "media";
    v.style.objectFit = fit;
    return v;
  }
  if (playing) {
    const v = document.createElement("video");
    Object.assign(v, { muted: true, loop: true, autoplay: !document.hidden, playsInline: true, preload: "auto", disablePictureInPicture: true });
    v.src = mediaUrl(item, "src");
    v.className = "media";
    v.style.objectFit = fit;
    return v;
  }
  const img = document.createElement("img");
  img.className = "media";
  img.alt = "";
  img.decoding = "async";
  img.loading = "lazy";
  if (item.thumb) img.src = mediaUrl(item, opts.full && item.origin === "local" ? "src" : "thumb");
  img.style.objectFit = fit;
  return img;
}

/** Cropped bands for a cover fit, as fractions of the image: [axis, band]. */
function cropBands(iw: number, ih: number, sw: number, sh: number): ["x" | "y", number] | null {
  if (!iw || !ih || !sw || !sh) return null;
  const ai = iw / ih, as = sw / sh;
  if (Math.abs(Math.log(ai / as)) < 0.01) return null;
  return ai > as ? ["x", (1 - as / ai) / 2] : ["y", (1 - ai / as) / 2];
}

// ---------- skeleton ----------
$("#app").innerHTML = `
<header class="bar">
  <div class="brand">
    <svg class="mark" viewBox="0 0 24 24" aria-hidden="true"><rect x="2.5" y="6" width="11" height="13" rx="1"/><rect x="10.5" y="4" width="11" height="8" rx="1"/></svg>
    <span>Parallax</span>
  </div>
  <p class="sheet-meta" id="sheet-meta" aria-live="polite"></p>
  <label class="switch login-switch"><input id="optimize" type="checkbox" disabled/><span class="track" aria-hidden="true"></span>Optimize videos</label>
  <label class="switch login-switch"><input id="autostart" type="checkbox" disabled/><span class="track" aria-hidden="true"></span>Start on login</label>
  <button class="icon-btn" id="refresh" title="Re-detect displays" aria-label="Re-detect displays">${icon("refresh")}</button>
</header>
<main class="sheet">
  <section class="layout" aria-labelledby="layout-h">
    <h2 id="layout-h" class="sr-only">Display layout</h2>
    <div class="drawing" id="drawing" role="radiogroup" aria-label="Displays"></div>
    <div class="spans-layer" id="spans" role="group" aria-label="Span displays"></div>
  </section>
  <section class="library" aria-labelledby="lib-h">
    <div class="lib-head">
      <h2 id="lib-h">Library</h2>
      <div class="tabs" role="tablist" aria-label="Sources">
        <button role="tab" data-tab="online">${icon("star")}Online</button>
        <button role="tab" data-tab="local">${icon("image")}My files</button>
        <button role="tab" data-tab="scenes">${icon("wave")}Live scenes</button>
        <button role="tab" data-tab="recent">${icon("clock")}Recent</button>
      </div>
      <div class="lib-tools" id="lib-tools"></div>
    </div>
    <p class="lib-sub" id="lib-sub"></p>
    <div class="grid-scroll" id="grid-scroll"><div class="grid" id="grid"></div></div>
  </section>
  <aside class="inspector" id="inspector" aria-label="Selected display"></aside>
</main>`;

// ---------- map ----------
/** Which sides of `m` have no neighbouring display within a dimension line's reach. */
function freeSides(m: { id: string } & Rect, all: ({ id: string } & Rect)[]) {
  const gap = Math.max(m.width, m.height) * 0.08;
  const others = all.filter((o) => o.id !== m.id);
  const overlapsY = (o: Rect) => o.y < m.y + m.height && o.y + o.height > m.y;
  const overlapsX = (o: Rect) => o.x < m.x + m.width && o.x + o.width > m.x;
  return {
    right: !others.some((o) => overlapsY(o) && o.x >= m.x + m.width - 1 && o.x - (m.x + m.width) < gap),
    left: !others.some((o) => overlapsY(o) && o.x + o.width <= m.x + 1 && m.x - (o.x + o.width) < gap),
    top: !others.some((o) => overlapsX(o) && o.y + o.height <= m.y + 1 && m.y - (o.y + o.height) < gap),
    bottom: !others.some((o) => overlapsX(o) && o.y >= m.y + m.height - 1 && o.y - (m.y + m.height) < gap),
  };
}

const drawing = $("#drawing");
const spansLayer = $("#spans");

/** Bracket rows: horizontal spans stack below the drawing, vertical ones to its right, and
 * overlapping candidates (a pair inside a triple) take separate rows. */
function bracketLevels(spans: SpanGroup[]): Map<string, number> {
  const levels = new Map<string, number>();
  const placed: SpanGroup[] = [];
  const range = (s: SpanGroup) => (s.axis === "horizontal" ? [s.bounds.x, s.bounds.x + s.bounds.width] : [s.bounds.y, s.bounds.y + s.bounds.height]);
  for (const s of [...spans].sort((a, b) => a.monitorIds.length - b.monitorIds.length || range(a)[0] - range(b)[0])) {
    const [a0, a1] = range(s);
    const taken = new Set(placed.filter((o) => o.axis === s.axis && range(o)[0] < a1 && a0 < range(o)[1]).map((o) => levels.get(o.id)));
    let level = 0;
    while (taken.has(level)) level++;
    levels.set(s.id, level);
    placed.push(s);
  }
  return levels;
}

/** clip-path through a span's member rectangles, in the span box's CSS pixels. */
function memberClip(ids: string[], bounds: Rect, s: number): string {
  const d = ids
    .map((id) => state.monitors.find((m) => m.id === id))
    .filter((m): m is Monitor => !!m)
    .map((m) => {
      const x = (m.x - bounds.x) * s, y = (m.y - bounds.y) * s, w = m.width * s, h = m.height * s;
      return `M${x} ${y}H${x + w}V${y + h}H${x}Z`;
    })
    .join("");
  return `path("${d}")`;
}

function renderMap() {
  disposeRegion("map");
  const ms = state.monitors;
  spansLayer.replaceChildren();
  if (!ms.length) {
    drawing.innerHTML = `<p class="empty-note">No displays detected. Select ${icon("refresh", "icon inline")} to try again.</p>`;
    return;
  }
  const levels = bracketLevels(state.spans);
  const rows = (axis: SpanGroup["axis"]) => Math.max(0, ...state.spans.filter((g) => g.axis === axis).map((g) => (levels.get(g.id) ?? 0) + 1));
  const ROW = 34;
  const minX = Math.min(...ms.map((m) => m.x)), minY = Math.min(...ms.map((m) => m.y));
  const maxX = Math.max(...ms.map((m) => m.x + m.width)), maxY = Math.max(...ms.map((m) => m.y + m.height));
  const pad = { x: 56, top: 44, bottom: 26 + rows("horizontal") * ROW, right: rows("vertical") * ROW };
  const box = drawing.getBoundingClientRect();
  if (box.width < 40 || box.height < 40) return;
  const s = Math.min((box.width - pad.x * 2 - pad.right) / (maxX - minX), (box.height - pad.top - pad.bottom) / (maxY - minY));
  const offX = (box.width - pad.right - (maxX - minX) * s) / 2, offY = pad.top + (box.height - pad.top - pad.bottom - (maxY - minY) * s) / 2;
  const at = (r: Rect) => ({ left: offX + (r.x - minX) * s, top: offY + (r.y - minY) * s, width: r.width * s, height: r.height * s });
  const px = (v: ReturnType<typeof at>) => ({ left: `${v.left}px`, top: `${v.top}px`, width: `${v.width}px`, height: `${v.height}px` });

  const selSpan = selectedSpan();
  // One continuous picture per span on show: the selected span's preview or current
  // wallpaper, and every other active span. A member previewing its own wallpaper opts out.
  const shownSpans: { ids: string[]; bounds: Rect; item: Item; fit: Fit }[] = [];
  if (selSpan) {
    const cur = state.spanAssignments[selSpan.id];
    const shown = state.preview ? { item: state.preview, fit: state.fit } : cur && !cur.suspended ? cur : null;
    if (shown) shownSpans.push({ ids: selSpan.monitorIds, bounds: selSpan.bounds, item: shown.item, fit: shown.fit });
  }
  for (const [id, a] of Object.entries(state.spanAssignments)) {
    if (a.suspended || id === selSpan?.id || !a.monitorIds.every((m) => ms.some((x) => x.id === m))) continue;
    if (state.preview && a.monitorIds.includes(state.selected ?? "")) continue;
    shownSpans.push({ ids: a.monitorIds, bounds: a.bounds, item: a.item, fit: a.fit });
  }
  const covered = new Set(shownSpans.flatMap((x) => x.ids));

  drawing.replaceChildren();
  for (const sp of shownSpans) {
    const layer = document.createElement("div");
    layer.className = "span-media";
    Object.assign(layer.style, px(at(sp.bounds)), { clipPath: memberClip(sp.ids, sp.bounds, s) });
    layer.append(media(sp.item, sp.item.kind === "scene" ? "cover" : sp.fit, "map"));
    drawing.append(layer);
  }
  for (const m of ms) {
    const sel = m.id === state.selected;
    const owner = owningSpan(m.id);
    const inSpan = covered.has(m.id) && !(sel && state.preview);
    const el = document.createElement("button");
    el.className = `screen${sel ? " is-selected" : ""}${inSpan ? " in-span" : ""}`;
    el.setAttribute("role", "radio");
    el.setAttribute("aria-checked", String(sel));
    el.setAttribute("aria-label", `${displayName(m)}, ${m.width} by ${m.height}, ${m.orientation}${owner ? `, part of ${spanLabel(owner[0], owner[1])}` : ""}`);
    Object.assign(el.style, px(at(m)));

    const active: Assignment | SpanAssignment | undefined = state.assignments[m.id] ?? (owner && !owner[1].suspended ? owner[1] : undefined);
    const shown = sel && state.preview ? { item: state.preview, fit: state.fit } : inSpan ? null : state.assignments[m.id];
    const frame = document.createElement("div");
    frame.className = "screen-media";
    if (shown) frame.append(media(shown.item, shown.fit, "map"));
    else if (!inSpan) frame.innerHTML = `<span class="screen-empty">System wallpaper</span>`;
    el.append(frame);

    const live = active && active.item.kind !== "image";
    el.title = active ? `${displayName(m)} · ${active.item.title}` : `${displayName(m)} · System wallpaper`;
    el.insertAdjacentHTML(
      "beforeend",
      `<span class="tag"><b>${esc(displayName(m))}</b><span class="mono">${m.ratio}</span>${m.primary ? '<span class="mono dim">main</span>' : ""}${active ? `<span class="tag-title">${esc(active.item.title)}</span>` : ""}${live ? `<span class="live" title="Live wallpaper running">${icon("live", "icon tiny")}</span>` : ""}</span>
       ${sel && state.preview ? '<span class="rev">Preview</span>' : ""}`,
    );
    if (sel) {
      const side = freeSides(m, ms);
      const h = side.top ? "top" : side.bottom ? "bottom" : "in-top";
      const v = side.right ? "right" : side.left ? "left" : "in-right";
      el.insertAdjacentHTML(
        "beforeend",
        `<span class="dim-h ${h}" aria-hidden="true"><span class="mono">${fmt(m.width)}</span></span><span class="dim-v ${v}" aria-hidden="true"><span class="mono">${fmt(m.height)}</span></span>`,
      );
    }
    el.addEventListener("click", () => selectTarget(m.id));
    el.addEventListener("keydown", (e) => {
      const i = ms.indexOf(m);
      const next = e.key === "ArrowRight" || e.key === "ArrowDown" ? ms[(i + 1) % ms.length] : e.key === "ArrowLeft" || e.key === "ArrowUp" ? ms[(i - 1 + ms.length) % ms.length] : null;
      if (next) {
        e.preventDefault();
        selectTarget(next.id);
        requestAnimationFrame(() => (drawing.querySelector(".is-selected") as HTMLElement | null)?.focus());
      }
    });
    // Roving focus: the selected display, or the first one while a span is selected.
    if (!(sel || (selSpan && m === ms[0]))) el.tabIndex = -1;
    drawing.append(el);
  }

  if (selSpan) {
    // Redline the span's bounding elevation, combined dimensions on its free sides.
    const outline = document.createElement("div");
    outline.className = "span-outline";
    Object.assign(outline.style, px(at(selSpan.bounds)));
    const side = freeSides({ id: selSpan.id, ...selSpan.bounds }, ms.filter((m) => !selSpan.monitorIds.includes(m.id)));
    const h = side.top ? "top" : side.bottom ? "bottom" : "in-top";
    const v = side.right ? "right" : side.left ? "left" : "in-right";
    outline.innerHTML = `<span class="dim-h ${h}" aria-hidden="true"><span class="mono">${fmt(selSpan.bounds.width)}</span></span><span class="dim-v ${v}" aria-hidden="true"><span class="mono">${fmt(selSpan.bounds.height)}</span></span>${state.preview ? '<span class="rev">Preview</span>' : ""}`;
    drawing.append(outline);
  }

  for (const sp of state.spans) {
    const r = at(sp.bounds);
    const horizontal = sp.axis === "horizontal";
    const on = sp.id === state.selected;
    const active = state.spanAssignments[sp.id];
    const b = document.createElement("button");
    b.type = "button";
    b.className = `span-bracket ${sp.axis}${on ? " is-selected" : ""}${active && !active.suspended ? " is-active" : ""}`;
    b.setAttribute("aria-pressed", String(on));
    b.setAttribute("aria-label", `Span displays ${sp.label}, ${sp.bounds.width} by ${sp.bounds.height}, ${sp.ratio}${active ? (active.suspended ? ", suspended" : `, showing ${active.item.title}`) : ""}`);
    b.title = `Span displays · ${sp.label}`;
    const offset = 10 + (levels.get(sp.id) ?? 0) * ROW;
    Object.assign(
      b.style,
      horizontal
        ? { left: `${r.left}px`, top: `${r.top + r.height + offset}px`, width: `${r.width}px` }
        : { left: `${r.left + r.width + offset}px`, top: `${r.top}px`, height: `${r.height}px` },
    );
    // Ticks where members meet, like a chain of dimension lines.
    const seams = sp.monitorIds.slice(1).flatMap((id) => {
      const m = state.monitors.find((x) => x.id === id);
      if (!m) return [];
      return [horizontal ? ((m.x - sp.bounds.x) / sp.bounds.width) * 100 : ((m.y - sp.bounds.y) / sp.bounds.height) * 100];
    });
    b.innerHTML = `<span class="rule" aria-hidden="true">${seams.map((p) => `<i style="--at:${p.toFixed(3)}%"></i>`).join("")}</span><span class="lbl">${active && !active.suspended ? '<span class="live-dot" aria-hidden="true"></span>' : icon("span", "icon tiny")}Span ${sp.monitorIds.length} displays <span class="mono">${esc(sp.ratio)}</span></span>`;
    b.addEventListener("click", () => selectTarget(sp.id));
    spansLayer.append(b);
  }
  const vw = maxX - minX, vh = maxY - minY;
  $("#sheet-meta").innerHTML = `<span>${ms.length} display${ms.length > 1 ? "s" : ""}</span><span class="mono">${fmt(vw)} × ${fmt(vh)} virtual</span>`;
}
let mapSize = "";
new ResizeObserver(([entry]) => {
  const size = `${Math.round(entry.contentRect.width)}x${Math.round(entry.contentRect.height)}`;
  if (size === mapSize) return; // nothing to re-lay-out
  mapSize = size;
  renderMap();
}).observe(drawing);

// ---------- library ----------
function currentItems(): Item[] {
  if (state.tab === "scenes") return sceneItems;
  if (state.tab === "recent") return state.recent.map((r) => r.item);
  const list = state.tab === "local" ? state.local : state.results;
  return state.tab === "local" ? [...list].sort((a, b) => (b.score ?? 0) - (a.score ?? 0)) : list;
}

function renderLibraryChrome() {
  const m = selectedTarget();
  document.querySelectorAll<HTMLButtonElement>("[data-tab]").forEach((b) => {
    const on = b.dataset.tab === state.tab;
    b.setAttribute("aria-selected", String(on));
    b.tabIndex = on ? 0 : -1;
  });
  const tools = $("#lib-tools");
  if (state.tab === "online") {
    const sourceLabel = SOURCE_LABEL[state.source];
    tools.innerHTML = `
      <select class="source-select" id="online-source" aria-label="Wallpaper source">
        ${Object.entries(SOURCE_LABEL).map(([id, label]) => `<option value="${id}" ${id === state.source ? "selected" : ""}>${label}</option>`).join("")}
      </select>
      <form class="search" id="search" role="search">
        ${icon("search")}<input id="q" type="search" placeholder="Search ${sourceLabel}" aria-label="Search ${sourceLabel}" value="${esc(state.query)}" />
      </form>
      <label class="switch"><input type="checkbox" id="match" ${state.matchRatio ? "checked" : ""}/><span class="track" aria-hidden="true"></span>Only ${m ? m.ratio : "matching"}</label>
      ${state.source === "pixabay" && state.pixabayConfigured ? `<button class="btn" id="change-key">Change key</button>` : ""}`;
    $("#online-source").addEventListener("change", (e) => {
      state.source = (e.target as HTMLSelectElement).value as OnlineSource;
      state.editingPixabayKey = false;
      state.query = ($("#q") as HTMLInputElement).value;
      renderLibraryChrome();
      $("#online-source").focus();
      void search(1);
    });
    $("#change-key")?.addEventListener("click", () => {
      state.editingPixabayKey = true;
      renderGrid();
      $("#pixabay-key").focus();
    });
    $("#search").addEventListener("submit", (e) => {
      e.preventDefault();
      state.query = ($("#q") as HTMLInputElement).value;
      search(1);
    });
    $("#match").addEventListener("change", (e) => {
      state.matchRatio = (e.target as HTMLInputElement).checked;
      search(1);
    });
  } else if (state.tab === "local") {
    tools.innerHTML = `<button class="btn" id="import">${icon("plus")}Import files</button>`;
    $("#import").addEventListener("click", importFiles);
  } else if (state.tab === "recent" && state.recent.length) {
    tools.innerHTML = `<button class="btn ghost" id="clear-recent">Clear history</button>`;
    $("#clear-recent").addEventListener("click", clearRecent);
  } else tools.innerHTML = "";

  const sub = $("#lib-sub");
  if (!m) sub.textContent = "";
  else if (state.tab === "scenes") sub.textContent = `Generated live. Each scene recomposes itself for ${m.label}'s ${m.orientation} ${m.ratio} shape${m.kind === "span" ? ", continuous across the span" : ""}.`;
  else if (state.tab === "recent") sub.textContent = `Newest first, scored for ${m.label}. Double-click or Shift+Enter re-applies to ${m.kind === "span" ? "the span" : "it"}.`;
  else if (state.tab === "local") sub.textContent = `Your images and videos, best fit for ${m.label} first. Hatching marks what Fill would crop.`;
  else sub.textContent = `${state.matchRatio ? `${m.ratio} wallpapers, native size first` : "All ratios, scored"} for ${m.label} · ${fmt(m.width)} × ${fmt(m.height)}. Hatching marks what Fill would crop.`;
}

function renderGrid() {
  disposeRegion("library");
  const grid = $("#grid");
  const m = selectedTarget();
  if (state.tab === "online" && state.source === "pixabay" && (!state.pixabayConfigured || state.editingPixabayKey)) {
    grid.innerHTML = `<div class="notice">${icon("film")}<div>
      <p>${state.pixabayConfigured ? "Paste a replacement Pixabay API key or clear the saved key." : "Get a free API key from your Pixabay account and paste it here to browse videos."}</p>
      <form class="key-form" id="pixabay-key-form">
        <input id="pixabay-key" type="password" aria-label="Pixabay API key" placeholder="Pixabay API key" autocomplete="off" required />
        <button class="btn" type="submit">Save key</button>
        ${state.pixabayConfigured ? `<button class="btn" type="button" id="clear-key">Clear key</button><button class="btn" type="button" id="cancel-key">Cancel</button>` : ""}
        <span class="key-error" role="alert"></span>
      </form>
    </div></div>`;
    const form = $("#pixabay-key-form");
    const saveKey = async (key: string) => {
      for (const button of form.querySelectorAll("button")) button.disabled = true;
      try {
        await api.setPixabayKey(key);
        state.pixabayConfigured = Boolean(key);
        state.editingPixabayKey = false;
        if (state.tab === "online" && state.source === "pixabay") {
          renderLibraryChrome();
          void search(1);
        }
      } catch (e) {
        form.querySelector(".key-error")!.textContent = errorText(e);
        for (const button of form.querySelectorAll("button")) button.disabled = false;
      }
    };
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      const key = ($("#pixabay-key") as HTMLInputElement).value.trim();
      if (key) void saveKey(key);
    });
    $("#clear-key")?.addEventListener("click", () => void saveKey(""));
    $("#cancel-key")?.addEventListener("click", () => {
      state.editingPixabayKey = false;
      renderGrid();
      $("#change-key").focus();
    });
    return;
  }
  if (state.loading && !currentItems().length) {
    grid.innerHTML = Array.from({ length: 8 }, (_, i) => `<div class="card skeleton" style="--ar:${i % 3 ? 16 / 9 : 9 / 16}"></div>`).join("");
    return;
  }
  if (state.libraryError && state.tab === "online") {
    const { message, page } = state.libraryError;
    grid.innerHTML = `<div class="notice">${icon("alert")}<div><p>${esc(message)}</p><button class="btn" id="retry">Try again</button></div></div>`;
    $("#retry").addEventListener("click", () => search(page));
    return;
  }
  const items = currentItems();
  if (!items.length) {
    grid.innerHTML =
      state.tab === "recent"
        ? `<div class="notice">${icon("clock")}<div><p>Nothing applied yet. Wallpapers you apply are logged here, newest first.</p></div></div>`
        : state.tab === "local"
        ? `<div class="notice">${icon("image")}<div><p>No files yet. Import images or MP4/WebM videos from your PC; they stay where they are.</p><button class="btn" id="import2">${icon("plus")}Import files</button></div></div>`
        : `<div class="notice">${icon("search")}<div><p>No${state.matchRatio && m ? ` ${m.ratio}` : ""} results${state.query ? ` for “${esc(state.query)}”` : ""}.</p>${state.matchRatio ? `<button class="btn" id="widen">Show all ratios</button>` : ""}</div></div>`;
    $("#import2")?.addEventListener("click", importFiles);
    $("#widen")?.addEventListener("click", () => {
      state.matchRatio = false;
      renderLibraryChrome();
      search(1);
    });
    return;
  }
  grid.replaceChildren();
  for (const [idx, item] of items.entries()) {
    const entry = state.tab === "recent" ? state.recent[idx] : null;
    const ar = item.kind === "scene" || !item.width ? (m ? m.width / m.height : 16 / 9) : item.width / item.height;
    const slot = document.createElement("div");
    slot.className = "card-slot";
    slot.style.setProperty("--ar", String(ar));
    const card = document.createElement("button");
    card.type = "button";
    card.className = `card${state.preview?.id === item.id ? " is-previewing" : ""}`;
    card.dataset.cardId = item.id;
    card.setAttribute("aria-pressed", String(state.preview?.id === item.id));
    const upscaled = !!(m && item.kind !== "scene" && item.width && Math.max(m.width / item.width, m.height / item.height) > 1.05);
    card.setAttribute("aria-label", `${item.title}${item.width ? `, ${item.width} by ${item.height}` : ""}${item.score != null ? `, ${pct(item.score)} fit` : item.kind !== "scene" ? ", unknown fit" : ""}${upscaled ? ", upscaled" : ""}${entry ? `, used on ${entryLabel(entry)} ${ago(entry.appliedAt)}${entry.missing ? ", file moved" : ""}` : ""}. Enter to preview, Shift+Enter to apply.`);
    if (entry?.missing) card.classList.add("is-missing");
    else card.append(media(item, "cover", "library"));
    const bands = m && item.kind !== "scene" ? cropBands(item.width, item.height, m.width, m.height) : null;
    if (bands) card.insertAdjacentHTML("beforeend", `<span class="crop crop-${bands[0]}" style="--b:${(bands[1] * 100).toFixed(2)}%" aria-hidden="true"></span>`);
    const kindIcon = item.kind === "video" ? icon("film", "icon tiny") : item.kind === "scene" ? icon("live", "icon tiny") : "";
    const fit = item.kind === "scene" ? "Adaptive" : item.score != null ? `${pct(item.score)} fit` : "Unknown fit";
    card.insertAdjacentHTML(
      "beforeend",
      `<span class="card-foot${entry ? " two" : ""}"><span class="row">${kindIcon}<span class="mono">${fit}</span>${upscaled ? '<span class="mono dim">Upscale</span>' : ""}${item.width ? `<span class="mono dim res">${item.width}×${item.height}</span>` : ""}</span>${entry ? `<span class="row mono dim">${esc(entryLabel(entry))} · ${ago(entry.appliedAt)}</span>` : ""}</span>
       ${entry?.missing ? '<span class="card-badge">File moved</span>' : ""}`,
    );
    slot.append(card);
    if (entry || item.origin === "local") {
      const x = document.createElement("button");
      x.type = "button";
      x.className = "card-x";
      const where = entry ? "history" : "library";
      x.title = `Remove from ${where}`;
      x.setAttribute("aria-label", `Remove ${item.title} from ${where}`);
      x.innerHTML = icon("x", "icon tiny");
      x.addEventListener("click", () => (entry ? removeRecent(entry) : removeLocal(item.id)));
      slot.append(x);
    }
    const adopt = () => {
      if (entry && item.kind !== "scene") state.fit = entry.fit;
    };
    card.addEventListener("click", () => {
      adopt();
      setPreview(item);
    });
    card.addEventListener("dblclick", () => {
      adopt();
      applyItem(item);
    });
    card.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && e.shiftKey) {
        e.preventDefault();
        adopt();
        applyItem(item);
      }
    });
    if (item.kind === "video" && !item.width) {
      const v = card.querySelector("video");
      v?.addEventListener("loadedmetadata", () => slot.style.setProperty("--ar", String(v.videoWidth / v.videoHeight)), { once: true });
    }
    grid.append(slot);
  }
  if (state.tab === "online" && state.page < state.lastPage) {
    const more = document.createElement("div");
    more.className = "more";
    more.innerHTML = `<button class="btn" ${state.loading ? "disabled" : ""}>${state.loading ? "Loading…" : "Load more"}</button>`;
    more.querySelector("button")!.addEventListener("click", () => search(state.page + 1));
    grid.append(more);
  }
}

// ---------- inspector ----------
function renderInspector() {
  disposeRegion("inspector");
  const el = $("#inspector");
  const sp = selectedSpan();
  if (sp) return renderSpanInspector(el, sp);
  const m = selectedMonitor();
  if (!m) {
    el.innerHTML = `<p class="empty-note">Select a display to customise it.</p>`;
    return;
  }
  const owner = owningSpan(m.id);
  const ownerLabel = owner ? spanLabel(owner[0], owner[1]) : "";
  const spanCandidates = owner ? [] : state.spans.filter((sp) => sp.monitorIds.includes(m.id));
  const current: Assignment | SpanAssignment | undefined = state.assignments[m.id] ?? (owner && !owner[1].suspended ? owner[1] : undefined);
  const shown = state.preview ?? current?.item ?? null;
  const isScene = shown?.kind === "scene";
  const isCurrent = !!(current && shown && current.item.id === shown.id && current.fit === state.fit);
  const score = shown && shown.width && shown.kind !== "scene" ? scoreOf(shown, m.width, m.height) : null;

  el.innerHTML = `
    <div class="insp-head">
      <h2>${esc(displayName(m))}</h2>
      ${m.primary ? '<span class="chip">Main display</span>' : ""}
    </div>
    ${owner ? `<p class="part-of">Part of <button type="button" class="part-of-link" id="open-owner-span">${esc(ownerLabel)}</button>${owner[1].suspended ? ' · <span class="dim">suspended</span>' : ""}</p>` : ""}
    <dl class="spec">
      <div><dt>Resolution</dt><dd class="mono">${fmt(m.width)} × ${fmt(m.height)}</dd></div>
      <div><dt>Ratio</dt><dd class="mono">${m.ratio}</dd></div>
      <div><dt>Orientation</dt><dd>${m.orientation[0].toUpperCase() + m.orientation.slice(1)}</dd></div>
      <div><dt>Scale</dt><dd class="mono">${Math.round(m.scale * 100)}%</dd></div>
    </dl>
    ${
      spanCandidates.length
        ? `<section class="span-offer" aria-label="Ultrawide span">
            <h3 class="field-label">Ultrawide span</h3>
            ${spanCandidates
              .map(
                (sp) =>
                  `<button type="button" class="span-offer-btn" data-span-id="${esc(sp.id)}"><span class="span-offer-name">${icon("span", "icon tiny")}<span>Span ${esc(sp.label)}</span></span><span class="mono">${fmt(sp.bounds.width)}×${fmt(sp.bounds.height)} · ${esc(sp.ratio)}</span></button>`,
              )
              .join("")}
          </section>`
        : ""
    }
    ${currentCard(current)}
    <div id="proxy-line">${proxyLine(...proxyTarget(m.id, current, owner))}</div>
    <div class="preview" style="--ar:${m.width / m.height}" id="preview"></div>
    <div class="selection">
      ${
        shown
          ? `<p class="sel-title">${esc(shown.title)}</p>
             <p class="sel-meta">${shown.kind === "scene" ? "Live scene · adapts to any shape" : shown.kind === "video" ? "Live video" : "Image"}${shown.width ? ` · <span class="mono">${shown.width}×${shown.height}</span>` : ""}${score != null ? ` · <span class="mono">${pct(score)}</span> fit` : ""}</p>`
          : `<p class="sel-meta">Pick a wallpaper from the library to preview it here.</p>`
      }
    </div>
    <p class="field-label" aria-hidden="true">Fit</p>
    <fieldset class="seg" ${isScene || !shown ? "disabled" : ""}>
      <legend class="sr-only">Fit</legend>
      ${(["cover", "contain", "fill"] as Fit[]).map((f) => `<label><input type="radio" name="fit" value="${f}" ${state.fit === f ? "checked" : ""}/><span>${FIT_LABEL[f]}</span></label>`).join("")}
    </fieldset>
    <p class="hint">${isScene ? "Scenes recompose for this display, so there's nothing to crop." : shown?.kind === "image" && state.fit !== "cover" ? "Static wallpapers use the system's Fill. Fit and Stretch apply to live wallpapers." : FIT_HINT[state.fit]}</p>
    <div class="actions">
      <button class="btn primary" id="apply" ${!shown || state.busy || (isCurrent && !owner) ? "disabled" : ""}>${state.busy ? '<span class="spinner" aria-hidden="true"></span>Applying…' : isCurrent && !owner ? `${icon("check")}Applied` : `Apply to ${esc(displayName(m))}${owner ? " and split span" : ""}`}</button>
      ${owner ? `<button class="btn ghost" id="split" ${state.busy ? "disabled" : ""}>Split span</button>` : current && current.item.kind !== "image" ? `<button class="btn ghost" id="clear" ${state.busy ? "disabled" : ""}>Stop live wallpaper</button>` : ""}
    </div>
    <p class="status ${state.status?.tone ?? ""}" role="status">${state.status ? esc(state.status.text) : ""}</p>
    ${state.desktopReady ? "" : `<div class="notice small">${icon("alert")}<p>Couldn't find the desktop layer, so live wallpapers may appear as normal windows. Static images still work.</p></div>`}`;

  const thumb = el.querySelector<HTMLElement>("#cur-thumb");
  if (thumb && current) thumb.append(currentThumb(current.item));
  el.querySelector("#back-current")?.addEventListener("click", backToCurrent);
  const pv = $("#preview");
  if (shown) pv.append(media(shown, isScene ? "cover" : state.fit, "inspector", { full: true }));
  else pv.innerHTML = `<span class="screen-empty">System wallpaper</span>`;
  el.querySelectorAll<HTMLInputElement>('input[name="fit"]').forEach((r) =>
    r.addEventListener("change", () => {
      state.fit = r.value as Fit;
      renderMap();
      renderInspector();
    }),
  );
  $("#apply").addEventListener("click", () => shown && applyItem(shown));
  el.querySelector("#clear")?.addEventListener("click", clearLive);
  el.querySelector("#split")?.addEventListener("click", () => owner && splitSpan(owner[0]));
  el.querySelector("#open-owner-span")?.addEventListener("click", () => owner && selectTarget(owner[0]));
  el.querySelectorAll<HTMLButtonElement>("[data-span-id]").forEach((btn) =>
    btn.addEventListener("click", () => btn.dataset.spanId && selectTarget(btn.dataset.spanId)),
  );
}

function renderSpanInspector(el: HTMLElement, sp: SpanGroup) {
  const current = state.spanAssignments[sp.id];
  const shown = state.preview ?? current?.item ?? null;
  const isScene = shown?.kind === "scene";
  const isCurrent = !!(current && !current.suspended && shown && current.item.id === shown.id && current.fit === state.fit);
  const { width, height } = sp.bounds;
  const score = shown && shown.width && !isScene ? scoreOf(shown, width, height) : null;
  const members = sp.monitorIds.map((id) => state.monitors.find((m) => m.id === id)).filter((m): m is Monitor => !!m);
  const n = members.length;
  const none = `<section class="current" aria-labelledby="cur-h">
      <h3 id="cur-h" class="field-label">Current wallpaper</h3>
      <p class="cur-system"><span class="dot" aria-hidden="true"></span>Each display keeps its own wallpaper</p>${state.preview ? `<button class="btn ghost small" id="back-current">Back to current</button>` : ""}
    </section>`;
  el.innerHTML = `
    <div class="insp-head">
      <h2>${esc(sp.label)}</h2>
      <span class="chip">Span</span>
    </div>
    <dl class="spec">
      <div><dt>Resolution</dt><dd class="mono">${fmt(width)} × ${fmt(height)}</dd></div>
      <div><dt>Ratio</dt><dd class="mono">${esc(sp.ratio)}</dd></div>
      <div><dt>Arrangement</dt><dd>${sp.axis === "horizontal" ? "Side by side" : "Stacked"}</dd></div>
      <div><dt>Orientation</dt><dd>${sp.orientation[0].toUpperCase() + sp.orientation.slice(1)}</dd></div>
      <div class="wide"><dt>Members</dt><dd>${members.map((m) => `<span class="member">${esc(displayName(m))}<span class="mono dim">${fmt(m.width)} × ${fmt(m.height)} · ${Math.round(m.scale * 100)}%</span></span>`).join("")}</dd></div>
    </dl>
    ${current ? currentCard(current, current.suspended ? "Suspended until every member display is back." : undefined) : none}
    <div id="proxy-line">${proxyLine(sp.id, current)}</div>
    <div class="preview" style="--ar:${width / height}" id="preview"></div>
    <div class="selection">
      ${
        shown
          ? `<p class="sel-title">${esc(shown.title)}</p>
             <p class="sel-meta">${isScene ? "Live scene · continuous across the span" : shown.kind === "video" ? "Live video · one synced window per display" : "Image · sliced per display"}${shown.width ? ` · <span class="mono">${shown.width}×${shown.height}</span>` : ""}${score != null ? ` · <span class="mono">${pct(score)}</span> fit` : ""}</p>`
          : `<p class="sel-meta">Pick a wallpaper from the library to preview it across ${n} displays.</p>`
      }
    </div>
    <p class="field-label" aria-hidden="true">Fit</p>
    <fieldset class="seg" ${isScene || !shown ? "disabled" : ""}>
      <legend class="sr-only">Fit</legend>
      ${(["cover", "contain", "fill"] as Fit[]).map((f) => `<label><input type="radio" name="fit" value="${f}" ${state.fit === f ? "checked" : ""}/><span>${FIT_LABEL[f]}</span></label>`).join("")}
    </fieldset>
    <p class="hint">${isScene ? "Scenes render once across the whole span, so there's nothing to crop." : FIT_HINT[state.fit].replace("the screen", "the span")}</p>
    <div class="actions">
      <button class="btn primary" id="apply" ${!shown || state.busy || isCurrent ? "disabled" : ""}>${state.busy ? '<span class="spinner" aria-hidden="true"></span>Applying…' : isCurrent ? `${icon("check")}Applied` : `Apply to ${n} displays`}</button>
      ${current ? `<button class="btn ghost" id="split" ${state.busy ? "disabled" : ""}>Split span</button>` : ""}
    </div>
    <p class="status ${state.status?.tone ?? ""}" role="status">${state.status ? esc(state.status.text) : ""}</p>`;

  const thumb = el.querySelector<HTMLElement>("#cur-thumb");
  if (thumb && current) thumb.append(currentThumb(current.item));
  el.querySelector("#back-current")?.addEventListener("click", backToCurrent);
  const pv = $("#preview");
  if (shown) pv.append(media(shown, isScene ? "cover" : state.fit, "inspector", { full: true }));
  else pv.innerHTML = `<span class="screen-empty">Pick a wallpaper</span>`;
  // Seams where members meet.
  for (const m of members.slice(1)) {
    const seam = document.createElement("span");
    seam.className = `seam ${sp.axis}`;
    seam.setAttribute("aria-hidden", "true");
    seam.style.setProperty("--at", `${sp.axis === "horizontal" ? ((m.x - sp.bounds.x) / width) * 100 : ((m.y - sp.bounds.y) / height) * 100}%`);
    pv.append(seam);
  }
  el.querySelectorAll<HTMLInputElement>('input[name="fit"]').forEach((r) =>
    r.addEventListener("change", () => {
      state.fit = r.value as Fit;
      renderMap();
      renderInspector();
    }),
  );
  $("#apply").addEventListener("click", () => shown && applyItem(shown));
  el.querySelector("#split")?.addEventListener("click", () => splitSpan(sp.id));
}


const PROXY_TEXT: Record<ProxyState, string> = {
  queued: "Optimizing for this display…",
  optimizing: "Optimizing for this display…",
  ready: "Optimized for display",
  failed: "Couldn't optimize; playing the original",
  unavailable: "Install ffmpeg to optimize videos",
};

/** Where a display's optimization status lives: its span's, when a span owns it. */
function proxyTarget(monitorId: string, current: Assignment | SpanAssignment | undefined, owner: [string, SpanAssignment] | null): [string, Assignment | SpanAssignment | undefined] {
  return owner && !owner[1].suspended ? [owner[0], owner[1]] : [monitorId, current];
}

/** One quiet line for a live video that is being (or was) optimized for `target`. */
function proxyLine(target: string, current: Assignment | SpanAssignment | undefined): string {
  const s = state.proxy[target];
  if (!current || current.item.kind !== "video" || !s || s.itemId !== current.item.id) return "";
  return `<p class="optimize ${s.state}" role="status"><span class="dot ${s.state === "ready" ? "on" : ""}" aria-hidden="true"></span>${PROXY_TEXT[s.state]}</p>`;
}

/** Updates the status line in place, so a status change never restarts the preview. */
function refreshProxyLine() {
  const line = document.querySelector("#proxy-line");
  if (!line) return;
  const sp = selectedSpan();
  if (sp) {
    line.innerHTML = proxyLine(sp.id, state.spanAssignments[sp.id]);
    return;
  }
  const m = selectedMonitor();
  if (!m) return;
  line.innerHTML = proxyLine(...proxyTarget(m.id, state.assignments[m.id], owningSpan(m.id)));
}

/** What is on the selected display now, always visible even while previewing something else. */
function currentCard(current: Assignment | SpanAssignment | undefined, note?: string): string {
  const back = state.preview ? `<button class="btn ghost small" id="back-current">Back to current</button>` : "";
  if (!current) {
    return `<section class="current" aria-labelledby="cur-h">
      <h3 id="cur-h" class="field-label">Current wallpaper</h3>
      <p class="cur-system"><span class="dot" aria-hidden="true"></span>System wallpaper (not managed by Parallax)</p>${back}
    </section>`;
  }
  const it = current.item;
  return `<section class="current" aria-labelledby="cur-h">
    <h3 id="cur-h" class="field-label">Current wallpaper</h3>
    <div class="cur-row">
      <div class="cur-thumb" id="cur-thumb"></div>
      <div class="cur-body">
        <p class="cur-title"><span class="dot on" aria-hidden="true"></span><span class="cur-name" title="${esc(it.title)}">${esc(it.title)}</span></p>
        <p class="cur-meta">${KIND_LABEL[it.kind]}${it.width ? ` · <span class="mono">${it.width}×${it.height}</span>` : ""}</p>
        <p class="cur-meta">${it.kind === "scene" ? "Adaptive" : `<span class="mono">${FIT_LABEL[current.fit]}</span>`} · ${timeTag(current.appliedAt)}</p>
      </div>
    </div>${note ? `<p class="cur-meta">${esc(note)}</p>` : ""}${back}
  </section>`;
}

/** Static swatch only: an image/poster, a tiny generated scene, or a film glyph. Never a playing video. */
function currentThumb(item: Item): HTMLElement {
  if (item.kind === "video") {
    if (hasPoster(item) || (item.origin === "pixabay" && item.thumb)) {
      const img = document.createElement("img");
      img.className = "media cur-media";
      img.alt = "";
      img.decoding = "async";
      img.src = mediaUrl(item, "thumb");
      img.style.objectFit = "cover";
      return img;
    }
    const s = document.createElement("span");
    s.className = "cur-glyph";
    s.innerHTML = icon("film");
    return s;
  }
  const el = media(item, "cover", "inspector");
  el.classList.add("cur-media");
  return el;
}

function backToCurrent() {
  if (!state.selected) return;
  state.preview = null;
  state.status = null;
  state.fit = currentFit(state.selected);
  renderMap();
  renderGrid();
  renderInspector();
}

/** Same formula as src-tauri/src/suggest.rs, recomputed because the preview may come from another target's list. */
function scoreOf(item: Item, width: number, height: number): number {
  const ai = item.width / item.height, as = width / height;
  const kept = Math.min(ai / as, as / ai);
  return kept * (0.6 + 0.4 * Math.sqrt(Math.min((item.width * item.height * kept) / (width * height), 1)));
}

/** Fit of whatever currently owns a display or span. */
function currentFit(id: string): Fit {
  return state.spanAssignments[id]?.fit ?? state.assignments[id]?.fit ?? owningSpan(id)?.[1].fit ?? "cover";
}

// ---------- actions ----------
function render() {
  renderMap();
  renderLibraryChrome();
  renderGrid();
  renderInspector();
}

function setStatus(tone: "ok" | "err", text: string) {
  state.status = { tone, text };
}

function selectTarget(id: string) {
  if (state.selected === id) return;
  state.selected = id;
  state.preview = null;
  state.status = null;
  state.fit = currentFit(id);
  render();
  refreshLibrary();
}

function setPreview(item: Item) {
  state.preview = state.preview?.id === item.id ? null : item;
  state.status = null;
  renderMap();
  syncGridPreviewState();
  renderInspector();
}

/** Toggle the preview ring in place; rebuilding the grid would drop focus and break double-click. */
function syncGridPreviewState() {
  document.querySelectorAll<HTMLElement>("#grid .card[data-card-id]").forEach((card) => {
    const on = card.dataset.cardId === state.preview?.id;
    card.classList.toggle("is-previewing", on);
    card.setAttribute("aria-pressed", String(on));
  });
}

let searchSeq = 0;
async function search(page: number) {
  const m = selectedTarget();
  if (!m) return;
  const seq = ++searchSeq;
  const key = targetKey(m);
  state.libraryError = null;
  if (page === 1) {
    state.results = [];
    state.page = 1;
    state.lastPage = 1;
    state.broad = false;
  }
  if (state.source === "pixabay" && !state.pixabayConfigured) {
    state.loading = false;
    renderGrid();
    return;
  }
  state.loading = true;
  renderGrid();
  try {
    const res = await api.searchOnline(state.source, state.query, m.width, m.height, state.matchRatio, page, state.broad);
    if (seq !== searchSeq || key !== targetKey(selectedTarget())) return;
    state.results = page === 1 ? res.items : [...state.results, ...res.items];
    state.page = page;
    state.lastPage = res.lastPage;
    state.broad = res.broad;
  } catch (e) {
    if (seq !== searchSeq || key !== targetKey(selectedTarget())) return;
    state.libraryError = { message: errorText(e), page };
  } finally {
    if (seq === searchSeq) {
      state.loading = false;
      if (state.tab === "online") renderGrid();
    }
  }
}

async function loadLocal() {
  const m = selectedTarget();
  if (!m) return;
  const items = await api.local(m.width, m.height);
  if (targetKey(selectedTarget()) === targetKey(m)) state.local = items; // scores are per target
}

let recentSeq = 0;
async function loadRecent() {
  const m = selectedTarget();
  if (!m) return;
  const seq = ++recentSeq;
  const entries = await api.recent(m.width, m.height);
  if (seq === recentSeq && targetKey(selectedTarget()) === targetKey(m)) state.recent = entries; // newest request wins; scores are per target
}

async function refreshRecent() {
  try {
    await loadRecent();
  } catch (e) {
    setStatus("err", errorText(e));
  }
  if (state.tab === "recent") {
    renderLibraryChrome();
    renderGrid();
  }
}

async function removeRecent(entry: RecentEntry) {
  try {
    await api.removeRecent(entry.appliedAt, entry.item.id, entry.monitorId);
  } catch (e) {
    setStatus("err", errorText(e));
    renderInspector();
  }
  await refreshRecent();
}

async function clearRecent() {
  try {
    await api.clearRecent();
    setStatus("ok", "History cleared.");
  } catch (e) {
    setStatus("err", errorText(e));
  }
  renderInspector();
  await refreshRecent();
}

async function refreshLibrary() {
  if (state.tab === "recent") return refreshRecent();
  if (state.tab === "online") return search(1);
  if (state.tab === "local") {
    await loadLocal();
    renderGrid();
  }
}

async function importFiles() {
  try {
    const added = await api.importFiles();
    await loadLocal();
    setStatus("ok", added.length ? `Imported ${added.length} file${added.length > 1 ? "s" : ""}.` : "Nothing new imported.");
  } catch (e) {
    setStatus("err", errorText(e));
  }
  renderGrid();
  renderInspector();
}

async function removeLocal(id: string) {
  await api.removeLocal(id);
  if (state.preview?.id === id) state.preview = null;
  await loadLocal();
  renderGrid();
  renderInspector();
}

/** Reloads both ownership maps and announces spans that were suspended or came back. */
async function refreshAssignments() {
  const before = state.spanAssignments;
  [state.assignments, state.spanAssignments] = await Promise.all([api.assignments(), api.spanAssignments()]);
  for (const [id, now] of Object.entries(state.spanAssignments)) {
    const was = before[id];
    if (!was || was.suspended === now.suspended) continue;
    if (now.suspended) setStatus("err", `${spanLabel(id, now)} is suspended: a display was disconnected or changed. It returns when the layout does.`);
    else setStatus("ok", `${spanLabel(id, now)} is spanned again.`);
  }
}

async function applyItem(item: Item) {
  const t = selectedTarget();
  if (!t || state.busy) return;
  const owner = t.kind === "monitor" ? owningSpan(t.id) : null;
  const fit: Fit = item.kind === "scene" ? "cover" : state.fit;
  const n = t.kind === "span" ? (selectedSpan()?.monitorIds.length ?? 2) : 1;
  state.preview = item;
  state.busy = true;
  state.status = null;
  renderInspector();
  try {
    if (t.kind === "span") await api.applySpan(t.id, item, fit);
    else await api.apply(t.id, item, fit);
    await refreshAssignments();
    await refreshRecent();
    if (!inTauri) autostart.checked = await api.getAutostart();
    // The user may have selected another target while this was downloading.
    if (state.selected === t.id) {
      state.preview = null;
      const what = item.kind === "image" ? "Wallpaper" : "Live wallpaper";
      setStatus("ok", t.kind === "span" ? `${what} spanned across ${n} displays: ${t.label}.` : `${what} applied to ${t.label}.${owner ? ` ${spanLabel(owner[0], owner[1])} is split.` : ""}`);
      drawing.classList.remove("just-applied");
      void drawing.offsetWidth;
      drawing.classList.add("just-applied");
    }
  } catch (e) {
    if (state.selected === t.id) setStatus("err", errorText(e));
  } finally {
    state.busy = false;
    renderMap();
    renderGrid();
    renderInspector();
  }
}

async function splitSpan(id: string) {
  if (state.busy) return;
  const label = spanLabel(id, state.spanAssignments[id]);
  state.busy = true;
  state.preview = null;
  renderInspector();
  try {
    await api.splitSpan(id);
    await refreshAssignments();
    setStatus("ok", `${label} split. Each display has its own wallpaper again.`);
  } catch (e) {
    setStatus("err", errorText(e));
  } finally {
    state.busy = false;
    if (state.selected) state.fit = currentFit(state.selected);
    renderMap();
    renderInspector();
  }
}

async function clearLive() {
  const m = selectedMonitor();
  if (!m) return;
  try {
    await api.clear(m.id);
    await refreshAssignments();
    setStatus("ok", `Stopped the live wallpaper on ${displayName(m)}.`);
  } catch (e) {
    setStatus("err", errorText(e));
  }
  renderMap();
  renderInspector();
}

async function loadMonitors(initial = false) {
  try {
    const [ms, spans] = await Promise.all([api.monitors(), api.spans()]);
    const changed = JSON.stringify([ms, spans]) !== JSON.stringify([state.monitors, state.spans]);
    if (!changed && !initial) return;
    state.monitors = ms;
    state.spans = spans;
    const keep = ms.some((m) => m.id === state.selected) || spans.some((sp) => sp.id === state.selected);
    if (!keep) {
      state.selected = (ms.find((m) => m.primary) ?? ms[0])?.id ?? null;
      state.preview = null;
      render();
      refreshLibrary();
    } else render();
  } catch (e) {
    setStatus("err", errorText(e));
    renderInspector();
  }
}

document.querySelectorAll<HTMLButtonElement>("[data-tab]").forEach((b) => {
  b.addEventListener("click", () => {
    state.tab = b.dataset.tab as Tab;
    searchSeq++; // drop any in-flight online response
    state.loading = false;
    renderLibraryChrome();
    renderGrid();
    refreshLibrary();
  });
  b.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowRight" && e.key !== "ArrowLeft") return;
    const tabs = [...document.querySelectorAll<HTMLButtonElement>("[data-tab]")];
    const i = tabs.indexOf(b) + (e.key === "ArrowRight" ? 1 : -1);
    const t = tabs[(i + tabs.length) % tabs.length];
    t.focus();
    t.click();
  });
});
$("#refresh").addEventListener("click", () => loadMonitors(true));

const autostart = document.querySelector<HTMLInputElement>("#autostart")!;
autostart.addEventListener("change", async () => {
  const enabled = autostart.checked;
  autostart.disabled = true;
  try {
    await api.setAutostart(enabled);
  } catch (e) {
    autostart.checked = await api.getAutostart().catch(() => !enabled);
    setStatus("err", errorText(e));
    renderInspector();
  } finally {
    autostart.disabled = false;
  }
});

const optimize = document.querySelector<HTMLInputElement>("#optimize")!;
optimize.addEventListener("change", async () => {
  const enabled = optimize.checked;
  optimize.disabled = true;
  try {
    await api.setOptimizeLiveVideos(enabled);
  } catch (e) {
    optimize.checked = await api.getOptimizeLiveVideos().catch(() => !enabled);
    setStatus("err", errorText(e));
    renderInspector();
  } finally {
    optimize.disabled = false;
  }
});

async function initOptimize() {
  optimize.checked = await api.getOptimizeLiveVideos();
  optimize.disabled = false;
}

async function initAutostart() {
  if (inTauri) {
    await listen<boolean>("autostart-changed", ({ payload }) => { autostart.checked = payload; });
  }
  autostart.checked = await api.getAutostart();
  autostart.disabled = false;
}

(async () => {
  void initAutostart().catch((e) => {
    setStatus("err", errorText(e));
    renderInspector();
  });
  void initOptimize().catch((e) => {
    setStatus("err", errorText(e));
    renderInspector();
  });
  try {
    // Subscribe before initial state fetch so startup backfill / restore events are never missed.
    if (inTauri) {
      await listen("library-updated", async () => {
        try {
          await refreshAssignments();
          renderMap();
          if (state.tab === "local") {
            await loadLocal();
            renderGrid();
          }
        } catch (e) {
          setStatus("err", errorText(e));
        }
      });
      await listen("assignments-changed", async () => {
        await refreshAssignments();
        await loadMonitors(true);
      });
      await listen("recent-changed", () => void refreshRecent());
      await listen<ProxyStatus>("proxy-status", ({ payload }) => {
        state.proxy[payload.targetId] = payload;
        refreshProxyLine();
      });
      await listen("wallpaper://changed", async () => {
        try {
          await refreshAssignments();
        } catch (e) {
          setStatus("err", errorText(e));
        }
        renderMap();
        renderInspector();
        await refreshRecent();
      });
    }
    [state.assignments, state.spanAssignments, state.desktopReady, state.pixabayConfigured] = await Promise.all([api.assignments(), api.spanAssignments(), api.desktopReady(), api.getPixabayKey()]);
  } catch (e) {
    setStatus("err", errorText(e));
  }
  await initMedia();
  await loadMonitors(true);
  setInterval(() => document.visibilityState === "visible" && loadMonitors(), 4000);
  setInterval(() => document.querySelectorAll<HTMLElement>("[data-at]").forEach((t) => (t.textContent = ago(Number(t.dataset.at)))), 30_000);
})();
