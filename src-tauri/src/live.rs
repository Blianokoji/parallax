//! Live wallpaper windows: one borderless webview per monitor, pinned behind icons.
use crate::config::Fit;
use crate::desktop::{self, Rect};
use crate::library::{Item, Kind};
use crate::monitors::Monitor;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

pub fn rect_of(m: &Monitor) -> Rect {
    Rect { x: m.x, y: m.y, width: m.width, height: m.height }
}

pub fn label_for(monitor_id: &str) -> String {
    let slug: String = monitor_id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    format!("live-{slug}")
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
    if let Some(w) = app.get_webview_window(&label_for(monitor_id)) {
        let _ = w.destroy();
    }
}

pub fn open(app: &AppHandle, mon: &Monitor, item: &Item, fit: Fit) -> Result<(), String> {
    if item.kind == Kind::Video && !std::path::Path::new(&item.src).is_file() {
        return Err(format!("“{}” was moved or deleted.", item.title));
    }
    let query = live_query(item, fit)?;
    close(app, &mon.id);
    let label = label_for(&mon.id);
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
    app.run_on_main_thread(move || {
        let _ = tx.send(desktop::pin_behind_icons(&w, rect));
    })
    .map_err(|e| e.to_string())?;
    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(Ok(())) => {
            let _ = window.show();
            Ok(())
        }
        Ok(Err(e)) => {
            let _ = window.destroy();
            Err(format!("Couldn't place the live wallpaper behind desktop icons: {e}"))
        }
        Err(_) => {
            let _ = window.destroy();
            Err("Timed out placing the live wallpaper.".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_safe() {
        assert_eq!(label_for(r"\\.\DISPLAY1@-1080,0"), "live-----DISPLAY1--1080-0");
    }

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
