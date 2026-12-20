mod config;
mod desktop;
mod library;
mod live;
mod logging;
mod media;
mod monitors;
mod proxy;
mod span;
mod suggest;

use config::{Assignment, Fit, RecentEntry, Restore, SpanAssignment, Store, TargetKind};
use library::{Item, Kind, Page, Source};
use media::Media;
use tokio::io::AsyncWriteExt;
use desktop::Rect;
use monitors::{Monitor, SpanGroup};
use tauri_plugin_dialog::DialogExt;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

struct AppState {
    store: Mutex<Store>,
    http: reqwest::Client,
    pixabay_searches: Mutex<BTreeMap<String, (Instant, Page)>>,
}

type CmdResult<T> = Result<T, String>;

fn lock(state: &AppState) -> std::sync::MutexGuard<'_, Store> {
    state.store.lock().unwrap_or_else(|p| p.into_inner())
}

fn with_scores(mut items: Vec<Item>, width: u32, height: u32) -> Vec<Item> {
    for it in &mut items {
        it.score = (it.width > 0 && it.height > 0).then(|| suggest::score(it.width, it.height, width, height));
    }
    items
}

#[tauri::command]
fn get_monitors(app: AppHandle) -> CmdResult<Vec<Monitor>> {
    monitors::list(&app)
}

/// Compatible span groups for the current layout, largest first.
#[tauri::command]
fn get_spans(app: AppHandle) -> CmdResult<Vec<SpanGroup>> {
    Ok(monitors::detect_spans(&monitors::list(&app)?))
}

#[tauri::command]
async fn search_wallhaven(state: State<'_, AppState>, query: String, width: u32, height: u32, match_ratio: bool, page: u32) -> CmdResult<Page> {
    search_online(state, Source::Wallhaven, query, width, height, match_ratio, page, None).await
}

/// Fewer ranked results than this on a narrow first page retries with widened provider filters.
const SPARSE_PAGE: usize = 6;

/// `width`/`height` are the target's: a display or a span's union bounds. `broad` repeats a
/// widened search for later pages (see [`Page::broad`]).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn search_online(state: State<'_, AppState>, source: Source, query: String, width: u32, height: u32, match_ratio: bool, page: u32, broad: Option<bool>) -> CmdResult<Page> {
    let broad = broad.unwrap_or(false);
    let mut results = ranked_page(&state, source, &query, (width, height), match_ratio, page, broad).await?;
    let widenable = matches!(source, Source::Wallhaven | Source::Wikimedia);
    if widenable && match_ratio && !broad && page <= 1 && results.items.len() < SPARSE_PAGE {
        results = ranked_page(&state, source, &query, (width, height), match_ratio, page, true).await?;
    }
    Ok(results)
}

/// One provider page, allowlisted and ranked for the target by [`suggest::rank`]. Pagination
/// stays the provider's, so a filtered page can still offer more. Wallhaven already filtered
/// by its `ratios` hint, so it is only ranked.
async fn ranked_page(state: &AppState, source: Source, query: &str, target: (u32, u32), match_ratio: bool, page: u32, broad: bool) -> CmdResult<Page> {
    let key = if matches!(source, Source::Pixabay) {
        lock(state).data.pixabay_api_key.clone()
    } else {
        None
    };
    let url = source.url(query, target, match_ratio, page, key.as_deref(), broad)?;
    let cached = if key.is_some() {
        let mut cache = state.pixabay_searches.lock().unwrap_or_else(|p| p.into_inner());
        cache.retain(|_, (fetched, _)| fetched.elapsed() < Duration::from_secs(24 * 60 * 60));
        cache.get(&url).map(|(_, results)| results.clone())
    } else {
        None
    };
    let mut results = match cached {
        Some(results) => results,
        None => {
            let results = fetch_page(&state.http, source, &url).await?;
            let store = lock(state);
            if key.is_some() && store.data.pixabay_api_key == key {
                let mut cache = state.pixabay_searches.lock().unwrap_or_else(|p| p.into_inner());
                if cache.len() >= 32 {
                    if let Some(oldest) = cache.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                        cache.remove(&oldest);
                    }
                }
                cache.insert(url, (Instant::now(), results.clone()));
            }
            results
        }
    };
    let wallhaven = matches!(source, Source::Wallhaven);
    if !wallhaven {
        results.items.retain(|item| library::is_allowed_remote(&item.src));
    }
    results.items = suggest::rank(results.items, target.0, target.1, match_ratio && !wallhaven);
    results.broad = broad;
    Ok(results)
}

async fn fetch_page(http: &reqwest::Client, source: Source, url: &str) -> CmdResult<Page> {
    let name = source.name();
    let resp = http.get(url).timeout(Duration::from_secs(30)).send().await
        .map_err(|_| format!("Couldn't reach {name}. Check your connection and try again."))?;
    if !resp.status().is_success() {
        return Err(format!("{name} returned {}. Check your settings and try again.", resp.status()));
    }
    // Reqwest errors may contain the Pixabay API key in the request URL.
    let body = resp.text().await.map_err(|_| format!("Couldn't read the response from {name}."))?;
    source.parse(&body)
}

#[tauri::command]
fn get_pixabay_key(state: State<'_, AppState>) -> bool {
    lock(&state).data.pixabay_api_key.is_some()
}

#[tauri::command]
fn set_pixabay_key(state: State<'_, AppState>, key: String) -> CmdResult<()> {
    let key = key.trim();
    let mut store = lock(&state);
    let previous = std::mem::replace(&mut store.data.pixabay_api_key, (!key.is_empty()).then(|| key.to_owned()));
    if let Err(error) = store.save() {
        store.data.pixabay_api_key = previous;
        return Err(error);
    }
    state.pixabay_searches.lock().unwrap_or_else(|p| p.into_inner()).clear();
    Ok(())
}

#[tauri::command]
fn get_local(state: State<'_, AppState>, width: u32, height: u32) -> Vec<Item> {
    with_scores(lock(&state).data.local.clone(), width, height)
}

