mod config;
mod desktop;
mod library;
mod live;
mod logging;
mod monitors;
mod suggest;

use config::{Assignment, Fit, Store};
use library::{Item, Kind, Page};
use monitors::Monitor;
use tauri_plugin_dialog::DialogExt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, State, WindowEvent};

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

#[tauri::command]
fn desktop_status() -> bool {
    desktop::desktop_ready()
}

/// Local items must be ones the user imported (or already assigned); the
/// webview can't point the engine at arbitrary files.
fn check_known_local(state: &AppState, item: &Item) -> CmdResult<()> {
    if item.origin != "local" {
        return Ok(());
    }
    let store = lock(state);
    let known = store.data.local.iter().chain(store.data.assignments.values().map(|a| &a.item)).any(|i| i.src == item.src);
    if known { Ok(()) } else { Err("That file isn't in your library. Import it first.".into()) }
}

async fn resolve_image(app: &AppHandle, http: &reqwest::Client, item: &Item) -> CmdResult<PathBuf> {
    if item.origin != "wallhaven" {
        let p = PathBuf::from(&item.src);
        return if p.is_file() { Ok(p) } else { Err(format!("“{}” was moved or deleted.", item.title)) };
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
    check_known_local(&state, &item)?;
    let resolved_image = if item.kind == Kind::Image {
        Some(resolve_image(&app, &state.http, &item).await?)
    } else {
        None
    };
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let mon = find_monitor(&app, &monitor_id)?;
    match item.kind {
        Kind::Image => {
            let path = resolved_image.expect("resolved above");
            let rect = live::rect_of(&mon);
            tauri::async_runtime::spawn_blocking(move || desktop::set_static_wallpaper(rect, &path)).await.map_err(|e| e.to_string())??;
            live::close(&app, &monitor_id);
        }
        Kind::Video | Kind::Scene => live::open(&app, &mon, &item, fit).await?,
    }
    let mut store = lock(&state);
    store.data.assignments.insert(monitor_id, Assignment { item, fit });
    store.save()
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

async fn restore_live(app: &AppHandle) {
    let state = app.state::<AppState>();
    let registry = app.state::<live::LiveWindows>();
    let _operation = registry.operations.lock().await;
    let assignments = lock(&state).data.assignments.clone();
    let Ok(monitors) = monitors::list(app) else { return };
    for (id, a) in assignments {
        if a.item.kind == Kind::Image {
            continue; // static wallpapers persist in the OS
        }
        if let Some(mon) = monitors.iter().find(|m| m.id == id) {
            if let Err(e) = live::open(app, mon, &a.item, a.fit).await {
                logging::log(&format!("restore {id}: {e}"));
            }
        }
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
    let menu = Menu::with_items(app, &[&show, &quit])?;
    TrayIconBuilder::with_id("main")
        .tooltip("Parallax")
        .icon(app.default_window_icon().cloned().expect("bundle icon"))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "show" => show_main(app),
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
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_main(app)))
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            logging::init(app.path().app_log_dir()?);
            let cfg_path = app.path().app_config_dir()?.join("config.json");
            let store = Store::load(cfg_path);
            let assigned = store.data.assignments.values().map(|a| &a.item);
            for item in store.data.local.iter().chain(assigned).filter(|i| i.origin == "local") {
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
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move { restore_live(&handle).await });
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
        .invoke_handler(tauri::generate_handler![get_monitors, search_wallhaven, get_local, import_files, remove_local, get_assignments, desktop_status, apply, clear])
        .run(tauri::generate_context!())
        .expect("error while running Parallax");
}
