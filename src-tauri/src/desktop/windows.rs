//! Windows: IDesktopWallpaper for static images, WorkerW re-parenting for live windows.
use super::{best_match, Rect};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::MapWindowPoints;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper, DWPOS_FILL};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetParent, GetWindowLongPtrW, IsWindow, SendMessageTimeoutW, SetParent, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE,
    SMTO_NORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW, WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    WS_THICKFRAME, WS_VISIBLE,
};

/// Balances a successful CoInitializeEx (S_OK or S_FALSE) on this thread.
struct ComGuard(bool);
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// canonicalize() returns verbatim paths the shell doesn't accept.
fn shell_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    }
}

pub fn monitor_device_paths() -> Vec<(String, Rect)> {
    unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let dw: windows::core::Result<IDesktopWallpaper> =
            CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL);
        dw.ok().and_then(|dw| monitor_devices(&dw).ok()).unwrap_or_default()
    }
}

fn monitor_devices(dw: &IDesktopWallpaper) -> Result<Vec<(String, Rect)>, String> {
    unsafe {
        let count = dw.GetMonitorDevicePathCount().map_err(|e| e.to_string())?;
        let mut displays = Vec::new();
        for i in 0..count {
            let Ok(id) = dw.GetMonitorDevicePathAt(i) else { continue };
            let path = id.to_string();
            CoTaskMemFree(Some(id.0 as _));
            let Ok(path) = path else { continue };
            let Ok(r) = dw.GetMonitorRECT(&HSTRING::from(path.as_str())) else { continue };
            if r.right > r.left && r.bottom > r.top {
                displays.push((path, Rect { x: r.left, y: r.top, width: (r.right - r.left) as u32, height: (r.bottom - r.top) as u32 }));
            }
        }
        Ok(displays)
    }
}

/// One COM session with the display list, for setting several monitors consistently.
struct Session {
    _com: ComGuard,
    dw: IDesktopWallpaper,
    displays: Vec<(String, Rect)>,
}