/// Opens the native file picker in Rust so only paths the user picked are
/// ever added to the asset scope (the webview can't name arbitrary files).
#[tauri::command]
async fn import_files(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>) -> CmdResult<Vec<Item>> {
    let picked = app
        .dialog()
        .file()
        .set_title("Import wallpapers")
        .add_filter("Images and videos", &["jpg", "jpeg", "png", "webp", "bmp", "gif", "mp4", "webm", "mov", "m4v"])
        .blocking_pick_files()
        .unwrap_or_default();
    let known: Vec<String> = lock(&state).data.local.iter().map(|i| i.src.clone()).collect();
    let thumbs = thumb_dir(&app)?;
    // Reading headers and running ffmpeg is blocking work: keep it off the async workers.
    let probed = tauri::async_runtime::spawn_blocking(move || {
        picked
            .into_iter()
            .filter_map(|fp| {
                let path = fp.into_path().ok()?;
                let kind = library::kind_for_path(&path)?;
                if !path.is_file() || known.iter().any(|k| Path::new(k) == path) {
                    return None;
                }
                let ((width, height), poster) = match kind {
                    Kind::Image => (imagesize::size(&path).map(|s| (s.width as u32, s.height as u32)).unwrap_or((0, 0)), None),
                    _ => library::probe_video(&path, &thumbs),
                };
                Some((path, kind, width, height, poster))
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| e.to_string())?;

    let mut added: Vec<Item> = Vec::new();
    let mut store = lock(&state);
    for (path, kind, width, height, poster) in probed {
        let src = path.to_string_lossy().into_owned();
        if store.data.local.iter().any(|i| i.src == src) {
            continue;
        }
        let _ = app.asset_protocol_scope().allow_file(&path);
        let title = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Untitled").to_string();
        let thumb = poster.map_or_else(|| src.clone(), |p| p.to_string_lossy().into_owned());
        let id = format!("local-{}", store.take_local_id());
        added.push(Item { id, kind, title, thumb, src, width, height, origin: "local".into(), score: None });
    }
    store.data.local.extend(added.iter().cloned());
    sync_media(&media, &store);
    store.save()?;
    Ok(added)
}

fn thumb_dir(app: &AppHandle) -> CmdResult<PathBuf> {
    Ok(app.path().app_cache_dir().map_err(|e| e.to_string())?.join("thumbs"))
}

/// Rebuilds the media routes from the store, the only source of paths the loopback
/// server may serve. Call after every change to the library, assignments, or history.
fn sync_media(media: &Media, store: &Store) {
    // History -> assigned (individual, spanned, span fallbacks) -> library, so library
    // entries win any id clash.
    media.sync(store.data.items());
}

/// Deletes a generated poster once nothing in the library, assignments, or history references that poster path.
fn drop_orphan_poster(app: &AppHandle, store: &Store, item: &Item) {
    if item.thumb == item.src {
        return;
    }
    let in_use = store.data.items().any(|i| i.thumb == item.thumb);
    // Only files inside our own cache dir are ours to delete.
    if let (false, Ok(dir)) = (in_use, thumb_dir(app)) {
        if Path::new(&item.thumb).starts_with(dir) {
            let _ = std::fs::remove_file(&item.thumb);
        }
    }
}

/// Existing local videos imported before posters existed: probe them in the background.
fn backfill_posters(app: &AppHandle) {
    let state = app.state::<AppState>();
    let todo: Vec<String> = lock(&state).data.local.iter().filter(|i| i.kind == Kind::Video && i.thumb == i.src).map(|i| i.src.clone()).collect();
    let Ok(dir) = thumb_dir(app) else { return };
    let mut changed = false;
    for src in todo {
        let path = PathBuf::from(&src);
        if !path.is_file() {
            continue;
        }
        let ((width, height), poster) = library::probe_video(&path, &dir);
        if poster.is_none() && width == 0 {
            continue; // no ffmpeg, or unreadable: keep the plain video fallback
        }
        let mut store = lock(&state);
        for it in store.data.items_mut().filter(|i| i.kind == Kind::Video && i.src == src) {
            if it.width == 0 {
                (it.width, it.height) = (width, height);
            }
            if let Some(p) = &poster {
                it.thumb = p.to_string_lossy().into_owned();
            }
        }
        sync_media(&app.state::<Media>(), &store);
        changed = store.save().is_ok() || changed;
    }
    if changed {
        let _ = app.emit("library-updated", ());
    }
}

#[tauri::command]
fn remove_local(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, id: String) -> CmdResult<()> {
    let mut store = lock(&state);
    let removed = store.data.local.iter().find(|i| i.id == id).cloned();
    store.data.local.retain(|i| i.id != id);
    if let Some(item) = removed {
        drop_orphan_poster(&app, &store, &item);
    }
    sync_media(&media, &store);
    store.save()
}

#[tauri::command]
fn get_media_base(media: State<'_, Media>) -> String {
    media.base()
}

#[tauri::command]
fn get_assignments(state: State<'_, AppState>) -> BTreeMap<String, Assignment> {
    lock(&state).data.assignments.clone()
}

#[tauri::command]
fn get_span_assignments(state: State<'_, AppState>) -> BTreeMap<String, SpanAssignment> {
    lock(&state).data.span_assignments.clone()
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A history entry scored for the selected display; `missing` marks local
/// files that no longer exist on disk.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecentView {
    #[serde(flatten)]
    entry: RecentEntry,
    missing: bool,
}

#[tauri::command]
fn get_recent(state: State<'_, AppState>, width: u32, height: u32) -> Vec<RecentView> {
    let entries = lock(&state).data.recent.clone();
    entries
        .into_iter()
        .map(|mut entry| {
            let missing = entry.item.origin == "local" && entry.item.kind != Kind::Scene && !Path::new(&entry.item.src).is_file();
            entry.item = with_scores(vec![entry.item], width, height).remove(0);
            RecentView { entry, missing }
        })
        .collect()
}

#[tauri::command]
fn remove_recent(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, applied_at: u64, item_id: String, monitor_id: String) -> CmdResult<()> {
    let mut store = lock(&state);
    let previous = store.data.recent.clone();
    let removed: Vec<Item> = store
        .data
        .recent
        .iter()
        .filter(|e| e.applied_at == applied_at && e.item.id == item_id && e.monitor_id == monitor_id)
        .map(|e| e.item.clone())
        .collect();
    store.data.recent.retain(|e| !(e.applied_at == applied_at && e.item.id == item_id && e.monitor_id == monitor_id));
    if let Err(e) = store.save() {
        store.data.recent = previous;
        return Err(e);
    }
    for item in &removed {
        drop_orphan_poster(&app, &store, item);
    }
    sync_media(&media, &store);
    drop(store);
    let _ = app.emit("recent-changed", ());
    Ok(())
}

#[tauri::command]
fn clear_recent(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>) -> CmdResult<()> {
    let mut store = lock(&state);
    let previous = std::mem::take(&mut store.data.recent);
    if let Err(e) = store.save() {
        store.data.recent = previous;
        return Err(e);
    }
    for entry in &previous {
        drop_orphan_poster(&app, &store, &entry.item);
    }
    sync_media(&media, &store);
    drop(store);
    let _ = app.emit("recent-changed", ());
    Ok(())
}

#[tauri::command]
fn get_autostart(app: AppHandle) -> CmdResult<bool> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

fn change_autostart(app: &AppHandle, enabled: bool) -> CmdResult<()> {
    if enabled {
        app.autolaunch().enable()
    } else {
        app.autolaunch().disable()
    }
    .map_err(|e| e.to_string())
}

fn sync_autostart_controls(app: &AppHandle) {
    let handle = app.clone();
    if let Err(e) = app.run_on_main_thread(move || match get_autostart(handle.clone()) {
        Ok(enabled) => {
            if let Err(e) = handle.state::<CheckMenuItem<tauri::Wry>>().set_checked(enabled) {
                logging::log(&format!("Update tray autostart: {e}"));
            }
            let _ = handle.emit("autostart-changed", enabled);
        }
        Err(e) => logging::log(&format!("Read autostart state: {e}")),
    }) {
        logging::log(&format!("Sync autostart controls: {e}"));
    }
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let result = (|| {
        let mut store = lock(&state);
        if !store.data.autostart_initialized {
            store.data.autostart_initialized = true;
            if let Err(e) = store.save() {
                store.data.autostart_initialized = false;
                return Err(e);
            }
        }
        change_autostart(&app, enabled)
    })();
    sync_autostart_controls(&app);
    result
}

#[tauri::command]
fn desktop_status() -> bool {
    desktop::desktop_ready()
}

/// Event fired whenever the applied wallpaper set changes (apply, clear, restore).
const WALLPAPER_CHANGED: &str = "wallpaper://changed";

/// Canonical built-in scene catalog.
fn builtin_scene(id_or_src: &str) -> Option<(&'static str, &'static str)> {
    match id_or_src {
        "aurora" => Some(("aurora", "Aurora")),
        "tides" => Some(("tides", "Tides")),
        "nebula" => Some(("nebula", "Nebula")),
        "dunes" => Some(("dunes", "Dunes")),
        "grid" => Some(("grid", "Horizon Grid")),
        _ => None,
    }
}

/// The webview is untrusted: every item is checked against its `(origin, kind)`
/// before the engine touches it. Built-in scenes resolve from the static catalog,
/// allowlisted online sources are host- and id-checked, and local files must match
/// a backend-owned record in the library, assignments, or history.
fn authorize_in(data: &config::Config, item: &Item) -> CmdResult<Item> {
    match (item.origin.as_str(), item.kind) {
        ("builtin", Kind::Scene) => {
            let (slug, name) = builtin_scene(&item.src).ok_or("Unknown built-in scene.")?;
            Ok(Item {
                id: format!("scene-{slug}"),
                kind: Kind::Scene,
                title: name.into(),
                thumb: slug.into(),
                src: slug.into(),
                width: 0,
                height: 0,
                origin: "builtin".into(),
                score: None,
            })
        }
        ("builtin", _) => Err("Built-in wallpapers must be live scenes.".into()),
        ("wallhaven" | "wikimedia" | "cma", Kind::Image) | ("pixabay", Kind::Video) => {
            if !library::is_allowed_remote(&item.src) {
                return Err("Refusing to download from an unknown host.".into());
            }
            if !library::is_safe_id(&item.id) {
                return Err("Invalid wallpaper id.".into());
            }
            Ok(item.clone())
        }
        ("wallhaven" | "wikimedia" | "cma" | "pixabay", _) => Err("Unsupported wallpaper kind for this source.".into()),
        ("local", Kind::Image | Kind::Video) => {
            let known = data
                .local
                .iter()
                .chain(data.items())
                .find(|i| i.origin == "local" && i.kind == item.kind && i.id == item.id)
                .ok_or("That file isn't in your library. Import it first.")?;
            if !Path::new(&known.src).is_file() {
                return Err(format!("“{}” was moved or deleted.", known.title));
            }
            Ok(known.clone())
        }
        _ => Err("Unsupported wallpaper source.".into()),
    }
}

async fn resolve_remote_media(app: &AppHandle, http: &reqwest::Client, item: &Item) -> CmdResult<PathBuf> {
    if !library::is_allowed_remote(&item.src) {
        return Err("Refusing to download from an unknown host.".into());
    }
    if !library::is_safe_id(&item.id) {
        return Err("Invalid wallpaper id.".into());
    }
    let url = url::Url::parse(&item.src).map_err(|e| e.to_string())?;
    let ext = Path::new(url.path()).extension().and_then(|e| e.to_str())
        .unwrap_or_default().to_ascii_lowercase();
    match (item.kind, ext.as_str()) {
        (Kind::Image, "jpg" | "jpeg" | "png" | "webp") | (Kind::Video, "mp4") => {}
        _ => return Err("Unsupported wallpaper file extension.".into()),
    }
    let dir = app.path().app_cache_dir().map_err(|e| e.to_string())?.join("wallpapers");
    let file = dir.join(format!("{}.{ext}", item.id));
    if !file.is_file() {
        tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
        let dl_timeout = if item.kind == Kind::Video { Duration::from_secs(180) } else { Duration::from_secs(60) };
        let mut resp = http.get(url).timeout(dl_timeout).send().await
            .map_err(|_| "Download failed. Check your connection and try again.".to_string())?;
        if !resp.status().is_success() || !library::is_allowed_remote(resp.url().as_str()) {
            return Err(format!("Download failed ({}).", resp.status()));
        }
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!("{}.{}.{seq}.{ext}.part", item.id, std::process::id()));
        let result = async {
            let mut output = tokio::fs::File::create(&tmp).await.map_err(|e| e.to_string())?;
            while let Some(chunk) = resp.chunk().await.map_err(|_| "Wallpaper download interrupted.".to_string())? {
                output.write_all(&chunk).await.map_err(|e| e.to_string())?;
            }
            output.flush().await.map_err(|e| e.to_string())?;
            drop(output);
            tokio::fs::rename(&tmp, &file).await.map_err(|e| e.to_string())
        }.await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        result?;
    }
    if item.kind == Kind::Video {
        app.asset_protocol_scope().allow_file(&file).map_err(|e| e.to_string())?;
        app.state::<Media>().register_cached(&item.id, file.clone());
    }
    Ok(file)
}

async fn resolve_media(app: &AppHandle, http: &reqwest::Client, item: &Item) -> CmdResult<Option<PathBuf>> {
    match (item.origin.as_str(), item.kind) {
        ("wallhaven" | "wikimedia" | "cma", Kind::Image) | ("pixabay", Kind::Video) => {
            resolve_remote_media(app, http, item).await.map(Some)
        }
        ("local", Kind::Image) => {
            let path = PathBuf::from(&item.src);
            if path.is_file() { Ok(Some(path)) } else { Err(format!("Wallpaper was moved or deleted: {}", item.title)) }
        }
        ("local", Kind::Video) | ("builtin", Kind::Scene) => Ok(None),
        _ => Err("Invalid wallpaper source.".into()),
    }
}

#[tauri::command]
fn get_optimize_live_videos(state: State<'_, AppState>) -> bool {
    lock(&state).data.optimize_live_videos
}

#[tauri::command]
async fn set_optimize_live_videos(app: AppHandle, state: State<'_, AppState>, enabled: bool) -> CmdResult<()> {
    // Serialized with apply / swap_in: a toggle can't land between a swap's checks and its commit.
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    {
        let mut store = lock(&state);
        let previous = std::mem::replace(&mut store.data.optimize_live_videos, enabled);
        if let Err(e) = store.save() {
            store.data.optimize_live_videos = previous;
            return Err(e);
        }
    }
    if enabled {
        queue_active_videos(&app);
    } else {
        app.state::<proxy::Proxies>().cancel_all();
    }
    Ok(())
}

/// Tells the main window how a display's video optimization is going.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyStatus<'a> {
    target_id: &'a str,
    item_id: &'a str,
    /// `queued` | `optimizing` | `ready` | `failed` | `unavailable`
    state: &'static str,
}

fn emit_proxy(app: &AppHandle, target_id: &str, item_id: &str, state: &'static str) {
    let _ = app.emit_to("main", "proxy-status", ProxyStatus { target_id, item_id, state });
}

/// The optimization job for showing `item` (its `src` is the file to play) on `spec`, when
/// optimizing is on and the item is a readable video.
fn optimization_job(app: &AppHandle, target: &str, item: &Item, spec: proxy::TargetSpec, fit: Fit) -> Option<proxy::Job> {
    if item.kind != Kind::Video || !lock(&app.state::<AppState>()).data.optimize_live_videos {
        return None;
    }
    proxy::Job::new(target, &item.id, Path::new(&item.src), spec, fit)
}

/// Routes `job`'s finished proxy files, when they all exist, and marks them recently used.
fn use_ready_proxy(app: &AppHandle, job: &proxy::Job) -> Option<Vec<String>> {
    let files = job.ready(app.state::<proxy::Proxies>().dir())?;
    let media = app.state::<Media>();
    let routes = job.routes();
    for (route, file) in routes.iter().zip(files) {
        proxy::touch(&file);
        media.register_proxy(route, file);
    }
    Some(routes)
}

/// Shows a video on `mon`: its ready proxy at once, else the original at once with the
/// proxy made in the background and swapped in when done. Hold the operations lock.
async fn open_video(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit) -> CmdResult<()> {
    let job = optimization_job(app, &mon.id, item, proxy::TargetSpec::Single { width: mon.width, height: mon.height }, fit);
    let routes = job.as_ref().and_then(|j| use_ready_proxy(app, j));
    live::open(app, mon, item, fit, routes.as_ref().map(|r| r[0].as_str())).await?;
    match (job, routes) {
        (Some(job), Some(_)) => emit_proxy(app, &job.target, &job.item_id, "ready"),
        (Some(job), None) => queue_job(app, job),
        _ => {}
    }
    Ok(())
}

/// Queues `job` behind the display's current (original) window, or swaps a finished proxy in.
fn queue_job(app: &AppHandle, job: proxy::Job) {
    let proxies = app.state::<proxy::Proxies>();
    if job.ready(proxies.dir()).is_some() {
        let app = app.clone();
        tauri::async_runtime::spawn(async move { swap_in(&app, &job).await });
    } else if proxy::tools_checked() == Some(false) {
        // Never spawns the tool check here (callers hold the operations lock); until it has
        // run, the worker finds out and reports `Unavailable` itself.
        emit_proxy(app, &job.target, &job.item_id, "unavailable");
    } else if job.failed(proxies.dir()) {
        emit_proxy(app, &job.target, &job.item_id, "failed");
    } else if proxies.enqueue(job.clone()) {
        emit_proxy(app, &job.target, &job.item_id, "queued");
    }
}

/// Stops optimizing for these displays or spans: their wallpaper is changing.
fn cancel_optimizing<'a>(app: &AppHandle, targets: impl IntoIterator<Item = &'a str>) {
    let proxies = app.state::<proxy::Proxies>();
    for target in targets {
        proxies.cancel(target);
    }
}

