//! Live wallpaper windows: one borderless webview per monitor, pinned behind icons.
use crate::config::Fit;
use crate::desktop::{self, occlusion, Rect};
use crate::library::{is_safe_id, Item, Kind};
use crate::media::Media;
use crate::monitors::{rect_of, Monitor};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// One published live window: its label (fresh per window, because `destroy()` is
/// asynchronous and a reused label could race the old window), session generation, the
/// display rectangle it covers, the proxy route (`px-…`) it streams, if any, and (for a span
/// member) the shared clock epoch of its session. Two equal entries are the same window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    label: String,
    generation: u64,
    rect: Rect,
    route: Option<String>,
    epoch_ms: Option<u64>,
}

impl Entry {
    /// The proxy route this window streams; `None` when it plays the original.
    pub fn route(&self) -> Option<&str> {
        self.route.as_deref()
    }

    /// A span session's clock epoch; `None` for a single display.
    pub fn epoch_ms(&self) -> Option<u64> {
        self.epoch_ms
    }
}

/// monitor id -> live window. Span members share one session generation.
#[derive(Default)]
pub struct LiveWindows {
    pub operations: tokio::sync::Mutex<()>,
    labels: Mutex<HashMap<String, Entry>>,
    /// Staged windows' proxy routes (label -> route) from before the window is built until it
    /// is published or discarded, so nothing evicts a route a settling window will stream.
    pending: Mutex<HashMap<String, String>>,
    seq: AtomicU64,
    generation: AtomicU64,
    /// Host-to-page pause/resume messages are numbered so a late one can't undo a newer one.
    rev: AtomicU64,
}

/// Whether every one of `current` (one per member, in order) already streams the matching
/// route of `routes`: replacing them with the same proxy would only rebuild what is showing.
pub fn serves(current: &[Option<Entry>], routes: &[String]) -> bool {
    !routes.is_empty() && current.len() == routes.len() && current.iter().zip(routes).all(|(e, r)| e.as_ref().is_some_and(|e| e.route() == Some(r.as_str())))
}

/// The clock epoch every published member of a span session shares; `None` unless all
/// members are present, belong to one session, and agree.
pub fn shared_epoch(current: &[Option<Entry>]) -> Option<u64> {
    let mut epochs = current.iter().map(|e| e.as_ref().and_then(Entry::epoch_ms));
    let first = epochs.next().flatten()?;
    let generations_agree = current.iter().flatten().all(|e| Some(e.generation) == current[0].as_ref().map(|f| f.generation));
    (generations_agree && epochs.all(|e| e == Some(first))).then_some(first)
}

/// What the occlusion watcher needs to know about one published window.
struct LiveRef {
    monitor_id: String,
    label: String,
    rect: Rect,
}

impl LiveWindows {
    fn snapshot(&self) -> Vec<LiveRef> {
        let labels = self.labels.lock().unwrap_or_else(|p| p.into_inner());
        labels.iter().map(|(id, e)| LiveRef { monitor_id: id.clone(), label: e.label.clone(), rect: e.rect }).collect()
    }

    /// Proxy routes in use: those the published windows stream plus those staged windows
    /// are about to stream. An unrelated close or publish during a replacement's settle
    /// period therefore never evicts the route (or lets pruning delete its file).
    pub fn routes(&self) -> HashSet<String> {
        let mut routes: HashSet<String> = self.labels.lock().unwrap_or_else(|p| p.into_inner()).values().filter_map(|e| e.route.clone()).collect();
        routes.extend(self.pending.lock().unwrap_or_else(|p| p.into_inner()).values().cloned());
        routes
    }

    /// The published windows of `monitor_ids`, in that order (`None` where there is none).
    pub fn current(&self, monitor_ids: &[String]) -> Vec<Option<Entry>> {
        let labels = self.labels.lock().unwrap_or_else(|p| p.into_inner());
        monitor_ids.iter().map(|id| labels.get(id).cloned()).collect()
    }

    fn pin(&self, label: &str, route: Option<&str>) {
        if let Some(route) = route {
            self.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(label.to_owned(), route.to_owned());
        }
    }

    fn unpin(&self, label: &str) {
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(label);
    }

