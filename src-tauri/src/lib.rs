mod config;
mod desktop;
mod library;
mod live;
mod logging;
mod media;
mod monitors;
mod suggest;

use config::{Assignment, Fit, Store};
use library::{Item, Kind, Page};
use media::Media;
use monitors::Monitor;
use tauri_plugin_dialog::DialogExt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewWindowBuilder, WindowEvent};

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

/// Deletes a generated poster once nothing in the library or assignments references the item.
fn drop_orphan_poster(app: &AppHandle, store: &Store, item: &Item) {
    let in_use = store.data.local.iter().chain(store.data.assignments.values().map(|a| &a.item)).any(|i| i.id == item.id);
    // Only files inside our own cache dir are ours to delete.
    if let (false, Ok(dir)) = (in_use, thumb_dir(app)) {
        if item.thumb != item.src && Path::new(&item.thumb).starts_with(dir) {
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
fn desktop_status() -> bool {
    desktop::desktop_ready()
}

/// The record to act on for a webview-supplied item. Anything that reads a local file
/// (every video and image except Wallhaven downloads, whose host is allowlisted in
/// `resolve_image`) is looked up by id among the backend-owned library and assignments;
/// the caller's `src`, `thumb` and `origin` are never trusted. Scenes carry no path.
fn authoritative(store: &Store, item: &Item) -> CmdResult<Item> {
    if item.kind == Kind::Scene || (item.kind == Kind::Image && item.origin == "wallhaven") {
        return Ok(item.clone());
    }
    let assigned = store.data.assignments.values().map(|a| &a.item);
    store.data.local.iter().chain(assigned).find(|i| i.id == item.id && i.origin == "local").cloned().ok_or_else(|| "That file isn't in your library. Import it first.".into())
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
async fn apply(app: AppHandle, state: State<'_, AppState>, media: State<'_, Media>, monitor_id: String, item: Item, fit: Fit) -> CmdResult<()> {
    let item = authoritative(&lock(&state), &item)?;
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
    if let Some(prev) = store.data.assignments.insert(monitor_id, Assignment { item, fit }) {
        drop_orphan_poster(&app, &store, &prev.item);
    }
    sync_media(&media, &store);
    store.save()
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
            None => match WebviewWindowBuilder::from_config(&app, &cfg).and_then(|b| b.build()) {
                Ok(w) => {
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
            let media = Media::start()?;
            sync_media(&media, &store);
            app.manage(media);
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
            let handle = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || backfill_posters(&handle));
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::Destroyed) {
                live::on_destroyed(window.app_handle(), window.label());
            }
        })
        .invoke_handler(tauri::generate_handler![get_monitors, search_wallhaven, get_local, import_files, remove_local, get_media_base, get_assignments, desktop_status, apply, clear])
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
    fn forged_videos_and_local_files_are_rejected() {
        let s = store();
        // Forged origin must not skip validation (the old bypass).
        for origin in ["wallhaven", "builtin", "anything"] {
            assert!(authoritative(&s, &item("local-9", Kind::Video, "C:/Windows/secret.mp4", origin)).is_err());
            // A known id with a forged origin still yields only the stored record.
            let known = authoritative(&s, &item("local-0", Kind::Video, "C:/Windows/secret.mp4", origin)).unwrap();
            assert_eq!((known.src.as_str(), known.origin.as_str()), ("C:/v/real.mp4", "local"));
        }
        // Unknown id with a known path is not enough, and a non-wallhaven image is a local file read.
        assert!(authoritative(&s, &item("local-9", Kind::Video, "C:/v/real.mp4", "local")).is_err());
        assert!(authoritative(&s, &item("x", Kind::Image, "C:/Windows/secret.png", "builtin")).is_err());
    }

    #[test]
    fn scenes_and_wallhaven_images_pass_through() {
        let s = store();
        assert!(authoritative(&s, &item("scene-aurora", Kind::Scene, "aurora", "builtin")).is_ok());
        // Remote downloads are constrained later by the host allowlist in resolve_image.
        assert!(authoritative(&s, &item("abc123", Kind::Image, "https://w.wallhaven.cc/full/ab/x.jpg", "wallhaven")).is_ok());
    }

    #[test]
    fn media_routes_follow_library_and_assignments() {
        let media = Media::start().unwrap();
        let mut s = store();
        sync_media(&media, &s);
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
