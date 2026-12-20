//! Which displays can't show their wallpaper right now: covered by opaque windows, or the
//! session is locked. The decision logic is pure (and tested on every OS); only sampling
//! the desktop is Windows-specific.
//!
//! A wrong "covered" pauses a wallpaper someone can see; a wrong "uncovered" only wastes
//! cycles. Every filter and fallback below therefore errs towards "uncovered".
use super::{best_match, Rect};
use std::collections::{HashMap, HashSet};

/// The outer ring of a target ignored when testing coverage: absorbs 1 px frame rounding.
pub const INSET_PX: i32 = 2;
/// Consecutive inactive evaluations before a display pauses (absorbs Alt+Tab and peeks).
pub const PAUSE_AFTER: u32 = 2;

/// Window classes that are the desktop itself or shell chrome, never an occluder.
const EXCLUDED_CLASSES: [&str; 5] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "XamlExplorerHostIslandWindow"];

/// One top-level window as sampled from the OS. `rect` is in physical virtual-screen pixels.
#[derive(Debug, Clone)]
pub struct WindowSample {
    pub rect: Rect,
    pub visible: bool,
    pub minimized: bool,
    pub cloaked: bool,
    pub class_name: String,
    pub ex_transparent: bool,
    pub ex_toolwindow: bool,
    /// Not layered, or layered with a constant alpha of 255 and no colour key.
    pub opaque_layered: bool,
}

/// Whether `w` fully hides what is under its rectangle.
pub fn is_occluder(w: &WindowSample) -> bool {
    w.visible
        && !w.minimized
        && !w.cloaked
        && !w.ex_transparent
        && !w.ex_toolwindow
        && w.opaque_layered
        && !EXCLUDED_CLASSES.iter().any(|c| c.eq_ignore_ascii_case(&w.class_name))
}

/// Exact test that the union of `occluders` covers `target` shrunk by `inset_px` on every
/// side. Coordinate-compresses the clipped occluder edges and checks every grid cell, so it
/// handles one maximized window, snapped halves and windows spanning several displays, and a
/// gap of `2 * inset_px` or more anywhere inside the target leaves it uncovered.
pub fn is_rect_covered(target: Rect, occluders: &[Rect], inset_px: i32) -> bool {
    let inset = i64::from(inset_px.max(0));
    let (tx0, ty0) = (i64::from(target.x) + inset, i64::from(target.y) + inset);
    let (tx1, ty1) = (i64::from(target.x) + i64::from(target.width) - inset, i64::from(target.y) + i64::from(target.height) - inset);
    if tx1 <= tx0 || ty1 <= ty0 {
        return false;
    }
    let clipped: Vec<[i64; 4]> = occluders
        .iter()
        .filter_map(|o| {
            let c = [i64::from(o.x).max(tx0), i64::from(o.y).max(ty0), (i64::from(o.x) + i64::from(o.width)).min(tx1), (i64::from(o.y) + i64::from(o.height)).min(ty1)];
            (c[2] > c[0] && c[3] > c[1]).then_some(c)
        })
        .collect();
    if clipped.is_empty() {
        return false;
    }
    let axis = |lo: i64, hi: i64, pick: fn(&[i64; 4]) -> [i64; 2]| {
        let mut v: Vec<i64> = clipped.iter().flat_map(pick).chain([lo, hi]).collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let xs = axis(tx0, tx1, |c| [c[0], c[2]]);
    let ys = axis(ty0, ty1, |c| [c[1], c[3]]);
    xs.windows(2).all(|x| ys.windows(2).all(|y| clipped.iter().any(|c| c[0] <= x[0] && x[1] <= c[2] && c[1] <= y[0] && y[1] <= c[3])))
}

/// A display's full and work-area (minus taskbar) rectangles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorGeometry {
    pub monitor: Rect,
    pub work: Rect,
}