    /// Tells a live page to pause or resume. `window.eval` only queues the script for the
    /// webview thread, so this never blocks the caller; the page has no way to reply.
    fn set_window_active(&self, app: &AppHandle, label: &str, active: bool) {
        let rev = self.rev.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.eval(active_script(active, rev));
        }
    }
}

/// `window.__parallaxSetActive(active, rev)`, retried for up to 6 s in case the page's
/// script hasn't run yet (a window is observed as soon as it is published).
fn active_script(active: bool, rev: u64) -> String {
    format!("(function t(n){{var f=window.__parallaxSetActive;if(f)f({active},{rev});else if(n>0)setTimeout(function(){{t(n-1)}},200)}})(30)")
}

/// A member display's place in a spanned live session, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanPlace {
    /// Member origin inside the union bounding box.
    pub x: i64,
    pub y: i64,
    /// Union size.
    pub width: u32,
    pub height: u32,
}

/// encodeURIComponent equivalent.
pub fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `media_base` is [`Media::base`]: videos stream from the loopback server, not `asset://`.
/// `route` is the media id to stream: the item's own id, or a `px-…` proxy of it.
pub fn live_query(item: &Item, fit: Fit, media_base: &str, route: &str) -> Result<String, String> {
    match item.kind {
        Kind::Scene => Ok(format!("kind=scene&id={}&fit={}", encode_component(&item.src), fit.as_str())),
        Kind::Video => Ok(format!("kind=video&src={}&fit={}", encode_component(&format!("{media_base}/{route}")), fit.as_str())),
        Kind::Image => Err("Images are applied as static wallpapers.".into()),
    }
}

/// Span parameters for one member window. All members share `epoch_ms` and `generation`.
/// `sliced`: the video is already this member's slice (a pre-cut proxy), not the whole union.
pub fn span_query(place: SpanPlace, mon: &Monitor, epoch_ms: u64, generation: u64, sliced: bool) -> String {
    format!(
        "&spanX={}&spanY={}&spanW={}&spanH={}&monW={}&monH={}&spanEpochMs={epoch_ms}&sessionGen={generation}{}",
        place.x, place.y, place.width, place.height, mon.width, mon.height,
        if sliced { "&sliced=1" } else { "" }
    )
}

pub fn close(app: &AppHandle, monitor_id: &str) {
    let entry = app.state::<LiveWindows>().labels.lock().unwrap_or_else(|p| p.into_inner()).remove(monitor_id);
    if let Some(w) = entry.and_then(|e| app.get_webview_window(&e.label)) {
        let _ = w.destroy();
    }
    evict_unused_routes(app);
}

/// Proxy routes nothing streams any more stop being served.
fn evict_unused_routes(app: &AppHandle) {
    app.state::<Media>().sync_proxies(&app.state::<LiveWindows>().routes());
}

pub fn on_destroyed(app: &AppHandle, label: &str) {
    if let Some(registry) = app.try_state::<LiveWindows>() {
        registry.labels.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, current| current.label != label);
        // Safety net: a staged window destroyed from outside never keeps its route pinned.
        registry.unpin(label);
    }
}

/// Checks a backend-owned record and builds its base query; its media route is already
/// registered by the library sync.
fn checked_query(app: &AppHandle, item: &Item, fit: Fit, route: Option<&str>) -> Result<String, String> {
    if item.kind == Kind::Video && !std::path::Path::new(&item.src).is_file() {
        return Err(format!("“{}” was moved or deleted.", item.title));
    }
    if item.kind == Kind::Video && !is_safe_id(&item.id) {
        return Err("Invalid wallpaper id.".into());
    }
    live_query(item, fit, &app.state::<Media>().base(), route.unwrap_or(&item.id))
}

/// A hidden live window, pinned behind the icons but not yet the monitor's published one.
pub struct Staged {
    monitor_id: String,
    window: WebviewWindow,
    rect: Rect,
    query: String,
    route: Option<String>,
    generation: u64,
    epoch_ms: Option<u64>,
}

/// Destroys windows that were staged but will not be published, and releases their routes.
pub fn discard(staged: Vec<Staged>) {
    let Some(app) = staged.first().map(|s| s.window.app_handle().clone()) else { return };
    for s in staged {
        app.state::<LiveWindows>().unpin(s.window.label());
        let _ = s.window.destroy();
    }
    evict_unused_routes(&app);
}