/// Turning optimization on: optimize what is already showing, without reapplying.
fn queue_active_videos(app: &AppHandle) {
    let Ok(monitors) = monitors::list(app) else { return };
    let data = lock(&app.state::<AppState>()).data.clone();
    let media = app.state::<Media>();
    let video = |item: &Item| (item.kind == Kind::Video).then(|| media.lookup(&item.id)).flatten();
    for (id, a) in &data.assignments {
        let (Some(mon), Some(src)) = (monitors.iter().find(|m| &m.id == id), video(&a.item)) else { continue };
        let spec = proxy::TargetSpec::Single { width: mon.width, height: mon.height };
        if let Some(job) = proxy::Job::new(id, &a.item.id, &src, spec, a.fit) {
            queue_job(app, job);
        }
    }
    for (id, s) in data.span_assignments.iter().filter(|(_, s)| !s.suspended) {
        let Some(src) = video(&s.item) else { continue };
        if let Some(job) = proxy::Job::new(id, &s.item.id, &src, proxy::TargetSpec::span(s.bounds, &s.rects), s.fit) {
            queue_job(app, job);
        }
    }
}

/// The live topology a job targets, resolved fresh: its members in physical order.
struct JobTarget {
    members: Vec<Monitor>,
    group: Option<SpanGroup>,
}

impl JobTarget {
    fn ids(&self) -> Vec<String> {
        self.members.iter().map(|m| m.id.clone()).collect()
    }
}

/// Whether `job` still describes what is shown, judged against `monitors` as they are now:
/// optimization on; the same video and fit assigned; for a display, the same size; for a span,
/// the same member ids in the same order at the same rectangles and union bounds, both
/// as stored and as detected; and the source file unchanged (the key is recomputed from it).
fn verify_job(job: &proxy::Job, optimize: bool, single: Option<&Assignment>, span: Option<&SpanAssignment>, monitors: &[Monitor]) -> Option<JobTarget> {
    if !optimize {
        return None;
    }
    let target = match &job.spec {
        proxy::TargetSpec::Single { width, height } => {
            single.filter(|a| a.item.id == job.item_id && a.item.kind == Kind::Video && a.fit == job.fit)?;
            let mon = monitors.iter().find(|m| m.id == job.target).filter(|m| (m.width, m.height) == (*width, *height))?;
            JobTarget { members: vec![mon.clone()], group: None }
        }
        proxy::TargetSpec::Span { .. } => {
            let stored = span.filter(|s| !s.suspended && s.item.id == job.item_id && s.item.kind == Kind::Video && s.fit == job.fit)?;
            let group = monitors::detect_spans(monitors).into_iter().find(|g| g.id == job.target)?;
            let members = members_of(&group, monitors).ok()?;
            let rects: Vec<Rect> = members.iter().map(monitors::rect_of).collect();
            let fresh = stored.monitor_ids == group.monitor_ids && stored.bounds == group.bounds && stored.rects == rects;
            (fresh && proxy::TargetSpec::span(group.bounds, &rects) == job.spec).then_some(())?;
            JobTarget { members, group: Some(group) }
        }
    };
    let unchanged = proxy::Job::new(&job.target, &job.item_id, &job.src, job.spec.clone(), job.fit).is_some_and(|now| now.key == job.key);
    unchanged.then_some(target)
}