/// A display is covered when occluders hide its work area (maximized apps with a visible
/// taskbar) or its whole area (borderless fullscreen).
pub fn is_monitor_covered(m: &MonitorGeometry, occluders: &[Rect]) -> bool {
    is_rect_covered(m.work, occluders, INSET_PX) || is_rect_covered(m.monitor, occluders, INSET_PX)
}

/// Everything one evaluation needs from the OS.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub monitors: Vec<MonitorGeometry>,
    pub windows: Vec<WindowSample>,
    pub locked: bool,
}

impl Snapshot {
    /// Builds a snapshot from independently sampled parts. Geometry (`monitors`, `windows`)
    /// and the lock state are separate OS queries, so one failing must not poison the other:
    /// if either geometry query failed, nothing is known to be covered (every display stays
    /// active and every coverage streak resets) unless the session is positively locked.
    pub fn from_parts(monitors: Option<Vec<MonitorGeometry>>, windows: Option<Vec<WindowSample>>, locked: bool) -> Self {
        match (monitors, windows) {
            (Some(monitors), Some(windows)) => Snapshot { monitors, windows, locked },
            _ => Snapshot { monitors: Vec::new(), windows: Vec::new(), locked },
        }
    }

    /// For each target display rectangle: is it unable to show its wallpaper right now
    /// (session locked, or covered)? A target that matches no sampled monitor stays active.
    pub fn inactive_for(&self, targets: &[Rect]) -> Vec<bool> {
        let occluders: Vec<Rect> = self.windows.iter().filter(|w| is_occluder(w)).map(|w| w.rect).collect();
        let rects: Vec<Rect> = self.monitors.iter().map(|m| m.monitor).collect();
        targets
            .iter()
            .map(|t| self.locked || best_match(t, &rects).is_some_and(|i| is_monitor_covered(&self.monitors[i], &occluders)))
            .collect()
    }
}

/// Per-display hysteresis: pause after [`PAUSE_AFTER`] consecutive inactive evaluations,
/// resume on the first active one.
#[derive(Debug, Default)]
pub struct OcclusionTracker {
    streak: HashMap<String, u32>,
    paused: HashSet<String>,
}

impl OcclusionTracker {
    /// Feeds one evaluation for display `id`; returns whether it should be playing.
    pub fn observe(&mut self, id: &str, inactive: bool) -> bool {
        if !inactive {
            self.streak.remove(id);
            self.paused.remove(id);
            return true;
        }
        let streak = self.streak.entry(id.to_owned()).or_insert(0);
        *streak = streak.saturating_add(1);
        if *streak >= PAUSE_AFTER {
            self.paused.insert(id.to_owned());
        }
        !self.paused.contains(id)
    }

    /// Forgets displays that no longer have a live window.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.streak.retain(|id, _| keep(id));
        self.paused.retain(|id| keep(id));
    }
}

/// Samples the desktop; `None` when it can't (not Windows), in which case nothing is paused.
/// On Windows a failed geometry query yields a snapshot that treats every display as
/// uncovered (see [`Snapshot::from_parts`]) instead of leaving earlier verdicts in force.
pub fn sample() -> Option<Snapshot> {
    imp::sample()
}

#[cfg(windows)]
use self::native as imp;
#[cfg(not(windows))]
use self::fallback as imp;

#[cfg(not(windows))]
mod fallback {
    pub fn sample() -> Option<super::Snapshot> {
        None
    }
}

#[cfg(windows)]
mod native {
    use super::{MonitorGeometry, Rect, Snapshot, WindowSample};
    use std::ffi::c_void;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
    use windows::Win32::System::RemoteDesktop::{WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetLayeredWindowAttributes, GetWindowLongPtrW, IsIconic, IsWindowVisible, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, LWA_COLORKEY, WS_EX_LAYERED,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };

    /// Edges are subtracted as `i64`: `right - left` overflows `i32` for far-out rectangles.
    fn rect_of(r: RECT) -> Option<Rect> {
        let width = u32::try_from(i64::from(r.right) - i64::from(r.left)).ok().filter(|w| *w > 0)?;
        let height = u32::try_from(i64::from(r.bottom) - i64::from(r.top)).ok().filter(|h| *h > 0)?;
        Some(Rect { x: r.left, y: r.top, width, height })
    }

    unsafe extern "system" fn collect_monitor(hmonitor: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(hmonitor, &mut info).as_bool() {
            if let (Some(monitor), Some(work)) = (rect_of(info.rcMonitor), rect_of(info.rcWork)) {
                (*(out.0 as *mut Vec<MonitorGeometry>)).push(MonitorGeometry { monitor, work });
            }
        }
        BOOL(1)
    }

    #[cfg(test)]
    pub fn rect_of_for_test(r: RECT) -> Option<Rect> {
        rect_of(r)
    }

    fn monitors() -> Option<Vec<MonitorGeometry>> {
        let mut out: Vec<MonitorGeometry> = Vec::new();
        let ok = unsafe { EnumDisplayMonitors(None, None, Some(collect_monitor), LPARAM(&mut out as *mut Vec<MonitorGeometry> as isize)) };
        (ok.as_bool() && !out.is_empty()).then_some(out)
    }