/// The caller holds the operations lock through the assignment update and passes a
/// record resolved from the store, never one supplied by the webview. `route` streams a
/// proxy (`px-…`) instead of the item itself.
pub async fn open(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit, route: Option<&str>) -> Result<(), String> {
    publish_all(app, vec![stage_open(app, mon, item, fit, route).await?]);
    Ok(())
}

/// Stages `item` on `mon` without replacing its current window.
pub async fn stage_open(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit, route: Option<&str>) -> Result<Staged, String> {
    let query = checked_query(app, item, fit, route)?;
    let generation = app.state::<LiveWindows>().generation.fetch_add(1, Ordering::Relaxed) + 1;
    let window = stage(app, mon, &query, route).await?;
    Ok(Staged { monitor_id: mon.id.clone(), window, rect: rect_of(mon), query, route: route.map(str::to_owned), generation, epoch_ms: None })
}

/// One cropped window per member, published as a batch: if any member fails, every staged
/// window is destroyed and the members keep what they showed. Members share a clock epoch,
/// so scenes and videos stay in step across windows. `routes` (one per member, same order)
/// are pre-sliced proxies: each member streams its own file instead of cropping the union.
pub async fn open_span(app: &AppHandle, members: &[(Monitor, SpanPlace)], item: &Item, fit: Fit, epoch_ms: u64, routes: Option<&[String]>) -> Result<(), String> {
    publish_all(app, stage_span(app, members, item, fit, epoch_ms, routes).await?);
    Ok(())
}