impl Session {
    fn open() -> Result<Self, String> {
        unsafe {
            // RPC_E_CHANGED_MODE (already MTA) still leaves COM usable; only balance our own init.
            let com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
            let dw: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL).map_err(|e| format!("IDesktopWallpaper unavailable: {e}"))?;
            let displays = monitor_devices(&dw)?;
            Ok(Self { _com: com, dw, displays })
        }
    }

    fn device(&self, rect: Rect) -> Result<&str, String> {
        let rects: Vec<_> = self.displays.iter().map(|(_, r)| *r).collect();
        let idx = best_match(&rect, &rects).ok_or("No matching display found for this screen.")?;
        Ok(&self.displays[idx].0)
    }

    fn current(&self, device: &str) -> Option<String> {
        unsafe {
            let p = self.dw.GetWallpaper(&HSTRING::from(device)).ok()?;
            let path = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as _));
            path
        }
    }

    fn set(&self, device: &str, path: &str) -> Result<(), String> {
        unsafe { self.dw.SetWallpaper(&HSTRING::from(device), &HSTRING::from(path)) }.map_err(|e| format!("Setting wallpaper failed: {e}"))
    }

    /// Position is system-wide: switch to Fill only when it is something else.
    fn ensure_fill(&self) -> Result<(), String> {
        unsafe {
            if self.dw.GetPosition().ok() != Some(DWPOS_FILL) {
                self.dw.SetPosition(DWPOS_FILL).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

fn shell_abs(path: &Path) -> Result<String, String> {
    Ok(shell_path(&std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?))
}

pub fn set_static_wallpaper(rect: Rect, path: &Path) -> Result<(), String> {
    let abs = shell_abs(path)?;
    let session = Session::open()?;
    session.set(session.device(rect)?, &abs)?;
    session.ensure_fill()
}

pub fn set_tiles(tiles: &[(Rect, PathBuf)]) -> Result<(), String> {
    let abs = tiles.iter().map(|(rect, path)| Ok((*rect, shell_abs(path)?))).collect::<Result<Vec<_>, String>>()?;
    let session = Session::open()?;
    let devices = abs.iter().map(|(rect, _)| session.device(*rect).map(str::to_owned)).collect::<Result<Vec<_>, String>>()?;
    let prior: Vec<Option<String>> = devices.iter().map(|d| session.current(d)).collect();
    for (i, (device, (_, path))) in devices.iter().zip(&abs).enumerate() {
        if let Err(error) = session.set(device, path).and_then(|()| session.ensure_fill()) {
            // Roll back the members already changed, newest first.
            for (device, prior) in devices[..=i].iter().zip(&prior).rev() {
                if let Some(prior) = prior.as_deref().filter(|p| !p.is_empty()) {
                    let _ = session.set(device, prior);
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

pub fn current_wallpapers() -> Vec<(Rect, String)> {
    let Ok(session) = Session::open() else { return Vec::new() };
    session.displays.iter().filter_map(|(device, rect)| Some((*rect, session.current(device).filter(|p| !p.is_empty())?))).collect()
}

unsafe extern "system" fn find_defview_host(top: HWND, out: LPARAM) -> BOOL {
    if FindWindowExW(Some(top), None, w!("SHELLDLL_DefView"), PCWSTR::null()).is_ok() {
        *(out.0 as *mut HWND) = top;
        return BOOL(0);
    }
    BOOL(1)
}

static WORKER_W: AtomicIsize = AtomicIsize::new(0);

fn find_worker(progman: HWND) -> Option<HWND> {
    unsafe {
        // Win11 24H2+: WorkerW is a child of Progman.
        if let Ok(worker) = FindWindowExW(Some(progman), None, w!("WorkerW"), PCWSTR::null()) {
            return Some(worker);
        }
        // Older layout: the top-level WorkerW follows the window hosting the icons.
        let mut host = HWND::default();
        let _ = EnumWindows(Some(find_defview_host), LPARAM(&mut host as *mut HWND as isize));
        if host.is_invalid() {
            return None;
        }
        FindWindowExW(None, Some(host), w!("WorkerW"), PCWSTR::null()).ok()
    }
}

/// Resolve the current Explorer layer. Only the main-thread pin may ask Explorer to create it.
fn desktop_layer(create: bool) -> Option<HWND> {
    unsafe {
        let Ok(progman) = FindWindowW(w!("Progman"), PCWSTR::null()) else {
            WORKER_W.store(0, Ordering::Relaxed);
            return None;
        };
        let cached = HWND(WORKER_W.load(Ordering::Relaxed) as _);
        if IsWindow(Some(cached)).as_bool() && GetParent(cached).ok() == Some(progman) {
            // A recycled HWND may belong to a different child of Progman.
            let mut class = [0; 16];
            let len = GetClassNameW(cached, &mut class);
            if &class[..len as usize] == w!("WorkerW").as_wide() {
                return Some(cached);
            }
        }

        // Recheck the legacy top-level z-order and discover any replacement layer.
        let existing = find_worker(progman);
        WORKER_W.store(0, Ordering::Relaxed);
        let worker = existing.or_else(|| {
            if !create {
                return None;
            }
            for (wp, lp) in [(0xD, 0x1), (0, 0)] {
                let _ = SendMessageTimeoutW(progman, 0x052C, WPARAM(wp), LPARAM(lp), SMTO_NORMAL, 1000, None);
                if let Some(worker) = find_worker(progman) {
                    return Some(worker);
                }
            }
            None
        });
        if let Some(worker) = worker {
            WORKER_W.store(worker.0 as isize, Ordering::Relaxed);
        }
        worker.or(Some(progman))
    }
}

pub fn is_pinned_valid(window: &tauri::WebviewWindow) -> bool {
    let layer = desktop_layer(false);
    let Ok(hwnd) = window.hwnd() else { return false };
    let hwnd = HWND(hwnd.0);
    unsafe {
        IsWindow(Some(hwnd)).as_bool()
            && GetParent(hwnd).ok().is_some_and(|parent| Some(parent) == layer)
    }
}

pub fn pin_behind_icons(window: &tauri::WebviewWindow, rect: Rect) -> Result<(), String> {
    let hwnd = HWND(window.hwnd().map_err(|e| e.to_string())?.0);
    let parent = desktop_layer(true).ok_or("Explorer's desktop window (Progman) was not found.")?;
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let style = (style & !(WS_POPUP.0 | WS_CAPTION.0 | WS_THICKFRAME.0)) | WS_CHILD.0 | WS_VISIBLE.0;
        SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ((ex & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) as isize);
        SetParent(hwnd, Some(parent)).map_err(|e| format!("SetParent failed: {e}"))?;
        // Screen (virtual-desktop) coordinates -> parent client coordinates.
        let mut pt = [POINT { x: rect.x, y: rect.y }];
        MapWindowPoints(None, Some(parent), &mut pt);
        // Keep below SHELLDLL_DefView when hosted directly in Progman (HWND_BOTTOM).
        SetWindowPos(hwnd, Some(HWND(1 as _)), pt[0].x, pt[0].y, rect.width as i32, rect.height as i32, SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED)
            .map_err(|e| format!("SetWindowPos failed: {e}"))?;
    }
    Ok(())
}

pub fn desktop_ready() -> bool {
    desktop_layer(false).is_some()
}


#[cfg(test)]
mod tests {
    use super::shell_path;
    use std::path::Path;

    #[test]
    fn strips_verbatim_prefixes() {
        assert_eq!(shell_path(Path::new(r"\\?\C:\w\a.jpg")), r"C:\w\a.jpg");
        assert_eq!(shell_path(Path::new(r"\\?\UNC\srv\share\a.jpg")), r"\\srv\share\a.jpg");
        assert_eq!(shell_path(Path::new(r"C:\a.jpg")), r"C:\a.jpg");
    }
}