/// [`verify_job`] against the live store and display layout. Hold the operations lock.
fn resolve_job(app: &AppHandle, job: &proxy::Job) -> Option<JobTarget> {
    let monitors = monitors::list(app).ok()?;
    let state = app.state::<AppState>();
    let store = lock(&state);
    let data = &store.data;
    verify_job(job, data.optimize_live_videos, data.assignments.get(&job.target), data.span_assignments.get(&job.target), &monitors)
}

/// Builds hidden live windows that stream the finished proxies for `job`. A span keeps its
/// session's clock epoch (`epoch_ms`) so playback doesn't jump when the proxies take over.
async fn stage_proxy(app: &AppHandle, job: &proxy::Job, target: &JobTarget, routes: &[String], epoch_ms: u64) -> CmdResult<Vec<live::Staged>> {
    let state = app.state::<AppState>();
    let stored = {
        let store = lock(&state);
        match &job.spec {
            proxy::TargetSpec::Single { .. } => store.data.assignments.get(&job.target).map(|a| a.item.clone()),
            proxy::TargetSpec::Span { .. } => store.data.span_assignments.get(&job.target).map(|s| s.item.clone()),
        }
    };
    let mut item = stored.ok_or("The wallpaper changed.")?;
    item.src = job.src.to_string_lossy().into_owned();
    match (&job.spec, &target.group) {
        (proxy::TargetSpec::Single { .. }, _) => Ok(vec![live::stage_open(app, &target.members[0], &item, job.fit, Some(&routes[0])).await?]),
        (proxy::TargetSpec::Span { .. }, Some(group)) => {
            let places: Vec<(Monitor, live::SpanPlace)> = target
                .members
                .iter()
                .map(|m| (m.clone(), live::SpanPlace { x: i64::from(m.x) - i64::from(group.bounds.x), y: i64::from(m.y) - i64::from(group.bounds.y), width: group.bounds.width, height: group.bounds.height }))
                .collect();
            live::stage_span(app, &places, &item, job.fit, epoch_ms, Some(routes)).await
        }
        (proxy::TargetSpec::Span { .. }, None) => Err("The span's displays changed.".into()),
    }
}

/// Replaces a display's original-video window with one streaming its finished proxy, with no
/// blank frame: the new window is staged beneath the old one, given [`SETTLE`] to paint its
/// first frame while other work may run, and only then published (which destroys the old one).
///
/// Everything is decided under the operations lock, twice: before staging (is this job still
/// what is shown, against fresh topology and the source file; is the proxy already showing;
/// which windows would it replace) and after the settle (is all of that still true, and are
/// those very windows still the ones published). If not, the staged windows are discarded.
/// The routes stay pinned by the registry from before staging until publish or discard.
async fn swap_in(app: &AppHandle, job: &proxy::Job) {
    let registry = app.state::<live::LiveWindows>();
    let media = app.state::<Media>();
    let routes = job.routes();
    let (staged, ids, replaced) = {
        let _operation = registry.operations.lock().await;
        let Some(target) = resolve_job(app, job) else { return };
        let Some(files) = job.ready(app.state::<proxy::Proxies>().dir()) else { return };
        let ids = target.ids();
        let replaced = registry.current(&ids);
        if live::serves(&replaced, &routes) {
            emit_proxy(app, &job.target, &job.item_id, "ready");
            return;
        }
        for (route, file) in routes.iter().zip(files) {
            proxy::touch(&file);
            media.register_proxy(route, file);
        }
        let epoch_ms = live::shared_epoch(&replaced).unwrap_or_else(now_ms);
        match stage_proxy(app, job, &target, &routes, epoch_ms).await {
            Ok(staged) => (staged, ids, replaced),
            Err(e) => {
                media.sync_proxies(&registry.routes());
                logging::log(&format!("Stage optimized video for {}: {e}", job.target));
                emit_proxy(app, &job.target, &job.item_id, "failed");
                return;
            }
        }
    };
    tokio::time::sleep(SETTLE).await;
    let _operation = registry.operations.lock().await;
    let unchanged = resolve_job(app, job).is_some_and(|target| target.ids() == ids) && registry.current(&ids) == replaced;
    if !unchanged {
        live::discard(staged);
        return;
    }
    live::publish_all(app, staged);
    emit_proxy(app, &job.target, &job.item_id, "ready");
    drop(_operation);
    prune_proxies(app).await;
}

/// How long a staged replacement window paints beneath the old one before it takes over.
const SETTLE: Duration = Duration::from_millis(800);

/// Reacts to the optimizer worker (which runs on its own thread).
fn on_proxy_event(app: &AppHandle, job: &proxy::Job, event: proxy::Event) {
    use proxy::{Event, Outcome};
    match event {
        Event::Optimizing => emit_proxy(app, &job.target, &job.item_id, "optimizing"),
        Event::Finished(Outcome::Ready(_)) => {
            let (app, job) = (app.clone(), job.clone());
            tauri::async_runtime::spawn(async move { swap_in(&app, &job).await });
        }
        Event::Finished(Outcome::Skipped) => emit_proxy(app, &job.target, &job.item_id, "ready"),
        Event::Finished(Outcome::Unavailable) => emit_proxy(app, &job.target, &job.item_id, "unavailable"),
        Event::Finished(Outcome::Failed(why)) => {
            logging::log(&format!("Optimize video for {}: {why}", job.target));
            emit_proxy(app, &job.target, &job.item_id, "failed");
        }
        Event::Finished(Outcome::Cancelled) => {}
    }
}

/// Keeps `$APPCACHE/proxies` within budget; what live windows stream, or are about to, is
/// never removed. Runs under the operations lock, so it can't interleave with an apply or
/// swap that is registering, staging or publishing a proxy: the keep set it computes is the
/// set those operations would otherwise be racing against.
async fn prune_proxies(app: &AppHandle) {
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let media = app.state::<Media>();
    let keep: HashSet<PathBuf> = registry.routes().iter().filter_map(|route| media.lookup(route)).collect();
    let dir = app.state::<proxy::Proxies>().dir().to_path_buf();
    let _ = tauri::async_runtime::spawn_blocking(move || proxy::prune(&dir, &keep)).await;
}

fn find_monitor(app: &AppHandle, id: &str) -> CmdResult<Monitor> {
    monitors::list(app)?.into_iter().find(|m| m.id == id).ok_or_else(|| "That display is no longer connected.".into())
}

#[tauri::command]
async fn apply(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, monitor_id: String, item: Item, fit: Fit) -> CmdResult<()> {
    let item = authorize_in(&lock(&state).data, &item)?;
    let resolved = resolve_media(&app, &state.http, &item).await?;
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let mon = find_monitor(&app, &monitor_id)?;
    // Whatever was being optimized for this display (or the span it leaves) is now stale.
    let owner = config::owning_span(&lock(&state).data.span_assignments, &monitor_id).map(str::to_owned);
    cancel_optimizing(&app, owner.iter().map(String::as_str).chain([monitor_id.as_str()]));
    apply_wallpaper(&app, &mon, &item, fit, resolved).await?;
    let restores = {
        let mut store = lock(&state);
        let previous = store.data.clone();
        // Single ownership: a spanned member taking its own wallpaper dissolves the span.
        let restores = match config::owning_span(&store.data.span_assignments, &monitor_id).map(str::to_owned) {
            Some(span) => config::dissolve_span(&mut store.data, &span, Some(&monitor_id)),
            None => Vec::new(),
        };
        let applied_at = now_ms();
        store.data.assignments.insert(monitor_id.clone(), Assignment { item: item.clone(), fit, applied_at });
        let entry = RecentEntry { item, monitor_id: monitor_id.clone(), monitor_name: mon.name.clone(), fit, applied_at, target_kind: Some(TargetKind::Monitor), target_id: Some(monitor_id) };
        config::record_recent(&mut store.data.recent, entry, config::RECENT_CAP);
        sync_media(&media, &store);
        if let Err(e) = store.save() {
            store.data = previous;
            sync_media(&media, &store);
            return Err(e);
        }
        drop_orphan_posters(&app, &store, &previous);
        restores
    };
    apply_restores(&app, restores).await;
    cleanup_slices(&app).await;
    announce_applied(&app);
    enable_autostart_once(&app)
}

fn announce_applied(app: &AppHandle) {
    let _ = app.emit("assignments-changed", ());
    let _ = app.emit("recent-changed", ());
    let _ = app.emit(WALLPAPER_CHANGED, ());
}

/// Turns on start-on-login the first time a wallpaper is applied, after it is saved.
fn enable_autostart_once(app: &AppHandle) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let mut store = lock(&state);
    if store.data.autostart_initialized {
        return Ok(());
    }
    match change_autostart(app, true) {
        Ok(()) => {
            store.data.autostart_initialized = true;
            let result = store.save();
            drop(store);
            logging::log("Enabled start on login on first wallpaper apply");
            sync_autostart_controls(app);
            result
        }
        Err(e) => {
            logging::log(&format!("Enable start on login: {e}"));
            Ok(())
        }
    }
}

