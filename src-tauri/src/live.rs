//! Live wallpaper windows: one borderless webview per monitor, pinned behind icons.
use crate::config::Fit;
use crate::desktop::{self, Rect};
use crate::library::{Item, Kind};
use crate::monitors::Monitor;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

/// monitor id -> window label. Each window gets a fresh label because
/// `destroy()` is asynchronous: reusing a label could race the old window.
#[derive(Default)]
pub struct LiveWindows {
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

fn asset_url(path: &str) -> String {
    let enc = encode_component(path);
    if cfg!(any(windows, target_os = "android")) {
        format!("http://asset.localhost/{enc}")
    } else {
        format!("asset://localhost/{enc}")
    }
}

pub fn live_query(item: &Item, fit: Fit) -> Result<String, String> {
    match item.kind {
        Kind::Scene => Ok(format!("kind=scene&id={}&fit={}", encode_component(&item.src), fit.as_str())),
        Kind::Video => Ok(format!("kind=video&src={}&fit={}", encode_component(&asset_url(&item.src)), fit.as_str())),
        Kind::Image => Err("Images are applied as static wallpapers.".into()),
    }
}

pub fn close(app: &AppHandle, monitor_id: &str) {
    let label = app.state::<LiveWindows>().labels.lock().unwrap_or_else(|p| p.into_inner()).remove(monitor_id);
    if let Some(w) = label.and_then(|l| app.get_webview_window(&l)) {
        let _ = w.destroy();
    }
}

pub fn open(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit) -> Result<(), String> {
    if item.kind == Kind::Video && !std::path::Path::new(&item.src).is_file() {
        return Err(format!("“{}” was moved or deleted.", item.title));
    }
    let query = live_query(item, fit)?;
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
    let (tx, rx) = std::sync::mpsc::channel();
    let w = window.clone();
    let pinned = app
        .run_on_main_thread(move || {
            let _ = tx.send(desktop::pin_behind_icons(&w, rect));
        })
        .map_err(|e| e.to_string())
        .and_then(|()| match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(r) => r.map_err(|e| format!("Couldn't place the live wallpaper behind desktop icons: {e}")),
            Err(_) => Err("Timed out placing the live wallpaper.".into()),
        });
    if let Err(e) = pinned {
        let _ = window.destroy();
        return Err(e);
    }
    let _ = window.show();
    // Only now replace the previous wallpaper, so a failure leaves it running.
    close(app, &mon.id);
    registry.labels.lock().unwrap_or_else(|p| p.into_inner()).insert(mon.id.clone(), label);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_js() {
        assert_eq!(encode_component(r"C:\v\a b.mp4"), "C%3A%5Cv%5Ca%20b.mp4");
    }

    #[test]
    fn video_query_double_encodes_asset_url() {
        let item = Item { id: "l".into(), kind: Kind::Video, title: "t".into(), thumb: String::new(), src: "/v/a b.mp4".into(), width: 0, height: 0, origin: "local".into(), score: None };
        let q = live_query(&item, Fit::Contain).unwrap();
        assert!(q.starts_with("kind=video&src=") && q.ends_with("&fit=contain"));
        assert!(q.contains("%252Fv%252Fa%2520b.mp4"));
    }
}
