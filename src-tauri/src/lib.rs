mod config;
mod desktop;
mod library;
mod live;
mod logging;
mod monitors;
mod suggest;

use config::{Assignment, Fit, RecentEntry, Store};
use library::{Item, Kind, Page};
use monitors::Monitor;
use tauri_plugin_dialog::DialogExt;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

struct AppState {
    store: Mutex<Store>,
    http: reqwest::Client,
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
    let ratio = match_ratio.then(|| monitors::nearest_ratio(width, height).1);
    let url = library::wallhaven_url(&query, ratio, page);
    let resp = state
        .http
        .get(&url)
        .send()
        .await
        .map_err(|_| "Couldn't reach Wallhaven. Check your connection and try again.".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Wallhaven returned {}. Try again in a moment.", resp.status()));
    }
    let body = resp.text().await.map_err(|e| e.to_string())?;
    let mut page = library::parse_wallhaven(&body)?;
    page.items = with_scores(page.items, width, height);
    Ok(page)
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

fn now_ms() -> u64 {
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
fn remove_recent(app: AppHandle, state: State<'_, AppState>, applied_at: u64, item_id: String, monitor_id: String) -> CmdResult<()> {
    let mut store = lock(&state);
    let previous = store.data.recent.clone();
    store.data.recent.retain(|e| !(e.applied_at == applied_at && e.item.id == item_id && e.monitor_id == monitor_id));
    if let Err(e) = store.save() {
        store.data.recent = previous;
        return Err(e);
    }
    drop(store);
    let _ = app.emit("recent-changed", ());
    Ok(())
}

#[tauri::command]
fn clear_recent(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    let mut store = lock(&state);
    let previous = std::mem::take(&mut store.data.recent);
    if let Err(e) = store.save() {
        store.data.recent = previous;
        return Err(e);
    }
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

/// The webview is untrusted: every item is checked against its claimed
/// `(origin, kind)` before the engine touches it, and local files must match a
/// record already in the library, assignments or history. Returns the item to
/// use: for local files, the stored record rather than the caller's copy.
fn authorize_in(data: &config::Config, item: &Item) -> CmdResult<Item> {
    match item.origin.as_str() {
        "builtin" if item.kind == Kind::Scene => Ok(item.clone()),
        "builtin" => Err("Built-in wallpapers must be live scenes.".into()),
        "wallhaven" => {
            if item.kind != Kind::Image {
                return Err("Wallhaven wallpapers must be images.".into());
            }
            if !library::is_allowed_remote(&item.src) {
                return Err("Refusing to download from an unknown host.".into());
            }
            if !library::is_safe_id(&item.id) {
                return Err("Invalid wallpaper id.".into());
            }
            Ok(item.clone())
        }
        "local" => {
            let known = data
                .local
                .iter()
                .chain(data.assignments.values().map(|a| &a.item))
                .chain(data.recent.iter().map(|r| &r.item))
                .find(|i| i.origin == "local" && i.kind == item.kind && i.src == item.src)
                .ok_or("That file isn't in your library. Import it first.")?;
            if !Path::new(&known.src).is_file() {
                return Err(format!("“{}” was moved or deleted.", known.title));
            }
            Ok(known.clone())
        }
        _ => Err("Unsupported wallpaper source.".into()),
    }
}

fn authorize_item(state: &AppState, item: &Item) -> CmdResult<Item> {
    authorize_in(&lock(state).data, item)
}

async fn resolve_image(app: &AppHandle, http: &reqwest::Client, item: &Item) -> CmdResult<PathBuf> {
    match item.origin.as_str() {
        "local" => {
            let p = PathBuf::from(&item.src);
            return if p.is_file() { Ok(p) } else { Err(format!("“{}” was moved or deleted.", item.title)) };
        }
        "wallhaven" => {}
        _ => return Err("Unsupported wallpaper source.".into()),
    }
    if !library::is_allowed_remote(&item.src) {
        return Err("Refusing to download from an unknown host.".into());
    }
    if !library::is_safe_id(&item.id) {
        return Err("Invalid wallpaper id.".into());
    }
    let ext = Path::new(&item.src).extension().and_then(|e| e.to_str()).filter(|e| matches!(*e, "jpg" | "jpeg" | "png")).unwrap_or("jpg");
    let dir = app.path().app_cache_dir().map_err(|e| e.to_string())?.join("wallpapers");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("{}.{ext}", item.id));
    if file.is_file() {
        return Ok(file);
    }
    let resp = http.get(&item.src).send().await.map_err(|_| "Download failed. Check your connection and try again.".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Download failed ({}).", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    // A startup restore and an interactive apply can download the same image.
    static CACHE_WRITE: Mutex<()> = Mutex::new(());
    let _write = CACHE_WRITE.lock().unwrap_or_else(|p| p.into_inner());
    if file.is_file() {
        return Ok(file);
    }
    let tmp = file.with_extension("part");
    std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &file).map_err(|e| e.to_string())?;
    Ok(file)
}

fn find_monitor(app: &AppHandle, id: &str) -> CmdResult<Monitor> {
    monitors::list(app)?.into_iter().find(|m| m.id == id).ok_or_else(|| "That display is no longer connected.".into())
}

#[tauri::command]
async fn apply(app: AppHandle, state: State<'_, AppState>, monitor_id: String, item: Item, fit: Fit) -> CmdResult<()> {
    let item = authorize_item(&state, &item)?;
    let resolved_image = if item.kind == Kind::Image {
        Some(resolve_image(&app, &state.http, &item).await?)
    } else {
        None
    };
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let mon = find_monitor(&app, &monitor_id)?;
    apply_wallpaper(&app, &mon, &item, fit, resolved_image).await?;
    let mut store = lock(&state);
    let applied_at = now_ms();
    store.data.assignments.insert(monitor_id.clone(), Assignment { item: item.clone(), fit, applied_at });
    config::record_recent(
        &mut store.data.recent,
        RecentEntry { item, monitor_id, monitor_name: mon.name.clone(), fit, applied_at },
        config::RECENT_CAP,
    );
    // Save the wallpaper before attempting optional OS login registration.
    store.save()?;
    let _ = app.emit("assignments-changed", ());
    let _ = app.emit("recent-changed", ());
    let _ = app.emit(WALLPAPER_CHANGED, ());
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

async fn apply_wallpaper(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit, image: Option<PathBuf>) -> CmdResult<()> {
    if let Some(path) = image {
        let rect = live::rect_of(mon);
        tauri::async_runtime::spawn_blocking(move || desktop::set_static_wallpaper(rect, &path)).await.map_err(|e| e.to_string())??;
        live::close(app, &mon.id);
        Ok(())
    } else {
        live::open(app, mon, item, fit).await
    }
}

#[tauri::command]
async fn clear(app: AppHandle, state: State<'_, AppState>, monitor_id: String) -> CmdResult<()> {
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    live::close(&app, &monitor_id);
    let mut store = lock(&state);
    store.data.assignments.remove(&monitor_id);
    store.save()?;
    drop(store);
    let _ = app.emit("assignments-changed", ());
    let _ = app.emit(WALLPAPER_CHANGED, ());
    Ok(())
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
                            let image = if assignment.item.kind == Kind::Image {
                                let budget = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(5));
                                Some(tokio::time::timeout(budget, resolve_image(app, &state.http, &assignment.item))
                                    .await.map_err(|_| "Image resolution timed out".to_string())??)
                            } else {
                                None
                            };
                            apply_wallpaper(app, monitor, &assignment.item, assignment.fit, image).await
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
            let recent = store.data.recent.iter().map(|r| &r.item);
            for item in store.data.local.iter().chain(assigned).chain(recent).filter(|i| i.origin == "local") {
                let _ = app.asset_protocol_scope().allow_file(&item.src);
            }
            // Re-check every redirect hop against the host allowlist.
            let redirect = reqwest::redirect::Policy::custom(|attempt| {
                let ok = attempt.url().scheme() == "https" && matches!(attempt.url().host_str(), Some("wallhaven.cc" | "w.wallhaven.cc"));
                if ok && attempt.previous().len() < 5 { attempt.follow() } else { attempt.stop() }
            });
            let http = reqwest::Client::builder()
                .user_agent("Parallax/0.1 (wallpaper engine)")
                .timeout(std::time::Duration::from_secs(30))
                .redirect(redirect)
                .build()?;
            app.manage(AppState { store: Mutex::new(store), http });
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
        .invoke_handler(tauri::generate_handler![get_monitors, search_wallhaven, get_local, import_files, remove_local, get_assignments, get_autostart, set_autostart, desktop_status, apply, clear, get_recent, remove_recent, clear_recent])
        .run(tauri::generate_context!())
        .expect("error while running Parallax");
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
    fn builtin_allows_only_scenes() {
        let data = config::Config::default();
        assert!(authorize_in(&data, &item("builtin", Kind::Scene, "scene-aurora", "aurora")).is_ok());
        assert!(authorize_in(&data, &item("builtin", Kind::Image, "x", "C:/Windows/x.png")).is_err());
        assert!(authorize_in(&data, &item("builtin", Kind::Video, "x", "C:/Windows/x.mp4")).is_err());
    }

    #[test]
    fn wallhaven_requires_image_allowed_host_and_safe_id() {
        let data = config::Config::default();
        let ok = item("wallhaven", Kind::Image, "wh-abc123", "https://w.wallhaven.cc/full/ab/x.jpg");
        assert!(authorize_in(&data, &ok).is_ok());
        assert!(authorize_in(&data, &Item { kind: Kind::Video, ..ok.clone() }).is_err());
        assert!(authorize_in(&data, &Item { src: "C:/Windows/x.png".into(), ..ok.clone() }).is_err());
        assert!(authorize_in(&data, &Item { src: "https://evil.example/x.jpg".into(), ..ok.clone() }).is_err());
        assert!(authorize_in(&data, &Item { id: r"..\..\evil".into(), ..ok }).is_err());
    }

    #[test]
    fn local_must_match_stored_record_and_kind() {
        let path = temp_file("known.png");
        let mut stored = item("local", Kind::Image, "local-0", &path);
        stored.title = "Stored title".into();
        let data = config::Config { local: vec![stored], ..Default::default() };

        let forged = Item { title: "Forged title".into(), width: 9, ..item("local", Kind::Image, "local-99", &path) };
        let trusted = authorize_in(&data, &forged).unwrap();
        assert_eq!((trusted.id.as_str(), trusted.title.as_str(), trusted.width), ("local-0", "Stored title", 0));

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
}