/// Posters of items `previous` held that nothing references any more.
fn drop_orphan_posters(app: &AppHandle, store: &Store, previous: &config::Config) {
    for item in previous.items() {
        drop_orphan_poster(app, store, item);
    }
}

async fn apply_wallpaper(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit, resolved: Option<PathBuf>) -> CmdResult<()> {
    match (item.kind, resolved) {
        (Kind::Image, Some(path)) => {
            let rect = monitors::rect_of(mon);
            tauri::async_runtime::spawn_blocking(move || desktop::set_static_wallpaper(rect, &path))
                .await.map_err(|e| e.to_string())??;
            live::close(app, &mon.id);
            Ok(())
        }
        (Kind::Video, Some(path)) => {
            let mut cached = item.clone();
            cached.src = path.to_string_lossy().into_owned();
            open_video(app, mon, &cached, fit).await
        }
        (Kind::Video, None) => open_video(app, mon, item, fit).await,
        (_, None) => live::open(app, mon, item, fit, None).await,
        _ => Err("Invalid wallpaper media.".into()),
    }
}

#[tauri::command]
async fn clear(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, monitor_id: String) -> CmdResult<()> {
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let span = config::owning_span(&lock(&state).data.span_assignments, &monitor_id).map(str::to_owned);
    if let Some(span) = span {
        return split_locked(&app, &media, &span).await;
    }
    cancel_optimizing(&app, [monitor_id.as_str()]);
    live::close(&app, &monitor_id);
    let mut store = lock(&state);
    let removed = store.data.assignments.remove(&monitor_id);
    if let Some(a) = removed {
        drop_orphan_poster(&app, &store, &a.item);
    }
    sync_media(&media, &store);
    store.save()?;
    drop(store);
    let _ = app.emit("assignments-changed", ());
    let _ = app.emit(WALLPAPER_CHANGED, ());
    Ok(())
}

fn slices_dir(app: &AppHandle) -> CmdResult<PathBuf> {
    Ok(app.path().app_cache_dir().map_err(|e| e.to_string())?.join("slices"))
}

/// Members of `group` in its physical order.
fn members_of(group: &SpanGroup, monitors: &[Monitor]) -> CmdResult<Vec<Monitor>> {
    group.monitor_ids.iter().map(|id| monitors.iter().find(|m| &m.id == id).cloned().ok_or_else(|| "A spanned display is no longer connected.".to_string())).collect()
}

/// Shows `item` across `group`. Images are sliced per member and set in one pass (rolled
/// back on failure); videos and scenes open one cropped live window per member as a batch.
/// Returns the slice generation of a static span. Hold the operations lock.
async fn show_span(app: &AppHandle, group: &SpanGroup, members: &[Monitor], item: &Item, fit: Fit, resolved: Option<PathBuf>) -> CmdResult<Option<String>> {
    let union = group.bounds;
    match (item.kind, resolved) {
        (Kind::Image, Some(path)) => {
            let dir = slices_dir(app)?;
            let rects: Vec<Rect> = members.iter().map(monitors::rect_of).collect();
            let (generation, tiles) = {
                let (dir, rects) = (dir.clone(), rects.clone());
                tauri::async_runtime::spawn_blocking(move || span::stage(&path, &dir, union, &rects, fit)).await.map_err(|e| e.to_string())??
            };
            let pairs: Vec<(Rect, PathBuf)> = rects.into_iter().zip(tiles).collect();
            let applied = tauri::async_runtime::spawn_blocking(move || desktop::set_tiles(&pairs)).await.map_err(|e| e.to_string()).and_then(|r| r);
            if let Err(e) = applied {
                // Rolled back: nothing references this generation.
                let _ = std::fs::remove_dir_all(dir.join(&generation));
                return Err(e);
            }
            for m in members {
                live::close(app, &m.id);
            }
            Ok(Some(generation))
        }
        (Kind::Video | Kind::Scene, resolved) => {
            let mut shown = item.clone();
            if let Some(path) = resolved {
                shown.src = path.to_string_lossy().into_owned();
            }
            let places: Vec<(Monitor, live::SpanPlace)> = members
                .iter()
                .map(|m| (m.clone(), live::SpanPlace { x: i64::from(m.x) - i64::from(union.x), y: i64::from(m.y) - i64::from(union.y), width: union.width, height: union.height }))
                .collect();
            let rects: Vec<Rect> = members.iter().map(monitors::rect_of).collect();
            let job = optimization_job(app, &group.id, &shown, proxy::TargetSpec::span(union, &rects), fit);
            let routes = job.as_ref().and_then(|j| use_ready_proxy(app, j));
            live::open_span(app, &places, &shown, fit, now_ms(), routes.as_deref()).await?;
            match (job, routes) {
                (Some(job), Some(_)) => emit_proxy(app, &job.target, &job.item_id, "ready"),
                (Some(job), None) => queue_job(app, job),
                _ => {}
            }
            Ok(None)
        }
        _ => Err("Invalid wallpaper media.".into()),
    }
}

/// Each member's current OS wallpaper path, recorded as a fallback for when the span dissolves.
async fn system_wallpapers(members: &[Monitor]) -> BTreeMap<String, String> {
    let current = tauri::async_runtime::spawn_blocking(desktop::current_wallpapers).await.unwrap_or_default();
    let rects: Vec<Rect> = current.iter().map(|(r, _)| *r).collect();
    members
        .iter()
        .filter_map(|m| desktop::best_match(&monitors::rect_of(m), &rects).map(|i| (m.id.clone(), current[i].1.clone())))
        .collect()
}

/// Gives dissolved members their fallback back. Failures are logged: the span is already gone.
async fn apply_restores(app: &AppHandle, restores: Vec<Restore>) {
    if restores.is_empty() {
        return;
    }
    let state = app.state::<AppState>();
    let monitors = monitors::list(app).unwrap_or_default();
    for restore in restores {
        let id = restore.monitor_id().to_owned();
        let Some(mon) = monitors.iter().find(|m| m.id == id) else {
            live::close(app, &id);
            continue;
        };
        let result = match restore {
            Restore::Assignment(_, a) => match resolve_media(app, &state.http, &a.item).await {
                Ok(resolved) => apply_wallpaper(app, mon, &a.item, a.fit, resolved).await,
                Err(e) => Err(e),
            },
            Restore::System(_, path) => {
                live::close(app, &id);
                let rect = monitors::rect_of(mon);
                let path = PathBuf::from(path);
                if path.is_file() {
                    tauri::async_runtime::spawn_blocking(move || desktop::set_static_wallpaper(rect, &path)).await.map_err(|e| e.to_string()).and_then(|r| r)
                } else {
                    Ok(())
                }
            }
            Restore::Nothing(_) => {
                live::close(app, &id);
                Ok(())
            }
        };
        if let Err(e) = result {
            logging::log(&format!("Restore {} after span change: {e}", mon.name));
        }
    }
}

/// Deletes slice generations that no active span owns and Windows no longer shows.
/// Hold the operations lock, so no generation is mid-staging.
async fn cleanup_slices(app: &AppHandle) {
    let Ok(dir) = slices_dir(app) else { return };
    let mut keep: BTreeSet<String> = lock(&app.state::<AppState>()).data.span_assignments.values().filter_map(|s| s.generation.clone()).collect();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        keep.extend(desktop::current_wallpapers().iter().filter_map(|(_, path)| span::generation_of(path, &dir)));
        span::cleanup(&dir, &keep);
    })
    .await;
}

#[tauri::command]
async fn apply_span(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, span_id: String, item: Item, fit: Fit) -> CmdResult<()> {
    let item = authorize_in(&lock(&state).data, &item)?;
    let resolved = resolve_media(&app, &state.http, &item).await?;
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    // Membership and geometry come from the current layout, never from the webview.
    let monitors = monitors::list(&app)?;
    let group = monitors::detect_spans(&monitors).into_iter().find(|g| g.id == span_id).ok_or("Those displays can't be spanned any more. Re-detect displays and try again.")?;
    let members = members_of(&group, &monitors)?;
    cancel_optimizing(&app, members.iter().map(|m| m.id.as_str()).chain([group.id.as_str()]));
    let system = system_wallpapers(&members).await;
    let previous = lock(&state).data.clone();
    let generation = show_span(&app, &group, &members, &item, fit, resolved).await?;
    let restores = {
        let mut store = lock(&state);
        let applied_at = now_ms();
        let span = SpanAssignment {
            item: item.clone(),
            fit,
            applied_at,
            monitor_ids: group.monitor_ids.clone(),
            axis: group.axis,
            bounds: group.bounds,
            rects: members.iter().map(monitors::rect_of).collect(),
            generation,
            fallbacks: BTreeMap::new(),
            system_wallpapers: BTreeMap::new(),
            suspended: false,
        };
        let restores = config::take_span(&mut store.data, span, &system);
        let entry = RecentEntry { item, monitor_id: group.id.clone(), monitor_name: group.label.clone(), fit, applied_at, target_kind: Some(TargetKind::Span), target_id: Some(group.id.clone()) };
        config::record_recent(&mut store.data.recent, entry, config::RECENT_CAP);
        sync_media(&media, &store);
        match store.save() {
            Ok(()) => {
                drop_orphan_posters(&app, &store, &previous);
                Ok(restores)
            }
            Err(e) => {
                store.data = previous.clone();
                sync_media(&media, &store);
                Err(e)
            }
        }
    };
    let restores = match restores {
        Ok(restores) => restores,
        Err(e) => {
            rollback_members(&app, &previous, &members, &system).await;
            cleanup_slices(&app).await;
            return Err(e);
        }
    };
    apply_restores(&app, restores).await;
    cleanup_slices(&app).await;
    announce_applied(&app);
    enable_autostart_once(&app)
}

