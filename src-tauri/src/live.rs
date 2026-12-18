//! Live wallpaper windows: one borderless webview per monitor, pinned behind icons.
use crate::config::Fit;
use crate::desktop::{self, Rect};
use crate::library::{is_safe_id, Item, Kind};
use crate::media::Media;
use crate::monitors::Monitor;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

/// monitor id -> window label. Each window gets a fresh label because
/// `destroy()` is asynchronous: reusing a label could race the old window.
#[derive(Default)]
pub struct LiveWindows {
    pub operations: tokio::sync::Mutex<()>,
    labels: Mutex<HashMap<String, String>>,
    seq: AtomicU64,
}

pub fn rect_of(m: &Monitor) -> Rect {
    Rect { x: m.x, y: m.y, width: m.width, height: m.height }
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

pub fn close(app: &AppHandle, monitor_id: &str) {
    let label = app.state::<LiveWindows>().labels.lock().unwrap_or_else(|p| p.into_inner()).remove(monitor_id);
    if let Some(w) = label.and_then(|l| app.get_webview_window(&l)) {
        let _ = w.destroy();
    }
}

pub fn on_destroyed(app: &AppHandle, label: &str) {
    if let Some(registry) = app.try_state::<LiveWindows>() {
        registry.labels.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, current| current != label);
    }
}

/// The caller holds the operations lock through the assignment update and passes a
/// record resolved from the store, never one supplied by the webview.
pub async fn open(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit) -> Result<(), String> {
    open_window(app, mon, item, fit, 0).await
}

async fn open_window(
    app: &AppHandle,
    mon: &Monitor,
    item: &Item,
    fit: Fit,
    #[cfg_attr(not(windows), allow(unused_variables))] attempt: u32,
) -> Result<(), String> {
    if item.kind == Kind::Video && !std::path::Path::new(&item.src).is_file() {
        return Err(format!("“{}” was moved or deleted.", item.title));
    }
    if item.kind == Kind::Video && !is_safe_id(&item.id) {
        return Err("Invalid wallpaper id.".into());
    }
    // `item` is a backend-owned record whose route the library sync already registered.
    let query = live_query(item, fit, &app.state::<Media>().base())?;
    let registry = app.state::<LiveWindows>();
    let label = format!("live-{}", registry.seq.fetch_add(1, Ordering::Relaxed));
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
    let monitor_id = mon.id.clone();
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
        if let Err(error) = pinned {
            let _ = tx.send(Err(format!("Couldn't place the live wallpaper behind desktop icons: {error}")));
            return;
        }

        let app = w.app_handle();
        let registry = app.state::<LiveWindows>();
        let mut labels = registry.labels.lock().unwrap_or_else(|p| p.into_inner());
        // A timed-out caller owns cleanup. Publish only if it still accepts the result.
        if tx.send(Ok(())).is_err() {
            return;
        }
        let old = labels.insert(monitor_id, w.label().to_owned());
        drop(labels);
        if let Some(old) = old.filter(|label| label != w.label()).and_then(|label| app.get_webview_window(&label)) {
            let _ = old.destroy();
        }
    });
    let pinned = match scheduled {
        Ok(()) => match tokio::time::timeout(Duration::from_secs(5), &mut rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Live wallpaper placement was cancelled.".into()),
            Err(_) => {
                rx.close();
                rx.try_recv().unwrap_or_else(|_| Err("Timed out placing the live wallpaper.".into()))
            }
        },
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = pinned {
        let _ = window.destroy();
        return Err(error);
    }

    #[cfg(windows)]
    watch_process(&window, mon.id.clone(), item.clone(), fit, attempt);
    Ok(())
}

#[cfg(windows)]
fn watch_process(window: &tauri::WebviewWindow, monitor_id: String, item: Item, fit: Fit, attempt: u32) {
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
                tauri::async_runtime::spawn(recover(
                    app.clone(), monitor_id.clone(), label.clone(), item.clone(), fit, effective_attempt,
                ));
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

#[cfg(windows)]
async fn recover(app: AppHandle, monitor_id: String, label: String, item: Item, fit: Fit, attempt: u32) {
    let registry = app.state::<LiveWindows>();
    for retry in attempt..MAX_RECOVERY_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(250 << retry)).await;
        let _operation = registry.operations.lock().await;
        let current = registry.labels.lock().unwrap_or_else(|p| p.into_inner()).get(&monitor_id) == Some(&label);
        if !current {
            return;
        }
        let result = match crate::find_monitor(&app, &monitor_id) {
            Ok(mon) => open_window(&app, &mon, &item, fit, retry + 1).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => return,
            Err(error) => crate::logging::log(&format!("{label} recovery attempt {} failed: {error}", retry + 1)),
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
}