/// Stages a span's member windows (all or none) without replacing the current ones.
pub async fn stage_span(app: &AppHandle, members: &[(Monitor, SpanPlace)], item: &Item, fit: Fit, epoch_ms: u64, routes: Option<&[String]>) -> Result<Vec<Staged>, String> {
    let generation = app.state::<LiveWindows>().generation.fetch_add(1, Ordering::Relaxed) + 1;
    let mut staged: Vec<Staged> = Vec::with_capacity(members.len());
    for (i, (mon, place)) in members.iter().enumerate() {
        let route = routes.and_then(|r| r.get(i)).map(String::as_str);
        let result = match checked_query(app, item, fit, route) {
            Ok(base) => {
                let query = format!("{base}{}", span_query(*place, mon, epoch_ms, generation, route.is_some()));
                stage(app, mon, &query, route).await.map(|window| Staged { monitor_id: mon.id.clone(), window, rect: rect_of(mon), query, route: route.map(str::to_owned), generation, epoch_ms: Some(epoch_ms) })
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(one) => staged.push(one),
            Err(error) => {
                discard(staged);
                return Err(error);
            }
        }
    }
    Ok(staged)
}

/// Builds a hidden window for `query` and pins it behind the icons on `mon`. Not yet
/// published: the caller publishes or destroys it. `route` (the proxy it streams) stays
/// reserved from before the window exists until it is published or discarded.
async fn stage(app: &AppHandle, mon: &Monitor, query: &str, route: Option<&str>) -> Result<WebviewWindow, String> {
    let registry = app.state::<LiveWindows>();
    let label = format!("live-{}", registry.seq.fetch_add(1, Ordering::Relaxed));
    registry.pin(&label, route);
    let staged = build_and_pin(app, mon, query, &label).await;
    if staged.is_err() {
        registry.unpin(&label);
    }
    staged
}

async fn build_and_pin(app: &AppHandle, mon: &Monitor, query: &str, label: &str) -> Result<WebviewWindow, String> {
    let window = WebviewWindowBuilder::new(app, label, WebviewUrl::App(format!("live.html?{query}").into()))
        .title("Parallax live wallpaper")
        .decorations(false)
        .resizable(false)
        .skip_taskbar(true)
        .focused(false)
        .shadow(false)
        .visible(false)
        .build()
        .map_err(|e| e.to_string())?;
    let rect = rect_of(mon);
    let _ = window.set_position(PhysicalPosition::new(rect.x, rect.y));
    let _ = window.set_size(PhysicalSize::new(rect.width, rect.height));
    let (tx, mut rx) = oneshot::channel();
    let w = window.clone();
    let scheduled = app.run_on_main_thread(move || {
        if tx.is_closed() {
            return;
        }
        let pinned = desktop::pin_behind_icons(&w, rect).and_then(|()| {
            if !desktop::is_pinned_valid(&w) {
                return Err("The desktop layer changed during placement.".into());
            }
            #[cfg(not(windows))]
            w.show().map_err(|e| e.to_string())?;
            Ok(())
        });
        let _ = tx.send(pinned.map_err(|error| format!("Couldn't place the live wallpaper behind desktop icons: {error}")));
    });
    let pinned = match scheduled {
        Ok(()) => match tokio::time::timeout(Duration::from_secs(5), &mut rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Live wallpaper placement was cancelled.".into()),
            Err(_) => {
                // A timed-out caller owns cleanup; a late placement result is dropped.
                rx.close();
                rx.try_recv().unwrap_or_else(|_| Err("Timed out placing the live wallpaper.".into()))
            }
        },
        Err(error) => Err(error.to_string()),
    };
    match pinned {
        Ok(()) => Ok(window),
        Err(error) => {
            let _ = window.destroy();
            Err(error)
        }
    }
}

/// Makes each staged window its monitor's live window, destroying the ones they replace.
pub fn publish_all(app: &AppHandle, staged: Vec<Staged>) {
    for one in staged {
        publish(app, one, 0);
    }
    evict_unused_routes(app);
}

fn publish(app: &AppHandle, staged: Staged, #[cfg_attr(not(windows), allow(unused_variables))] attempt: u32) {
    let Staged { monitor_id, window, rect, query, route, generation, epoch_ms } = staged;
    let entry = Entry { label: window.label().to_owned(), generation, rect, route, epoch_ms };
    let registry = app.state::<LiveWindows>();
    let old = registry.labels.lock().unwrap_or_else(|p| p.into_inner()).insert(monitor_id.clone(), entry.clone());
    // Published first, unpinned second: the route is never unreserved in between.
    registry.unpin(window.label());
    if let Some(old) = old.filter(|old| old.label != window.label()).and_then(|old| app.get_webview_window(&old.label)) {
        let _ = old.destroy();
    }
    #[cfg(windows)]
    watch_process(&window, monitor_id, entry, query, attempt);
    #[cfg(not(windows))]
    let _ = (query, entry);
}

#[cfg(windows)]
fn watch_process(window: &WebviewWindow, monitor_id: String, entry: Entry, query: String, attempt: u32) {
    use crate::logging::log;
    use webview2_com::{Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PROCESS_FAILED_KIND, ProcessFailedEventHandler};

    let app = window.app_handle().clone();
    let label = entry.label.clone();
    let opened_at = std::time::Instant::now();
    let result = window.with_webview(move |webview| {
        let mut recovering = false;
        let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(-1);
            if let Some(args) = args {
                let _ = unsafe { args.ProcessFailedKind(&mut kind) };
            }
            log(&format!("{label} WebView2 ProcessFailed (kind {})", kind.0));
            let effective_attempt = if opened_at.elapsed() >= Duration::from_secs(60) { 0 } else { attempt };
            if !recovering && effective_attempt < MAX_RECOVERY_ATTEMPTS {
                recovering = true;
                tauri::async_runtime::spawn(recover(app.clone(), monitor_id.clone(), entry.clone(), query.clone(), effective_attempt));
            }
            Ok(())
        }));
        // The webview owns the handler for its lifetime.
        let mut token = 0;
        let registered = unsafe {
            webview.controller().CoreWebView2().and_then(|core| core.add_ProcessFailed(&handler, &mut token))
        };
        if let Err(error) = registered {
            log(&format!("Could not register WebView2 ProcessFailed handler: {error}"));
        }
    });
    if let Err(error) = result {
        log(&format!("Could not access live webview for ProcessFailed handler: {error}"));
    }
}

#[cfg(windows)]
const MAX_RECOVERY_ATTEMPTS: u32 = 3;