    /// `None` skips the window: anything unreadable is left out as a non-occluder.
    fn sample_window(hwnd: HWND) -> Option<WindowSample> {
        unsafe {
            let visible = IsWindowVisible(hwnd).as_bool();
            let minimized = IsIconic(hwnd).as_bool();
            if !visible || minimized {
                return None;
            }
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4).ok()?;
            let mut frame = RECT::default();
            DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut c_void, std::mem::size_of::<RECT>() as u32).ok()?;
            let rect = rect_of(frame)?;
            let mut class = [0u16; 128];
            let len = GetClassNameW(hwnd, &mut class);
            let class_name = String::from_utf16_lossy(&class[..len.max(0) as usize]);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let opaque_layered = if ex & WS_EX_LAYERED.0 == 0 {
                true
            } else {
                let (mut key, mut alpha, mut flags) = (COLORREF(0), 0u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
                GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags)).is_ok() && flags.0 & LWA_COLORKEY.0 == 0 && flags.0 & LWA_ALPHA.0 != 0 && alpha == 255
            };
            Some(WindowSample {
                rect,
                visible,
                minimized,
                cloaked: cloaked != 0,
                class_name,
                ex_transparent: ex & WS_EX_TRANSPARENT.0 != 0,
                ex_toolwindow: ex & WS_EX_TOOLWINDOW.0 != 0,
                opaque_layered,
            })
        }
    }

    /// Our own live windows are `WS_CHILD` of the desktop layer, so `EnumWindows` (top-level
    /// only) never reports them.
    unsafe extern "system" fn collect_window(hwnd: HWND, out: LPARAM) -> BOOL {
        if let Some(sample) = sample_window(hwnd) {
            (*(out.0 as *mut Vec<WindowSample>)).push(sample);
        }
        BOOL(1)
    }

    fn windows() -> Option<Vec<WindowSample>> {
        let mut out: Vec<WindowSample> = Vec::new();
        unsafe { EnumWindows(Some(collect_window), LPARAM(&mut out as *mut Vec<WindowSample> as isize)) }.ok()?;
        Some(out)
    }

    /// Best effort: any failure reads as unlocked. `WTS_SESSIONSTATE_LOCK` in
    /// `WTSINFOEX_LEVEL1.SessionFlags` is only reliable on Windows 10 and later (older
    /// releases report the flag inverted), which is the minimum this app supports.
    fn session_locked() -> bool {
        unsafe {
            let mut buffer = windows::core::PWSTR::null();
            let mut bytes = 0u32;
            if WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buffer, &mut bytes).is_err() {
                return false;
            }
            let locked = !buffer.is_null() && bytes as usize >= std::mem::size_of::<WTSINFOEXW>() && {
                let info = &*(buffer.0 as *const WTSINFOEXW);
                // Level 1 is the only level defined.
                info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
            };
            WTSFreeMemory(buffer.0 as *mut c_void);
            locked
        }
    }

    pub fn sample() -> Option<Snapshot> {
        // Each query is independent: a failed geometry query still reports a positive lock.
        let locked = session_locked();
        Some(Snapshot::from_parts(monitors(), windows(), locked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn r(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect { x, y, width, height }
    }

    fn win(rect: Rect) -> WindowSample {
        WindowSample { rect, visible: true, minimized: false, cloaked: false, class_name: "Chrome_WidgetWin_1".into(), ex_transparent: false, ex_toolwindow: false, opaque_layered: true }
    }

    // Two 1920x1080 displays side by side, each with a 40 px taskbar.
    fn two_monitors() -> Vec<MonitorGeometry> {
        vec![
            MonitorGeometry { monitor: r(0, 0, 1920, 1080), work: r(0, 0, 1920, 1040) },
            MonitorGeometry { monitor: r(1920, 0, 1920, 1080), work: r(1920, 0, 1920, 1040) },
        ]
    }

    fn snapshot(windows: Vec<WindowSample>) -> Snapshot {
        Snapshot { monitors: two_monitors(), windows, locked: false }
    }

    const BOTH: [Rect; 2] = [r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)];

    #[test]
    fn maximized_window_covers_only_its_monitor() {
        // DWM frame bounds of a maximized window sit a pixel inside the work area.
        let s = snapshot(vec![win(r(0, 0, 1920, 1040))]);
        assert_eq!(s.inactive_for(&BOTH), [true, false]);
    }

    #[test]
    fn fullscreen_window_covers_the_whole_monitor() {
        let s = snapshot(vec![win(r(1920, 0, 1920, 1080))]);
        assert_eq!(s.inactive_for(&BOTH), [false, true]);
    }

    #[test]
    fn two_snapped_halves_cover_the_work_area() {
        let s = snapshot(vec![win(r(0, 0, 960, 1040)), win(r(960, 0, 960, 1040))]);
        assert_eq!(s.inactive_for(&BOTH), [true, false]);
    }

    #[test]
    fn a_two_pixel_gap_leaves_the_display_uncovered() {
        let s = snapshot(vec![win(r(0, 0, 959, 1040)), win(r(961, 0, 959, 1040))]);
        assert_eq!(s.inactive_for(&BOTH), [false, false]);
        // The tolerance only forgives the outer border; a 1 px seam inside is still wallpaper.
        let seam = snapshot(vec![win(r(0, 0, 960, 1040)), win(r(961, 0, 959, 1040))]);
        assert_eq!(seam.inactive_for(&BOTH), [false, false]);
    }

    #[test]
    fn border_rounding_within_the_inset_still_counts_as_covered() {
        let s = snapshot(vec![win(r(1, 1, 1918, 1038))]);
        assert_eq!(s.inactive_for(&BOTH), [true, false]);
        let short = snapshot(vec![win(r(0, 0, 1920, 1030))]);
        assert_eq!(short.inactive_for(&BOTH), [false, false]);
    }

    #[test]
    fn window_spanning_two_monitors_covers_both() {
        let s = snapshot(vec![win(r(0, 0, 3840, 1080))]);
        assert_eq!(s.inactive_for(&BOTH), [true, true]);
        // A window spanning only part of each leaves them both visible.
        let partial = snapshot(vec![win(r(500, 0, 2840, 1080))]);
        assert_eq!(partial.inactive_for(&BOTH), [false, false]);
    }

    #[test]
    fn windows_that_do_not_hide_anything_are_ignored() {
        let full = r(0, 0, 1920, 1080);
        let mut ignored = Vec::new();
        for mutate in [
            (|w: &mut WindowSample| w.visible = false) as fn(&mut WindowSample),
            |w| w.minimized = true,
            |w| w.cloaked = true,
            |w| w.ex_transparent = true,
            |w| w.ex_toolwindow = true,
            |w| w.opaque_layered = false,
            |w| w.class_name = "Progman".into(),
            |w| w.class_name = "workerw".into(),
            |w| w.class_name = "Shell_TrayWnd".into(),
            |w| w.class_name = "Shell_SecondaryTrayWnd".into(),
            |w| w.class_name = "XamlExplorerHostIslandWindow".into(),
        ] {
            let mut w = win(full);
            mutate(&mut w);
            assert!(!is_occluder(&w));
            ignored.push(w);
        }
        assert_eq!(snapshot(ignored).inactive_for(&BOTH), [false, false]);
        // UWP frames are ordinary occluders.
        let mut uwp = win(full);
        uwp.class_name = "ApplicationFrameWindow".into();
        assert!(is_occluder(&uwp));
        assert_eq!(snapshot(vec![uwp]).inactive_for(&BOTH), [true, false]);
    }

    #[test]
    fn a_locked_session_pauses_every_display() {
        let mut s = snapshot(vec![]);
        assert_eq!(s.inactive_for(&BOTH), [false, false]);
        s.locked = true;
        assert_eq!(s.inactive_for(&BOTH), [true, true]);
        s.locked = false;
        assert_eq!(s.inactive_for(&BOTH), [false, false]);
    }

    #[test]
    fn unmatched_targets_stay_active() {
        let s = snapshot(vec![win(r(0, 0, 3840, 1080))]);
        assert_eq!(s.inactive_for(&[r(9000, 9000, 100, 100)]), [false]);
    }

    #[test]
    fn coverage_handles_degenerate_input() {
        assert!(!is_rect_covered(r(0, 0, 100, 100), &[], 2));
        assert!(!is_rect_covered(r(0, 0, 3, 3), &[r(0, 0, 3, 3)], 2));
        assert!(is_rect_covered(r(0, 0, 100, 100), &[r(-50, -50, 300, 300)], 0));
        // An L-shaped union with a hole in the middle is not a cover.
        let ring = [r(0, 0, 100, 40), r(0, 60, 100, 40), r(0, 0, 40, 100), r(60, 0, 40, 100)];
        assert!(!is_rect_covered(r(0, 0, 100, 100), &ring, 0));
        assert!(is_rect_covered(r(0, 0, 100, 100), &[ring[0], r(0, 40, 100, 20), ring[1]], 0));
    }

    #[test]
    fn negative_origin_monitors_work() {
        let mons = vec![MonitorGeometry { monitor: r(-1920, -200, 1920, 1080), work: r(-1920, -200, 1920, 1040) }];
        let s = Snapshot { monitors: mons, windows: vec![win(r(-1920, -200, 1920, 1040))], locked: false };
        assert_eq!(s.inactive_for(&[r(-1920, -200, 1920, 1080)]), [true]);
    }

    #[test]
    fn pauses_after_two_inactive_evaluations_and_resumes_at_once() {
        let mut t = OcclusionTracker::default();
        assert!(t.observe("A", true), "one covered tick stays active");
        assert!(!t.observe("A", true), "the second pauses");
        assert!(!t.observe("A", true));
        assert!(t.observe("A", false), "the first uncovered tick resumes");
        assert!(t.observe("A", true), "and the count starts over");
        // A blip between covered ticks resets the streak.
        assert!(t.observe("B", true));
        assert!(t.observe("B", false));
        assert!(t.observe("B", true));
    }

    #[test]
    fn displays_are_tracked_independently_and_forgotten() {
        let mut t = OcclusionTracker::default();
        t.observe("A", true);
        t.observe("B", false);
        assert!(!t.observe("A", true));
        assert!(t.observe("B", false));
        t.retain(|id| id == "B");
        assert!(t.observe("A", true), "A's history is gone");
    }

    #[test]
    fn session_lock_pauses_all_and_unlock_resumes_uncovered_only() {
        let covered = win(r(0, 0, 1920, 1040));
        let mut t = OcclusionTracker::default();
        let mut s = snapshot(vec![covered]);
        let run = |s: &Snapshot, t: &mut OcclusionTracker| -> Vec<bool> {
            ["A", "B"].iter().zip(s.inactive_for(&BOTH)).map(|(id, inactive)| t.observe(id, inactive)).collect()
        };
        assert_eq!(run(&s, &mut t), [true, true]);
        assert_eq!(run(&s, &mut t), [false, true], "A is covered, B is not");
        s.locked = true;
        run(&s, &mut t);
        assert_eq!(run(&s, &mut t), [false, false], "locked pauses all");
        s.locked = false;
        assert_eq!(run(&s, &mut t), [false, true], "unlock resumes the uncovered display immediately");
    }

    #[test]
    fn a_geometry_sampling_failure_resumes_paused_displays_but_respects_a_lock() {
        let covered = vec![win(r(0, 0, 1920, 1040))];
        let sampled = Snapshot::from_parts(Some(two_monitors()), Some(covered.clone()), false);
        let mut t = OcclusionTracker::default();
        let tick = |s: &Snapshot, t: &mut OcclusionTracker| -> Vec<bool> { ["A", "B"].iter().zip(s.inactive_for(&BOTH)).map(|(id, inactive)| t.observe(id, inactive)).collect() };
        tick(&sampled, &mut t);
        assert_eq!(tick(&sampled, &mut t), [false, true], "A paused by coverage");
        // A transient failure of either geometry query: nothing is known to be covered.
        for failed in [Snapshot::from_parts(None, Some(covered.clone()), false), Snapshot::from_parts(Some(two_monitors()), None, false), Snapshot::from_parts(None, None, false)] {
            assert_eq!(failed.inactive_for(&BOTH), [false, false]);
        }
        assert_eq!(tick(&Snapshot::from_parts(None, None, false), &mut t), [true, true], "the stuck-paused display resumes at once");
        // The coverage streak was cleared, so the display needs the full hysteresis again.
        assert_eq!(tick(&sampled, &mut t), [true, true]);
        assert_eq!(tick(&sampled, &mut t), [false, true]);
        // A positively locked session pauses everything even when geometry is unavailable.
        let locked = Snapshot::from_parts(None, None, true);
        assert_eq!(locked.inactive_for(&BOTH), [true, true]);
        tick(&locked, &mut t);
        assert_eq!(tick(&locked, &mut t), [false, false]);
        assert_eq!(tick(&Snapshot::from_parts(None, None, false), &mut t), [true, true], "and unlocking with a failing sampler resumes");
    }

    #[cfg(windows)]
    #[test]
    fn native_rects_are_widened_before_subtracting() {
        use windows::Win32::Foundation::RECT;
        let wide = native::rect_of_for_test(RECT { left: i32::MIN, top: -5, right: i32::MAX, bottom: 5 });
        assert_eq!(wide.map(|r| (r.x, r.width, r.height)), Some((i32::MIN, u32::MAX, 10)));
        assert!(native::rect_of_for_test(RECT { left: 5, top: 0, right: 5, bottom: 10 }).is_none());
    }

    /// Sampling the real desktop must not fail or report nonsense.
    #[cfg(windows)]
    #[test]
    fn samples_the_real_desktop() {
        let snap = sample().expect("desktop sample");
        assert!(!snap.monitors.is_empty());
        assert!(snap.monitors.iter().all(|m| m.monitor.width > 0 && m.work.width > 0));
        // Never fatal and never panics, whatever is open.
        let _ = snap.inactive_for(&snap.monitors.iter().map(|m| m.monitor).collect::<Vec<_>>());
    }
}
