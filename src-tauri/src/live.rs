//! Live wallpaper windows: one borderless webview per monitor, pinned behind icons.
use crate::config::Fit;
use crate::desktop;
use crate::library::{is_safe_id, Item, Kind};
use crate::media::Media;
use crate::monitors::{rect_of, Monitor};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// One published live window: its label (fresh per window, because `destroy()` is
/// asynchronous and a reused label could race the old window) and session generation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    label: String,
    generation: u64,
}

/// monitor id -> live window. Span members share one session generation.
#[derive(Default)]
pub struct LiveWindows {
    pub operations: tokio::sync::Mutex<()>,
    labels: Mutex<HashMap<String, Entry>>,
    seq: AtomicU64,
    generation: AtomicU64,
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
pub fn live_query(item: &Item, fit: Fit, media_base: &str) -> Result<String, String> {
    match item.kind {
        Kind::Scene => Ok(format!("kind=scene&id={}&fit={}", encode_component(&item.src), fit.as_str())),
        Kind::Video => Ok(format!("kind=video&src={}&fit={}", encode_component(&format!("{media_base}/{}", item.id)), fit.as_str())),
        Kind::Image => Err("Images are applied as static wallpapers.".into()),
    }
}

/// Span parameters for one member window. All members share `epoch_ms` and `generation`.
pub fn span_query(place: SpanPlace, mon: &Monitor, epoch_ms: u64, generation: u64) -> String {
    format!(
        "&spanX={}&spanY={}&spanW={}&spanH={}&monW={}&monH={}&spanEpochMs={epoch_ms}&sessionGen={generation}",
        place.x, place.y, place.width, place.height, mon.width, mon.height
    )
}

pub fn close(app: &AppHandle, monitor_id: &str) {
    let entry = app.state::<LiveWindows>().labels.lock().unwrap_or_else(|p| p.into_inner()).remove(monitor_id);
    if let Some(w) = entry.and_then(|e| app.get_webview_window(&e.label)) {
        let _ = w.destroy();
    }
}

pub fn on_destroyed(app: &AppHandle, label: &str) {
    if let Some(registry) = app.try_state::<LiveWindows>() {
        registry.labels.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, current| current.label != label);
    }
}

/// Checks a backend-owned record and builds its base query; its media route is already
/// registered by the library sync.
fn checked_query(app: &AppHandle, item: &Item, fit: Fit) -> Result<String, String> {
    if item.kind == Kind::Video && !std::path::Path::new(&item.src).is_file() {
        return Err(format!("“{}” was moved or deleted.", item.title));
    }
    if item.kind == Kind::Video && !is_safe_id(&item.id) {
        return Err("Invalid wallpaper id.".into());
    }
    live_query(item, fit, &app.state::<Media>().base())
}

/// The caller holds the operations lock through the assignment update and passes a
/// record resolved from the store, never one supplied by the webview.
pub async fn open(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit) -> Result<(), String> {
    let query = checked_query(app, item, fit)?;
    let generation = app.state::<LiveWindows>().generation.fetch_add(1, Ordering::Relaxed) + 1;
    let window = stage(app, mon, &query).await?;
    publish(app, &mon.id, window, generation, query, 0);
    Ok(())
}

/// One cropped window per member, staged as a batch: if any member fails, every staged
/// window is destroyed and the members keep what they showed. Members share a clock epoch,
/// so scenes and videos stay in step across windows.
pub async fn open_span(app: &AppHandle, members: &[(Monitor, SpanPlace)], item: &Item, fit: Fit, epoch_ms: u64) -> Result<(), String> {
    let base = checked_query(app, item, fit)?;
    let generation = app.state::<LiveWindows>().generation.fetch_add(1, Ordering::Relaxed) + 1;
    let mut staged = Vec::with_capacity(members.len());
    for (mon, place) in members {
        let query = format!("{base}{}", span_query(*place, mon, epoch_ms, generation));
        match stage(app, mon, &query).await {
            Ok(window) => staged.push((mon.id.clone(), window, query)),
            Err(error) => {
                for (_, window, _) in staged {
                    let _ = window.destroy();
                }
                return Err(error);
            }
        }
    }
    for (monitor_id, window, query) in staged {
        publish(app, &monitor_id, window, generation, query, 0);
    }
    Ok(())
}