/// Reopens a crashed window with its original query (same span epoch and generation). A
/// stale callback, whose window or session was replaced, closed or split since, does nothing.
#[cfg(windows)]
async fn recover(app: AppHandle, monitor_id: String, crashed: Entry, query: String, attempt: u32) {
    let registry = app.state::<LiveWindows>();
    for retry in attempt..MAX_RECOVERY_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(250 << retry)).await;
        let _operation = registry.operations.lock().await;
        let current = registry.labels.lock().unwrap_or_else(|p| p.into_inner()).get(&monitor_id) == Some(&crashed);
        if !current {
            return;
        }
        let staged = match crate::find_monitor(&app, &monitor_id) {
            Ok(mon) => stage(&app, &mon, &query, crashed.route.as_deref()).await,
            Err(error) => Err(error),
        };
        match staged {
            Ok(window) => {
                let again = Staged { monitor_id, window, rect: crashed.rect, query, route: crashed.route.clone(), generation: crashed.generation, epoch_ms: crashed.epoch_ms };
                return publish(&app, again, retry + 1);
            }
            Err(error) => crate::logging::log(&format!("{} recovery attempt {} failed: {error}", crashed.label, retry + 1)),
        }
    }
}

const WATCH_TICK: Duration = Duration::from_millis(250);
/// With no live window there is nothing to watch: poll for one rarely.
const WATCH_IDLE: Duration = Duration::from_secs(1);

/// Turns each evaluation into the messages that must be sent: a window is told when its
/// display's state changes, and once whenever a window is new (published, or recovered after
/// a crash), so a replacement never inherits a stale idea of its display.
#[derive(Default)]
struct Dispatcher {
    tracker: occlusion::OcclusionTracker,
    sent: HashMap<String, bool>,
}

impl Dispatcher {
    fn step(&mut self, live: &[LiveRef], snapshot: &occlusion::Snapshot) -> Vec<(String, bool)> {
        let rects: Vec<Rect> = live.iter().map(|l| l.rect).collect();
        self.tracker.retain(|id| live.iter().any(|l| l.monitor_id == id));
        self.sent.retain(|label, _| live.iter().any(|l| &l.label == label));
        live.iter()
            .zip(snapshot.inactive_for(&rects))
            .filter_map(|(l, inactive)| {
                let active = self.tracker.observe(&l.monitor_id, inactive);
                (self.sent.insert(l.label.clone(), active) != Some(active)).then(|| (l.label.clone(), active))
            })
            .collect()
    }
}