/// Puts back what `previous` showed on `members` after a span apply could not be saved.
async fn rollback_members(app: &AppHandle, previous: &config::Config, members: &[Monitor], system: &BTreeMap<String, String>) {
    let mut restores = Vec::new();
    let mut spans = BTreeSet::new();
    for m in members {
        if let Some(a) = previous.assignments.get(&m.id) {
            restores.push(Restore::Assignment(m.id.clone(), a.clone()));
        } else if let Some(span) = config::owning_span(&previous.span_assignments, &m.id) {
            spans.insert(span.to_owned());
        } else if let Some(path) = system.get(&m.id) {
            restores.push(Restore::System(m.id.clone(), path.clone()));
        } else {
            restores.push(Restore::Nothing(m.id.clone()));
        }
    }
    apply_restores(app, restores).await;
    let monitors = monitors::list(app).unwrap_or_default();
    for id in spans {
        if let Err(e) = reshow_span(app, &previous.span_assignments[&id], &monitors).await {
            logging::log(&format!("Roll back span {id}: {e}"));
        }
    }
}

/// Shows a stored span on the current layout. Returns its group and new slice generation.
async fn reshow_span(app: &AppHandle, span: &SpanAssignment, monitors: &[Monitor]) -> CmdResult<(SpanGroup, Option<String>)> {
    let id = config::span_id(&span.monitor_ids);
    let group = monitors::detect_spans(monitors).into_iter().find(|g| g.id == id).ok_or("The span's displays are disconnected or no longer compatible.")?;
    let members = members_of(&group, monitors)?;
    let resolved = resolve_media(app, &app.state::<AppState>().http, &span.item).await?;
    let generation = show_span(app, &group, &members, &span.item, span.fit, resolved).await?;
    Ok((group, generation))
}

#[tauri::command]
async fn split_span(app: AppHandle, media: State<'_, Media>, span_id: String) -> CmdResult<()> {
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    split_locked(&app, &media, &span_id).await
}

/// Dissolves a span: its live windows close together and members get their fallbacks back.
async fn split_locked(app: &AppHandle, media: &Media, span_id: &str) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let (members, restores) = {
        let mut store = lock(&state);
        let previous = store.data.clone();
        let members = store.data.span_assignments.get(span_id).ok_or("That span is no longer active.")?.monitor_ids.clone();
        let restores = config::dissolve_span(&mut store.data, span_id, None);
        sync_media(media, &store);
        if let Err(e) = store.save() {
            store.data = previous;
            sync_media(media, &store);
            return Err(e);
        }
        drop_orphan_posters(app, &store, &previous);
        (members, restores)
    };
    cancel_optimizing(app, [span_id]);
    for m in &members {
        live::close(app, m);
    }
    apply_restores(app, restores).await;
    cleanup_slices(app).await;
    let _ = app.emit("assignments-changed", ());
    let _ = app.emit(WALLPAPER_CHANGED, ());
    Ok(())
}

/// Re-checks every span against the layout: compatible spans are shown (or rebuilt when
/// their geometry shifted), the rest are suspended and kept. With `only_changed`, spans
/// already showing this geometry are left alone; `done` collects spans shown so far.
/// Returns whether every span is shown or suspended. Hold the operations lock.
async fn reconcile_spans(app: &AppHandle, monitors: &[Monitor], only_changed: bool, done: &mut BTreeSet<String>) -> bool {
    let state = app.state::<AppState>();
    let spans = lock(&state).data.span_assignments.clone();
    let groups = monitors::detect_spans(monitors);
    let mut settled = true;
    let mut changed = false;
    for (id, span) in spans {
        let rects: Option<Vec<Rect>> = groups.iter().find(|g| g.id == id).and_then(|g| members_of(g, monitors).ok()).map(|ms| ms.iter().map(monitors::rect_of).collect());
        match config::check_span(&span, rects.as_deref(), only_changed) {
            config::SpanCheck::Suspend => {
                if !span.suspended {
                    logging::log(&format!("Suspended span {id}: a display is disconnected or changed"));
                    cancel_optimizing(app, [id.as_str()]);
                    for m in &span.monitor_ids {
                        live::close(app, m);
                    }
                    // Restore connected members' fallbacks while keeping the span & fallback records for reconnection.
                    let fallbacks: Vec<Restore> = span
                        .monitor_ids
                        .iter()
                        .filter(|m| monitors.iter().any(|cur| &cur.id == *m))
                        .map(|m| {
                            if let Some(a) = span.fallbacks.get(m) {
                                Restore::Assignment(m.clone(), a.clone())
                            } else if let Some(path) = span.system_wallpapers.get(m) {
                                Restore::System(m.clone(), path.clone())
                            } else {
                                Restore::Nothing(m.clone())
                            }
                        })
                        .collect();
                    apply_restores(app, fallbacks).await;
                    if let Some(s) = lock(&state).data.span_assignments.get_mut(&id) {
                        s.suspended = true;
                    }
                    changed = true;
                }
                done.remove(&id);
                continue;
            }
            config::SpanCheck::Keep => continue,
            config::SpanCheck::Show if done.contains(&id) => continue,
            config::SpanCheck::Show => {}
        }
        let rects = rects.unwrap_or_default();
        match reshow_span(app, &span, monitors).await {
            Ok((group, generation)) => {
                if let Some(s) = lock(&state).data.span_assignments.get_mut(&id) {
                    (s.suspended, s.bounds, s.rects, s.monitor_ids, s.axis) = (false, group.bounds, rects, group.monitor_ids, group.axis);
                    if generation.is_some() {
                        s.generation = generation;
                    }
                }
                logging::log(&format!("Showing span {}", group.label));
                done.insert(id);
                changed = true;
            }
            Err(e) => {
                logging::log(&format!("Restore span {id}: {e}"));
                settled = false;
            }
        }
    }
    if changed {
        if let Err(e) = lock(&state).save() {
            logging::log(&format!("Save span state: {e}"));
        }
        cleanup_slices(app).await;
        let _ = app.emit("assignments-changed", ());
        let _ = app.emit(WALLPAPER_CHANGED, ());
    }
    settled
}

/// Hot-plug, rotation and rearrangement: re-checks spans whenever the layout changes.
async fn watch_topology(app: AppHandle) {
    let mut last: Option<Vec<(String, Rect)>> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if lock(&app.state::<AppState>()).data.span_assignments.is_empty() {
            last = None;
            continue;
        }
        let Ok(monitors) = monitors::list(&app) else { continue };
        let layout: Vec<(String, Rect)> = monitors.iter().map(|m| (m.id.clone(), monitors::rect_of(m))).collect();
        let changed = last.as_ref().is_some_and(|l| *l != layout);
        last = Some(layout);
        if changed {
            let registry = app.state::<live::LiveWindows>();
            let _operation = registry.operations.lock().await;
            reconcile_spans(&app, &monitors, true, &mut BTreeSet::new()).await;
        }
    }
}

fn migrate_assignments(store: &mut Store, monitors: &[Monitor]) -> bool {
    let mut assignments = store.data.assignments.clone();
    if !config::migrate_assignment_keys(&mut assignments, monitors) {
        return false;
    }
    std::mem::swap(&mut assignments, &mut store.data.assignments);
    if let Err(e) = store.save() {
        store.data.assignments = assignments;
        logging::log(&format!("Save migrated wallpaper assignments: {e}"));
        return false;
    }
    logging::log("Migrated legacy wallpaper assignments");
    true
}

