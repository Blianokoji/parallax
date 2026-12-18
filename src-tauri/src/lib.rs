mod config;
mod desktop;
mod library;
mod live;
mod logging;
mod media;
mod monitors;
mod suggest;

use config::{Assignment, Fit, Store};
use library::{Item, Kind, Page, Source};
use media::Media;
use tokio::io::AsyncWriteExt;
use monitors::Monitor;
use tauri_plugin_dialog::DialogExt;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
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

#[tauri::command]
async fn search_wallhaven(state: State<'_, AppState>, query: String, width: u32, height: u32, match_ratio: bool, page: u32) -> CmdResult<Page> {
    search_online(state, Source::Wallhaven, query, width, height, match_ratio, page).await
}

#[tauri::command]
async fn search_online(state: State<'_, AppState>, source: Source, query: String, width: u32, height: u32, match_ratio: bool, page: u32) -> CmdResult<Page> {
    let key = if matches!(source, Source::Pixabay) {
        lock(&state).data.pixabay_api_key.clone()
    } else {
        None
    };
    let url = source.url(&query, (width, height), match_ratio, page, key.as_deref())?;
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
            let store = lock(&state);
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
    if !matches!(source, Source::Wallhaven) {
        results.items.retain(|item| library::is_allowed_remote(&item.src));
        if match_ratio && width > 0 && height > 0 {
            let ratio = f64::from(width) / f64::from(height);
            results.items.retain(|item| {
                if item.width == 0 || item.height == 0 {
                    return false;
                }
                let item_ratio = f64::from(item.width) / f64::from(item.height);
                (item_ratio / ratio).ln().abs() < 0.12
            });
        }
    }
    results.items = with_scores(results.items, width, height);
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
/// server may serve. Call after every change to the library or the assignments.
fn sync_media(media: &Media, store: &Store) {
    // Assigned items first so a library entry wins an id clash.
    media.sync(store.data.assignments.values().map(|a| &a.item).chain(store.data.local.iter()));
}

/// Deletes a generated poster once nothing in the library or assignments references that poster path.
fn drop_orphan_poster(app: &AppHandle, store: &Store, item: &Item) {
    if item.thumb == item.src {
        return;
    }
    let in_use = store.data.local.iter().chain(store.data.assignments.values().map(|a| &a.item)).any(|i| i.thumb == item.thumb);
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
        let data = &mut store.data;
        let assigned = data.assignments.values_mut().map(|a| &mut a.item);
        for it in data.local.iter_mut().chain(assigned).filter(|i| i.kind == Kind::Video && i.src == src) {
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

/// The record to act on for a webview-supplied item. Built-in scenes are resolved
/// from the static catalog, allowlisted online sources are validated by `(origin, kind)`
/// (and host-checked in `resolve_remote_media`), and everything else is looked up by
/// id among backend-owned local library/assignment records.
fn authoritative(store: &Store, item: &Item) -> CmdResult<Item> {
    match (item.origin.as_str(), item.kind) {
        ("builtin", Kind::Scene) => {
            let (slug, name) = builtin_scene(&item.src).ok_or("Unknown built-in scene.")?;
            return Ok(Item {
                id: format!("scene-{slug}"),
                kind: Kind::Scene,
                title: name.into(),
                thumb: slug.into(),
                src: slug.into(),
                width: 0,
                height: 0,
                origin: "builtin".into(),
                score: None,
            });
        }
        ("wallhaven" | "wikimedia" | "cma", Kind::Image) | ("pixabay", Kind::Video) => {
            return Ok(item.clone());
        }
        (_, Kind::Scene) => return Err("Invalid wallpaper source.".into()),
        _ => {}
    }
    let assigned = store.data.assignments.values().map(|a| &a.item);
    store
        .data
        .local
        .iter()
        .chain(assigned)
        .find(|i| i.id == item.id && i.origin == "local" && i.kind != Kind::Scene)
        .cloned()
        .ok_or_else(|| "That file isn't in your library. Import it first.".into())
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

fn find_monitor(app: &AppHandle, id: &str) -> CmdResult<Monitor> {
    monitors::list(app)?.into_iter().find(|m| m.id == id).ok_or_else(|| "That display is no longer connected.".into())
}

#[tauri::command]
async fn apply(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, monitor_id: String, item: Item, fit: Fit) -> CmdResult<()> {
    let item = authoritative(&lock(&state), &item)?;
    let resolved = resolve_media(&app, &state.http, &item).await?;
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let mon = find_monitor(&app, &monitor_id)?;
    apply_wallpaper(&app, &mon, &item, fit, resolved).await?;
    let mut store = lock(&state);
    if let Some(prev) = store.data.assignments.insert(monitor_id, Assignment { item, fit }) {
        drop_orphan_poster(&app, &store, &prev.item);
    }
    sync_media(&media, &store);
    // Save the wallpaper before attempting optional OS login registration.
    store.save()?;
    if !store.data.autostart_initialized {
        match change_autostart(&app, true) {
            Ok(()) => {
                store.data.autostart_initialized = true;
                let result = store.save();
                drop(store);
                logging::log("Enabled start on login on first wallpaper apply");
                sync_autostart_controls(&app);
                result?;
            }
            Err(e) => logging::log(&format!("Enable start on login: {e}")),
        }
    }
    Ok(())
}

async fn apply_wallpaper(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit, resolved: Option<PathBuf>) -> CmdResult<()> {
    match (item.kind, resolved) {
        (Kind::Image, Some(path)) => {
            let rect = live::rect_of(mon);
            tauri::async_runtime::spawn_blocking(move || desktop::set_static_wallpaper(rect, &path))
                .await.map_err(|e| e.to_string())??;
            live::close(app, &mon.id);
            Ok(())
        }
        (Kind::Video, Some(path)) => {
            let mut cached = item.clone();
            cached.src = path.to_string_lossy().into_owned();
            live::open(app, mon, &cached, fit).await
        }
        (_, None) => live::open(app, mon, item, fit).await,
        _ => Err("Invalid wallpaper media.".into()),
    }
}

#[tauri::command]
async fn clear(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, monitor_id: String) -> CmdResult<()> {
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    live::close(&app, &monitor_id);
    let mut store = lock(&state);
    let removed = store.data.assignments.remove(&monitor_id);
    if let Some(a) = removed {
        drop_orphan_poster(&app, &store, &a.item);
    }
    sync_media(&media, &store);
    store.save()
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
    if lock(&state).data.assignments.is_empty() {
        return;
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut delay = Duration::from_millis(500);
    let mut restored = BTreeSet::new();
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
                    if assignments.keys().all(|id| restored.contains(id)) {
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
            let assigned = store.data.assignments.values().map(|a| &a.item);
            for item in store.data.local.iter().chain(assigned).filter(|i| i.kind != Kind::Scene && i.origin == "local") {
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
            setup_tray(app.handle())?;
            if !std::env::args().any(|arg| arg == "--autostart") {
                show_main(app.handle());
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move { restore_wallpapers(&handle).await });
            let handle = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || backfill_posters(&handle));
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::Destroyed) {
                live::on_destroyed(window.app_handle(), window.label());
            }
        })
        .invoke_handler(tauri::generate_handler![get_monitors, search_wallhaven, search_online, get_pixabay_key, set_pixabay_key, get_local, import_files, remove_local, get_media_base, get_assignments, get_autostart, set_autostart, desktop_status, apply, clear])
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

    fn item(id: &str, kind: Kind, src: &str, origin: &str) -> Item {
        Item { id: id.into(), kind, title: "t".into(), thumb: src.into(), src: src.into(), width: 0, height: 0, origin: origin.into(), score: None }
    }

    fn store() -> Store {
        let mut s = Store::load(std::env::temp_dir().join("parallax-lib-nonexistent").join("config.json"));
        s.data.local.push(item("local-0", Kind::Video, "C:/v/real.mp4", "local"));
        s.data.assignments.insert("D1".into(), Assignment { item: item("local-7", Kind::Video, "C:/v/assigned.mp4", "local"), fit: Fit::Cover });
        s
    }

    #[test]
    fn known_items_resolve_to_the_stored_record() {
        let s = store();
        // The caller's path and thumb are ignored in favor of the backend's.
        let forged = item("local-0", Kind::Video, "C:/Windows/secret.mp4", "local");
        assert_eq!(authoritative(&s, &forged).unwrap().src, "C:/v/real.mp4");
        assert_eq!(authoritative(&s, &item("local-7", Kind::Video, "x", "local")).unwrap().src, "C:/v/assigned.mp4");
    }

    #[test]
    fn forged_videos_scenes_and_local_files_are_rejected() {
        let s = store();
        // Forged origin must not skip validation.
        for origin in ["wallhaven", "builtin", "anything"] {
            assert!(authoritative(&s, &item("local-9", Kind::Video, "C:/Windows/secret.mp4", origin)).is_err());
            // A known id with a forged origin still yields only the stored record.
            let known = authoritative(&s, &item("local-0", Kind::Video, "C:/Windows/secret.mp4", origin)).unwrap();
            assert_eq!((known.src.as_str(), known.origin.as_str()), ("C:/v/real.mp4", "local"));
        }
        // Forged scene with local origin or unknown scene id must be rejected.
        assert!(authoritative(&s, &item("evil", Kind::Scene, "C:/Windows/secret.txt", "local")).is_err());
        assert!(authoritative(&s, &item("scene-evil", Kind::Scene, "not-a-scene", "builtin")).is_err());
        // Unknown id with a known path is not enough, and a non-allowlisted image is a local file read.
        assert!(authoritative(&s, &item("local-9", Kind::Video, "C:/v/real.mp4", "local")).is_err());
        assert!(authoritative(&s, &item("x", Kind::Image, "C:/Windows/secret.png", "builtin")).is_err());
    }

    #[test]
    fn scenes_and_allowlisted_remote_items_pass_through() {
        let s = store();
        let sc = authoritative(&s, &item("scene-aurora", Kind::Scene, "aurora", "builtin")).unwrap();
        assert_eq!((sc.id.as_str(), sc.src.as_str(), sc.origin.as_str()), ("scene-aurora", "aurora", "builtin"));
        assert!(authoritative(&s, &item("abc123", Kind::Image, "https://w.wallhaven.cc/full/ab/x.jpg", "wallhaven")).is_ok());
        assert!(authoritative(&s, &item("wmc-1", Kind::Image, "https://upload.wikimedia.org/a.jpg", "wikimedia")).is_ok());
        assert!(authoritative(&s, &item("cma-1", Kind::Image, "https://openaccess-cdn.clevelandart.org/a.jpg", "cma")).is_ok());
        assert!(authoritative(&s, &item("pxv-1", Kind::Video, "https://cdn.pixabay.com/a.mp4", "pixabay")).is_ok());
    }

    #[test]
    fn media_routes_follow_library_and_assignments_and_ignore_scenes() {
        let media = Media::start().unwrap();
        let mut s = store();
        s.data.assignments.insert("D2".into(), Assignment { item: item("evil-scene", Kind::Scene, "C:/Windows/secret.txt", "local"), fit: Fit::Cover });
        sync_media(&media, &s);
        assert_eq!(media.lookup("evil-scene"), None);
        assert_eq!(media.lookup("local-0"), Some(PathBuf::from("C:/v/real.mp4")));
        // An assigned item stays routable (and keeps its poster) after leaving the library.
        s.data.assignments.get_mut("D1").unwrap().item.thumb = "C:/cache/thumbs/p.jpg".into();
        s.data.local.clear();
        sync_media(&media, &s);
        assert_eq!(media.lookup("local-7"), Some(PathBuf::from("C:/v/assigned.mp4")));
        assert_eq!(media.lookup("thumb-local-7"), Some(PathBuf::from("C:/cache/thumbs/p.jpg")));
        assert_eq!(media.lookup("local-0"), None);
        // Clearing the last assignment of an item no longer in the library drops both routes.
        s.data.assignments.clear();
        sync_media(&media, &s);
        assert_eq!(media.lookup("local-7"), None);
        assert_eq!(media.lookup("thumb-local-7"), None);
    }
}