/// Starts the one thread that pauses live wallpapers on covered displays and while the
/// session is locked. Only Windows can be sampled; elsewhere nothing is ever paused.
pub fn spawn_watcher(app: AppHandle) {
    if !cfg!(windows) {
        return;
    }
    let spawned = std::thread::Builder::new().name("parallax-occlusion".into()).spawn(move || {
        let registry = app.state::<LiveWindows>();
        let mut dispatcher = Dispatcher::default();
        loop {
            let live = registry.snapshot();
            if live.is_empty() {
                dispatcher = Dispatcher::default();
                std::thread::sleep(WATCH_IDLE);
                continue;
            }
            if let Some(snapshot) = occlusion::sample() {
                for (label, active) in dispatcher.step(&live, &snapshot) {
                    registry.set_window_active(&app, &label, active);
                }
            }
            std::thread::sleep(WATCH_TICK);
        }
    });
    if let Err(error) = spawned {
        crate::logging::log(&format!("Could not start the occlusion watcher: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use occlusion::{MonitorGeometry, Snapshot, WindowSample};

    #[test]
    fn encodes_like_js() {
        assert_eq!(encode_component(r"C:\v\a b.mp4"), "C%3A%5Cv%5Ca%20b.mp4");
    }

    #[test]
    fn video_query_points_at_loopback_server() {
        let item = Item { id: "local-3".into(), kind: Kind::Video, title: "t".into(), thumb: String::new(), src: "/v/a b.mp4".into(), width: 0, height: 0, origin: "local".into(), score: None };
        let q = live_query(&item, Fit::Contain, "http://127.0.0.1:5000/media/abc", &item.id).unwrap();
        assert_eq!(q, "kind=video&src=http%3A%2F%2F127.0.0.1%3A5000%2Fmedia%2Fabc%2Flocal-3&fit=contain");
        assert!(!q.contains("asset"));
        let q = live_query(&item, Fit::Cover, "http://127.0.0.1:5000/media/abc", "px-00ff").unwrap();
        assert!(q.contains("%2Fpx-00ff&") && !q.contains("local-3"));
    }

    #[test]
    fn span_query_carries_member_place_and_shared_clock() {
        let mon = crate::monitors::describe(1, None, 1920, 0, 1920, 1080, 1.25, false);
        let place = SpanPlace { x: 1920, y: 0, width: 3840, height: 1080 };
        assert_eq!(span_query(place, &mon, 1_700_000_000_000, 7, false), "&spanX=1920&spanY=0&spanW=3840&spanH=1080&monW=1920&monH=1080&spanEpochMs=1700000000000&sessionGen=7");
        assert!(span_query(place, &mon, 1, 7, true).ends_with("&sessionGen=7&sliced=1"));
    }

    #[test]
    fn pause_script_carries_state_and_revision_and_waits_for_the_page() {
        let script = active_script(false, 42);
        assert!(script.contains("f(false,42)") && script.contains("window.__parallaxSetActive") && script.contains("setTimeout"));
        assert!(active_script(true, 7).contains("f(true,7)"));
    }

    fn live_ref(id: &str, label: &str, rect: Rect) -> LiveRef {
        LiveRef { monitor_id: id.into(), label: label.into(), rect }
    }

    fn window(rect: Rect) -> WindowSample {
        WindowSample { rect, visible: true, minimized: false, cloaked: false, class_name: "Notepad".into(), ex_transparent: false, ex_toolwindow: false, opaque_layered: true }
    }

    fn entry(label: &str, route: Option<&str>) -> Entry {
        Entry { label: label.into(), generation: 1, rect: Rect { x: 0, y: 0, width: 1, height: 1 }, route: route.map(str::to_owned), epoch_ms: None }
    }

    #[test]
    fn staged_routes_stay_pinned_from_staging_until_publish_or_discard() {
        let registry = LiveWindows::default();
        registry.labels.lock().unwrap().insert("A".into(), entry("live-0", Some("px-old")));
        assert_eq!(registry.routes(), HashSet::from(["px-old".to_string()]));

        // Staging a proxy window reserves its route; originals reserve nothing.
        registry.pin("live-1", Some("px-new"));
        registry.pin("live-2", None);
        assert_eq!(registry.routes(), HashSet::from(["px-old".to_string(), "px-new".to_string()]));

        // An unrelated window being published or closed meanwhile changes only the published
        // half: the settling window's route is still in the set the eviction keeps.
        registry.labels.lock().unwrap().insert("B".into(), entry("live-3", None));
        registry.labels.lock().unwrap().remove("A");
        assert_eq!(registry.routes(), HashSet::from(["px-new".to_string()]));

        // Publishing moves the route from pending to published without a gap...
        registry.labels.lock().unwrap().insert("A".into(), entry("live-1", Some("px-new")));
        registry.unpin("live-1");
        assert_eq!(registry.routes(), HashSet::from(["px-new".to_string()]));
        // ...and discarding (or destroying) a staged window releases it.
        registry.pin("live-4", Some("px-gone"));
        registry.unpin("live-4");
        assert_eq!(registry.routes(), HashSet::from(["px-new".to_string()]));
    }

    #[test]
    fn current_reports_published_windows_in_the_requested_order() {
        let registry = LiveWindows::default();
        let mut with_epoch = entry("live-0", Some("px-a-0"));
        with_epoch.epoch_ms = Some(1_700_000_000_000);
        registry.labels.lock().unwrap().insert("A".into(), with_epoch.clone());
        let got = registry.current(&["B".to_string(), "A".to_string()]);
        assert_eq!(got, [None, Some(with_epoch.clone())]);
        assert_eq!((with_epoch.route(), with_epoch.epoch_ms()), (Some("px-a-0"), Some(1_700_000_000_000)));
    }

    #[test]
    fn serves_only_when_every_member_already_streams_its_route() {
        let routes = vec!["px-a-0".to_string(), "px-a-1".to_string()];
        let (m0, m1) = (Some(entry("live-0", Some("px-a-0"))), Some(entry("live-1", Some("px-a-1"))));
        assert!(serves(&[m0.clone(), m1.clone()], &routes));
        assert!(!serves(&[m0.clone(), Some(entry("live-1", None))], &routes), "an original window still needs replacing");
        assert!(!serves(&[m0.clone(), None], &routes));
        assert!(!serves(&[m1.clone(), m0.clone()], &routes), "routes are per member, in order");
        assert!(!serves(&[m0], &routes) && !serves(&[], &[]));
    }

    #[test]
    fn a_span_swap_reuses_the_sessions_epoch_only_when_it_is_unambiguous() {
        let member = |label: &str, generation: u64, epoch: Option<u64>| Some(Entry { generation, epoch_ms: epoch, ..entry(label, None) });
        assert_eq!(shared_epoch(&[member("live-0", 4, Some(99)), member("live-1", 4, Some(99))]), Some(99));
        assert_eq!(shared_epoch(&[member("live-0", 4, Some(99)), member("live-1", 4, Some(100))]), None, "disagreeing epochs");
        assert_eq!(shared_epoch(&[member("live-0", 4, Some(99)), member("live-1", 5, Some(99))]), None, "two sessions");
        assert_eq!(shared_epoch(&[member("live-0", 4, Some(99)), None]), None, "a member is missing");
        assert_eq!(shared_epoch(&[member("live-0", 4, None)]), None, "a single display has no span clock");
        assert_eq!(shared_epoch(&[]), None);
    }

    #[test]
    fn a_failed_geometry_sample_resumes_a_paused_display_unless_the_session_is_locked() {
        let a = Rect { x: 0, y: 0, width: 1920, height: 1080 };
        let geometry = vec![MonitorGeometry { monitor: a, work: a }];
        let live = [live_ref("A", "live-0", a)];
        let mut d = Dispatcher::default();
        let covered = Snapshot::from_parts(Some(geometry), Some(vec![window(a)]), false);
        d.step(&live, &covered);
        d.step(&live, &covered);
        assert!(d.step(&live, &covered).is_empty(), "paused and steady");
        // The sampler fails transiently: the display must not stay paused.
        assert_eq!(d.step(&live, &Snapshot::from_parts(None, None, false)), [("live-0".to_string(), true)]);
        // A positive lock still pauses (after the usual hysteresis) even without geometry.
        let locked = Snapshot::from_parts(None, None, true);
        assert!(d.step(&live, &locked).is_empty());
        assert_eq!(d.step(&live, &locked), [("live-0".to_string(), false)]);
    }

    #[test]
    fn dispatches_only_transitions_and_new_windows() {
        let (a, b) = (Rect { x: 0, y: 0, width: 1920, height: 1080 }, Rect { x: 1920, y: 0, width: 1920, height: 1080 });
        let monitors = vec![MonitorGeometry { monitor: a, work: a }, MonitorGeometry { monitor: b, work: b }];
        let snap = |windows: Vec<WindowSample>, locked: bool| Snapshot { monitors: monitors.clone(), windows, locked };
        let mut d = Dispatcher::default();
        let live = [live_ref("A", "live-0", a), live_ref("B", "live-1", b)];

        // New windows are told their (active) state once, then nothing while it holds.
        assert_eq!(d.step(&live, &snap(vec![], false)).len(), 2);
        assert!(d.step(&live, &snap(vec![], false)).is_empty());

        // A covers A: the first tick is absorbed by hysteresis, the second pauses only A.
        let covered = snap(vec![window(a)], false);
        assert!(d.step(&live, &covered).is_empty());
        assert_eq!(d.step(&live, &covered), [("live-0".to_string(), false)]);
        assert!(d.step(&live, &covered).is_empty(), "no repeats while paused");

        // Uncovering resumes at once.
        assert_eq!(d.step(&live, &snap(vec![], false)), [("live-0".to_string(), true)]);

        // A replacement window for a paused display is told the state immediately.
        d.step(&live, &covered);
        d.step(&live, &covered);
        let replaced = [live_ref("A", "live-2", a), live_ref("B", "live-1", b)];
        assert_eq!(d.step(&replaced, &covered), [("live-2".to_string(), false)]);

        // Locking pauses every display after two ticks; unlocking resumes them.
        let locked = snap(vec![], true);
        d.step(&replaced, &locked);
        assert_eq!(d.step(&replaced, &locked), [("live-1".to_string(), false)]);
        assert_eq!(d.step(&replaced, &snap(vec![], false)), [("live-2".to_string(), true), ("live-1".to_string(), true)]);
    }
}
