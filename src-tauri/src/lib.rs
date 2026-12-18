mod config;
mod desktop;
mod library;
mod live;
mod logging;
mod monitors;
mod suggest;

use config::{Assignment, Fit, Store};
use library::{Item, Kind, Page, Source};
use tokio::io::AsyncWriteExt;
use monitors::Monitor;
use tauri_plugin_dialog::DialogExt;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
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
async fn import_files(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Vec<Item>> {
    let picked = app
        .dialog()
        .file()
        .set_title("Import wallpapers")
        .add_filter("Images and videos", &["jpg", "jpeg", "png", "webp", "bmp", "gif", "mp4", "webm", "mov", "m4v"])
        .blocking_pick_files()
        .unwrap_or_default();
    let mut added = Vec::new();
    let mut store = lock(&state);
    let mut next = store.data.local.iter().filter_map(|i| i.id.strip_prefix("local-")?.parse::<u64>().ok()).max().map_or(0, |n| n + 1);
    for fp in picked {
        let Ok(path) = fp.into_path() else { continue };
        let Some(kind) = library::kind_for_path(&path) else { continue };
        let src = path.to_string_lossy().into_owned();
        if !path.is_file() || store.data.local.iter().any(|i| i.src == src) {
            continue;
        }
        let (width, height) = match kind {
            Kind::Image => imagesize::size(&path).map(|s| (s.width as u32, s.height as u32)).unwrap_or((0, 0)),
            _ => (0, 0),
        };
        let _ = app.asset_protocol_scope().allow_file(&path);
        let title = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Untitled").to_string();
        added.push(Item { id: format!("local-{next}"), kind, title, thumb: src.clone(), src, width, height, origin: "local".into(), score: None });
        next += 1;
    }
    store.data.local.extend(added.iter().cloned());
    store.save()?;
    Ok(added)
}

#[tauri::command]
fn remove_local(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let mut store = lock(&state);
    store.data.local.retain(|i| i.id != id);
    store.save()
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

/// Local items must be ones the user imported (or already assigned); the
/// webview can't point the engine at arbitrary files.
fn check_known_local(state: &AppState, item: &Item) -> CmdResult<()> {
    match (item.origin.as_str(), item.kind) {
        ("local", Kind::Image | Kind::Video) => {}
        ("builtin", Kind::Scene)
        | ("wallhaven" | "wikimedia" | "cma", Kind::Image)
        | ("pixabay", Kind::Video) => return Ok(()),
        _ => return Err("Invalid wallpaper source.".into()),
    }
    let store = lock(state);
    let known = store.data.local.iter().chain(store.data.assignments.values().map(|a| &a.item)).any(|i| i.src == item.src);
    if known { Ok(()) } else { Err("That file isn't in your library. Import it first.".into()) }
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
async fn apply(app: AppHandle, state: State<'_, AppState>, monitor_id: String, item: Item, fit: Fit) -> CmdResult<()> {
    check_known_local(&state, &item)?;
    let resolved = resolve_media(&app, &state.http, &item).await?;
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let mon = find_monitor(&app, &monitor_id)?;
    apply_wallpaper(&app, &mon, &item, fit, resolved).await?;
    let mut store = lock(&state);
    store.data.assignments.insert(monitor_id, Assignment { item, fit });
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
async fn clear(app: AppHandle, state: State<'_, AppState>, monitor_id: String) -> CmdResult<()> {
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    live::close(&app, &monitor_id);
    let mut store = lock(&state);
    store.data.assignments.remove(&monitor_id);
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

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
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
            for item in store.data.local.iter().chain(assigned).filter(|i| i.origin == "local") {
                let _ = app.asset_protocol_scope().allow_file(&item.src);
            }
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
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::Destroyed) {
                live::on_destroyed(window.app_handle(), window.label());
            }
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![get_monitors, search_wallhaven, search_online, get_pixabay_key, set_pixabay_key, get_local, import_files, remove_local, get_assignments, get_autostart, set_autostart, desktop_status, apply, clear])
        .run(tauri::generate_context!())
        .expect("error while running Parallax");
}