async fn restore_wallpapers(app: &AppHandle) {
    let state = app.state::<AppState>();
    let registry = app.state::<live::LiveWindows>();
    let nothing_saved = {
        let store = lock(&state);
        store.data.assignments.is_empty() && store.data.span_assignments.is_empty()
    };
    if nothing_saved {
        return;
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut delay = Duration::from_millis(500);
    let mut restored = BTreeSet::new();
    let mut spans_shown = BTreeSet::new();
    let mut announced = 0;
    logging::log("Restoring saved wallpapers");
    loop {
        if !cfg!(windows) || desktop::desktop_ready() {
            match monitors::list(app) {
                Ok(monitors) => {
                    let _operation = registry.operations.lock().await;
                    let (migrated, assignments) = {
                        let mut store = lock(&state);
                        let migrated = migrate_assignments(&mut store, &monitors);
                        (migrated, store.data.assignments.clone())
                    };
                    if migrated {
                        let _ = app.emit("assignments-changed", ());
                    }
                    for monitor in &monitors {
                        if Instant::now() >= deadline {
                            break;
                        }
                        let Some(assignment) = assignments.get(&monitor.id) else { continue };
                        if restored.contains(&monitor.id) {
                            continue;
                        }
                        let result = async {
                            let budget = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(5));
                            let resolved = tokio::time::timeout(budget, resolve_media(app, &state.http, &assignment.item))
                                .await.map_err(|_| "Wallpaper resolution timed out".to_string())??;
                            apply_wallpaper(app, monitor, &assignment.item, assignment.fit, resolved).await
                        }.await;
                        match result {
                            Ok(()) => {
                                logging::log(&format!("Restored wallpaper on {}", monitor.name));
                                restored.insert(monitor.id.clone());
                            }
                            Err(e) => logging::log(&format!("Restore {}: {e}", monitor.name)),
                        }
                    }
                    if restored.len() > announced {
                        announced = restored.len();
                        let _ = app.emit(WALLPAPER_CHANGED, ());
                    }
                    let spans_settled = reconcile_spans(app, &monitors, false, &mut spans_shown).await;
                    if spans_settled && assignments.keys().all(|id| restored.contains(id)) {
                        return;
                    }
                }
                Err(e) => logging::log(&format!("Enumerate displays for wallpaper restore: {e}")),
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let store = lock(&state);
            for id in store.data.assignments.keys().filter(|id| !restored.contains(*id)) {
                logging::log(&format!("Wallpaper restore timed out for {id}"));
            }
            return;
        }
        tokio::time::sleep(delay.min(remaining)).await;
        delay = (delay * 2).min(Duration::from_secs(4));
    }
}

/// Set while a task is building the main window; taps arriving meanwhile are dropped.
static BUILDING_MAIN: AtomicBool = AtomicBool::new(false);

/// Closing the main window destroys it (freeing the whole WebView2 process of UI
/// memory); the tray and a second launch recreate it from `tauri.conf.json` on demand.
fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    let Some(cfg) = app.config().app.windows.first().cloned() else { return };
    // One builder at a time: rapid tray clicks or relaunches must not create duplicate "main" windows.
    if BUILDING_MAIN.swap(true, Ordering::AcqRel) {
        return;
    }
    // Off the event loop thread: building a window from it can deadlock on Windows.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // A build that finished while this task was queued already made the window.
        match app.get_webview_window("main") {
            Some(w) => {
                let _ = w.set_focus();
            }
            None => match WebviewWindowBuilder::from_config(&app, &cfg).and_then(|b| b.visible(true).build()) {
                Ok(w) => {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
                Err(e) => logging::log(&format!("recreate main window: {e}")),
            },
        }
        BUILDING_MAIN.store(false, Ordering::Release);
    });
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Open Parallax", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit (stops live wallpapers)", true, None::<&str>)?;
    let enabled = get_autostart(app.clone()).unwrap_or_else(|e| {
        logging::log(&format!("Read autostart state: {e}"));
        false
    });
    let autostart = CheckMenuItem::with_id(app, "autostart", "Start on login", true, enabled, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &autostart, &quit])?;
    app.manage(autostart);
    TrayIconBuilder::with_id("main")
        .tooltip("Parallax")
        .icon(app.default_window_icon().cloned().expect("bundle icon"))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "show" => show_main(app),
            "autostart" => {
                let result = get_autostart(app.clone()).and_then(|enabled| set_autostart(app.clone(), !enabled));
                if let Err(e) = result {
                    logging::log(&format!("Toggle start on login: {e}"));
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _| {
            if !args.iter().any(|arg| arg == "--autostart") {
                show_main(app);
            }
        }))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--autostart"])))
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            logging::init(app.path().app_log_dir()?);
            let cfg_path = app.path().app_config_dir()?.join("config.json");
            let mut store = Store::load(cfg_path);
            if !store.data.assignments.is_empty() {
                match monitors::list(app.handle()) {
                    Ok(monitors) => { migrate_assignments(&mut store, &monitors); }
                    Err(e) => logging::log(&format!("Enumerate displays at startup: {e}")),
                }
            }
            for item in store.data.items().filter(|i| i.kind != Kind::Scene && i.origin == "local") {
                let _ = app.asset_protocol_scope().allow_file(&item.src);
            }
            let media = Media::start()?;
            sync_media(&media, &store);
            app.manage(media);
            // Re-check every redirect hop against the host allowlist.
            let redirect = reqwest::redirect::Policy::custom(|attempt| {
                let ok = library::is_allowed_redirect(attempt.url());
                if ok && attempt.previous().len() < 5 { attempt.follow() } else { attempt.stop() }
            });
            let http = reqwest::Client::builder()
                .user_agent("Parallax/0.1 (https://github.com/Blianokoji/parallax; multi-monitor wallpaper engine)")
                .connect_timeout(std::time::Duration::from_secs(15))
                .redirect(redirect)
                .build()?;
            app.manage(AppState { store: Mutex::new(store), http, pixabay_searches: Mutex::default() });
            app.manage(live::LiveWindows::default());
            let proxy_handle = app.handle().clone();
            app.manage(proxy::Proxies::start(app.path().app_cache_dir()?.join("proxies"), move |job, event| on_proxy_event(&proxy_handle, job, event)));
            live::spawn_watcher(app.handle().clone());
            // Spawning ffmpeg/ffprobe for the first time must not happen under a lock others wait on.
            tauri::async_runtime::spawn_blocking(proxy::warm_tools);
            setup_tray(app.handle())?;
            if !std::env::args().any(|arg| arg == "--autostart") {
                show_main(app.handle());
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                restore_wallpapers(&handle).await;
                prune_proxies(&handle).await;
                watch_topology(handle).await;
            });
            let handle = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || backfill_posters(&handle));
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::Destroyed) {
                live::on_destroyed(window.app_handle(), window.label());
            }
        })
        .invoke_handler(tauri::generate_handler![get_monitors, search_wallhaven, search_online, get_pixabay_key, set_pixabay_key, get_local, import_files, remove_local, get_media_base, get_assignments, get_span_assignments, get_spans, get_recent, remove_recent, clear_recent, get_autostart, set_autostart, get_optimize_live_videos, set_optimize_live_videos, desktop_status, apply, apply_span, split_span, clear])
        .build(tauri::generate_context!())
        .expect("error while building Parallax")
        .run(|_app, event| {
            // The last window closing (code `None`) must not quit: live wallpapers and
            // the tray live on. Tray "Quit" calls `exit(0)`, which carries `Some(0)`.
            if let RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(origin: &str, kind: Kind, id: &str, src: &str) -> Item {
        Item { id: id.into(), kind, title: id.into(), thumb: src.into(), src: src.into(), width: 0, height: 0, origin: origin.into(), score: None }
    }

    fn temp_file(name: &str) -> String {
        let path = std::env::temp_dir().join(format!("parallax-authz-{}-{name}", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn rejects_forged_non_local_origin_with_filesystem_path() {
        let path = temp_file("forged.png");
        let data = config::Config::default();
        for origin in ["", "remote", "Local", "file", "wallhaven2"] {
            let err = authorize_in(&data, &item(origin, Kind::Image, "x", &path)).unwrap_err();
            assert_eq!(err, "Unsupported wallpaper source.", "origin {origin:?}");
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn builtin_allows_only_known_scenes() {
        let data = config::Config::default();
        let sc = authorize_in(&data, &item("builtin", Kind::Scene, "scene-aurora", "aurora")).unwrap();
        assert_eq!((sc.id.as_str(), sc.src.as_str(), sc.origin.as_str()), ("scene-aurora", "aurora", "builtin"));
        assert!(authorize_in(&data, &item("builtin", Kind::Scene, "scene-evil", "not-a-scene")).is_err());
        assert!(authorize_in(&data, &item("local", Kind::Scene, "evil", "C:/Windows/secret.txt")).is_err());
        assert!(authorize_in(&data, &item("builtin", Kind::Image, "x", "C:/Windows/x.png")).is_err());
        assert!(authorize_in(&data, &item("builtin", Kind::Video, "x", "C:/Windows/x.mp4")).is_err());
    }

    #[test]
    fn online_sources_require_expected_kind_allowed_host_and_safe_id() {
        let data = config::Config::default();
        let ok = item("wallhaven", Kind::Image, "wh-abc123", "https://w.wallhaven.cc/full/ab/x.jpg");
        assert!(authorize_in(&data, &ok).is_ok());
        assert!(authorize_in(&data, &item("wikimedia", Kind::Image, "wmc-1", "https://upload.wikimedia.org/a.jpg")).is_ok());
        assert!(authorize_in(&data, &item("cma", Kind::Image, "cma-1", "https://openaccess-cdn.clevelandart.org/a.jpg")).is_ok());
        assert!(authorize_in(&data, &item("pixabay", Kind::Video, "pxv-1", "https://cdn.pixabay.com/a.mp4")).is_ok());
        assert!(authorize_in(&data, &Item { kind: Kind::Video, ..ok.clone() }).is_err());
        assert!(authorize_in(&data, &Item { src: "C:/Windows/x.png".into(), ..ok.clone() }).is_err());
        assert!(authorize_in(&data, &Item { src: "https://evil.example/x.jpg".into(), ..ok.clone() }).is_err());
        assert!(authorize_in(&data, &Item { id: r"..\..\evil".into(), ..ok }).is_err());
    }

    #[test]
    fn local_must_match_stored_record_id_and_kind() {
        let path = temp_file("known.png");
        let mut stored = item("local", Kind::Image, "local-0", &path);
        stored.title = "Stored title".into();
        let data = config::Config { local: vec![stored], ..Default::default() };

        let forged = Item { title: "Forged title".into(), width: 9, ..item("local", Kind::Image, "local-0", "C:/Windows/secret.png") };
        let trusted = authorize_in(&data, &forged).unwrap();
        assert_eq!((trusted.id.as_str(), trusted.src.as_str(), trusted.title.as_str(), trusted.width), ("local-0", path.as_str(), "Stored title", 0));

        assert!(authorize_in(&data, &item("local", Kind::Image, "local-99", &path)).is_err());
        assert!(authorize_in(&data, &item("local", Kind::Video, "local-0", &path)).is_err());
        assert!(authorize_in(&data, &item("local", Kind::Image, "local-1", "C:/Windows/system.ini")).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn local_rejects_known_file_that_was_deleted() {
        let path = temp_file("gone.png");
        let data = config::Config { local: vec![item("local", Kind::Image, "local-0", &path)], ..Default::default() };
        std::fs::remove_file(&path).unwrap();
        assert!(authorize_in(&data, &item("local", Kind::Image, "local-0", &path)).unwrap_err().contains("moved or deleted"));
    }

    // ----- verifying an optimization job against fresh topology -----

    fn displays(second_y: i32) -> Vec<Monitor> {
        vec![monitors::describe(0, None, 0, 0, 1920, 1080, 1.0, true), monitors::describe(1, None, 1920, second_y, 1920, 1080, 1.0, false)]
    }

    fn video(id: &str) -> Item {
        item("local", Kind::Video, id, "C:/v/a.mp4")
    }

    fn clip(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("parallax-verify-{}-{name}", std::process::id()));
        std::fs::write(&path, b"original bytes").unwrap();
        path
    }

    fn single_job(src: &Path, w: u32, h: u32) -> proxy::Job {
        proxy::Job::new("Display 1@0,0", "local-1", src, proxy::TargetSpec::Single { width: w, height: h }, Fit::Cover).unwrap()
    }

    fn shown(item: Item, fit: Fit) -> Assignment {
        Assignment { item, fit, applied_at: 0 }
    }

    fn span_of(monitors: &[Monitor], item: Item) -> (SpanAssignment, SpanGroup) {
        let group = monitors::detect_spans(monitors).into_iter().next().expect("two side-by-side displays span");
        let rects: Vec<Rect> = group.monitor_ids.iter().map(|id| monitors::rect_of(monitors.iter().find(|m| &m.id == id).unwrap())).collect();
        let stored = SpanAssignment {
            item,
            fit: Fit::Cover,
            applied_at: 0,
            monitor_ids: group.monitor_ids.clone(),
            axis: group.axis,
            bounds: group.bounds,
            rects,
            generation: None,
            fallbacks: BTreeMap::new(),
            system_wallpapers: BTreeMap::new(),
            suspended: false,
        };
        (stored, group)
    }

    #[test]
    fn a_single_display_job_is_current_only_for_the_same_video_fit_size_and_file() {
        let src = clip("single.mp4");
        let monitors = displays(0);
        let job = single_job(&src, 1920, 1080);
        let a = shown(video("local-1"), Fit::Cover);
        let ids = verify_job(&job, true, Some(&a), None, &monitors).map(|t| t.ids());
        assert_eq!(ids, Some(vec!["Display 1@0,0".to_string()]));
        assert!(verify_job(&job, false, Some(&a), None, &monitors).is_none(), "optimization was turned off");
        assert!(verify_job(&job, true, None, None, &monitors).is_none(), "nothing is assigned any more");
        assert!(verify_job(&job, true, Some(&shown(video("local-2"), Fit::Cover)), None, &monitors).is_none(), "another video");
        assert!(verify_job(&job, true, Some(&shown(video("local-1"), Fit::Contain)), None, &monitors).is_none(), "another fit");
        assert!(verify_job(&job, true, Some(&shown(item("local", Kind::Scene, "local-1", "aurora"), Fit::Cover)), None, &monitors).is_none(), "not a video");
        let resized = vec![monitors::describe(0, None, 0, 0, 2560, 1440, 1.0, true)];
        assert!(verify_job(&job, true, Some(&a), None, &resized).is_none(), "a resized display");
        assert!(verify_job(&single_job(&src, 2560, 1440), true, Some(&a), None, &monitors).is_none(), "the job was made for another size");
        assert!(verify_job(&job, true, Some(&a), None, &[]).is_none(), "the display is gone");
        // The source fingerprint (path, size, mtime) is part of the check.
        std::fs::write(&src, b"replaced with something longer").unwrap();
        assert!(verify_job(&job, true, Some(&a), None, &monitors).is_none(), "the file changed under the job");
        std::fs::remove_file(&src).unwrap();
        assert!(verify_job(&job, true, Some(&a), None, &monitors).is_none(), "the file is gone");
    }

    #[test]
    fn a_span_job_needs_the_same_ordered_members_rects_union_item_fit_and_file() {
        let src = clip("span.mp4");
        let monitors = displays(0);
        let (stored, group) = span_of(&monitors, video("local-1"));
        let rects = stored.rects.clone();
        let make = |id: &str, rects: &[Rect], bounds: Rect| proxy::Job::new(id, "local-1", &src, proxy::TargetSpec::span(bounds, rects), Fit::Cover).unwrap();
        let job = make(&group.id, &rects, group.bounds);
        let ids = verify_job(&job, true, None, Some(&stored), &monitors).map(|t| t.ids());
        assert_eq!(ids, Some(group.monitor_ids.clone()));

        assert!(verify_job(&job, false, None, Some(&stored), &monitors).is_none());
        assert!(verify_job(&job, true, None, None, &monitors).is_none());
        let mut suspended = stored.clone();
        suspended.suspended = true;
        assert!(verify_job(&job, true, None, Some(&suspended), &monitors).is_none());
        let mut other_item = stored.clone();
        other_item.item = video("local-2");
        assert!(verify_job(&job, true, None, Some(&other_item), &monitors).is_none());
        let mut other_fit = stored.clone();
        other_fit.fit = Fit::Fill;
        assert!(verify_job(&job, true, None, Some(&other_fit), &monitors).is_none());
        // Member order matters.
        let mut reordered = stored.clone();
        reordered.monitor_ids.reverse();
        assert!(verify_job(&job, true, None, Some(&reordered), &monitors).is_none());
        // A member moved: the stored layout, the job's spec and the fresh layout all differ.
        let moved = displays(40);
        assert!(verify_job(&job, true, None, Some(&stored), &moved).is_none(), "fresh topology moved a member");
        let (restored, regroup) = span_of(&moved, video("local-1"));
        assert!(verify_job(&job, true, None, Some(&restored), &moved).is_none(), "the job predates the move");
        assert!(verify_job(&make(&regroup.id, &restored.rects, regroup.bounds), true, None, Some(&restored), &moved).is_some(), "but a job for the new layout is current");
        // The layout the job was made for is gone altogether.
        assert!(verify_job(&job, true, None, Some(&stored), &monitors[..1]).is_none());
        // The source file changed.
        std::fs::write(&src, b"a different, longer file").unwrap();
        assert!(verify_job(&job, true, None, Some(&stored), &monitors).is_none());
        let _ = std::fs::remove_file(src);
    }

    #[test]
    fn media_routes_follow_library_assignments_history_and_ignore_scenes() {
        let media = Media::start().unwrap();
        let mut s = Store::load(std::env::temp_dir().join("parallax-lib-nonexistent").join("config.json"));
        s.data.local.push(item("local", Kind::Video, "local-0", "C:/v/real.mp4"));
        s.data.assignments.insert("D1".into(), Assignment { item: item("local", Kind::Video, "local-7", "C:/v/assigned.mp4"), fit: Fit::Cover, applied_at: 0 });
        s.data.assignments.insert("D2".into(), Assignment { item: item("local", Kind::Scene, "evil-scene", "C:/Windows/secret.txt"), fit: Fit::Cover, applied_at: 0 });
        sync_media(&media, &s);
        assert_eq!(media.lookup("evil-scene"), None);
        assert_eq!(media.lookup("local-0"), Some(PathBuf::from("C:/v/real.mp4")));
        s.data.assignments.get_mut("D1").unwrap().item.thumb = "C:/cache/thumbs/p.jpg".into();
        s.data.local.clear();
        sync_media(&media, &s);
        assert_eq!(media.lookup("local-7"), Some(PathBuf::from("C:/v/assigned.mp4")));
        assert_eq!(media.lookup("thumb-local-7"), Some(PathBuf::from("C:/cache/thumbs/p.jpg")));
        assert_eq!(media.lookup("local-0"), None);
        s.data.assignments.clear();
        sync_media(&media, &s);
        assert_eq!(media.lookup("local-7"), None);
        assert_eq!(media.lookup("thumb-local-7"), None);
    }
}