/// Builds a hidden window for `query` and pins it behind the icons on `mon`. Not yet
/// published: the caller publishes or destroys it.
async fn stage(app: &AppHandle, mon: &Monitor, query: &str) -> Result<WebviewWindow, String> {
    let label = format!("live-{}", app.state::<LiveWindows>().seq.fetch_add(1, Ordering::Relaxed));
    let window = WebviewWindowBuilder::new(app, &label, WebviewUrl::App(format!("live.html?{query}").into()))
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

/// Makes `window` the monitor's live window, destroying the one it replaces.
fn publish(
    app: &AppHandle,
    monitor_id: &str,
    window: WebviewWindow,
    generation: u64,
    #[cfg_attr(not(windows), allow(unused_variables))] query: String,
    #[cfg_attr(not(windows), allow(unused_variables))] attempt: u32,
) {
    let entry = Entry { label: window.label().to_owned(), generation };
    let old = app.state::<LiveWindows>().labels.lock().unwrap_or_else(|p| p.into_inner()).insert(monitor_id.to_owned(), entry);
    if let Some(old) = old.filter(|old| old.label != window.label()).and_then(|old| app.get_webview_window(&old.label)) {
        let _ = old.destroy();
    }
    #[cfg(windows)]
    watch_process(&window, monitor_id.to_owned(), generation, query, attempt);
}

#[cfg(windows)]
fn watch_process(window: &WebviewWindow, monitor_id: String, generation: u64, query: String, attempt: u32) {
    use crate::logging::log;
    use webview2_com::{Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PROCESS_FAILED_KIND, ProcessFailedEventHandler};

    let app = window.app_handle().clone();
    let label = window.label().to_owned();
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
                let current = Entry { label: label.clone(), generation };
                tauri::async_runtime::spawn(recover(app.clone(), monitor_id.clone(), current, query.clone(), effective_attempt));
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
            Ok(mon) => stage(&app, &mon, &query).await,
            Err(error) => Err(error),
        };
        match staged {
            Ok(window) => return publish(&app, &monitor_id, window, crashed.generation, query, retry + 1),
            Err(error) => crate::logging::log(&format!("{} recovery attempt {} failed: {error}", crashed.label, retry + 1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_js() {
        assert_eq!(encode_component(r"C:\v\a b.mp4"), "C%3A%5Cv%5Ca%20b.mp4");
    }

    #[test]
    fn video_query_points_at_loopback_server() {
        let item = Item { id: "local-3".into(), kind: Kind::Video, title: "t".into(), thumb: String::new(), src: "/v/a b.mp4".into(), width: 0, height: 0, origin: "local".into(), score: None };
        let q = live_query(&item, Fit::Contain, "http://127.0.0.1:5000/media/abc").unwrap();
        assert_eq!(q, "kind=video&src=http%3A%2F%2F127.0.0.1%3A5000%2Fmedia%2Fabc%2Flocal-3&fit=contain");
        assert!(!q.contains("asset"));
    }

    #[test]
    fn span_query_carries_member_place_and_shared_clock() {
        let mon = crate::monitors::describe(1, None, 1920, 0, 1920, 1080, 1.25, false);
        let place = SpanPlace { x: 1920, y: 0, width: 3840, height: 1080 };
        assert_eq!(span_query(place, &mon, 1_700_000_000_000, 7), "&spanX=1920&spanY=0&spanW=3840&spanH=1080&monW=1920&monH=1080&spanEpochMs=1700000000000&sessionGen=7");
    }
}
