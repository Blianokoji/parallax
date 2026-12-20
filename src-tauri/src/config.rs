//! Persisted settings: per-monitor assignments and the local library.
use crate::desktop::Rect;
use crate::library::Item;
use crate::monitors::{Monitor, SpanAxis};
use std::io::Write;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    #[default]
    Cover,
    Contain,
    Fill,
}

impl Fit {
    pub fn as_str(self) -> &'static str {
        match self {
            Fit::Cover => "cover",
            Fit::Contain => "contain",
            Fit::Fill => "fill",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assignment {
    pub item: Item,
    #[serde(default)]
    pub fit: Fit,
    /// Unix milliseconds of the last successful apply; 0 for pre-0.1.2 configs.
    #[serde(default)]
    pub applied_at: u64,
}

/// One wallpaper across a span group's members. While it is active it owns every member:
/// no member has an individual assignment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpanAssignment {
    pub item: Item,
    #[serde(default)]
    pub fit: Fit,
    pub applied_at: u64,
    /// Members in physical order.
    pub monitor_ids: Vec<String>,
    pub axis: SpanAxis,
    /// Union bounds and member rects when last applied; a change means rebuild.
    pub bounds: Rect,
    pub rects: Vec<Rect>,
    /// Slice generation for a static span (`$APPCACHE/slices/<generation>`).
    #[serde(default)]
    pub generation: Option<String>,
    /// Individual assignments the span displaced, restored when it dissolves.
    #[serde(default)]
    pub fallbacks: BTreeMap<String, Assignment>,
    /// OS wallpaper paths of members that had no assignment, restored when it dissolves.
    #[serde(default)]
    pub system_wallpapers: BTreeMap<String, String>,
    /// A member is disconnected, rotated or no longer compatible: kept, not shown.
    #[serde(default)]
    pub suspended: bool,
}

/// What a member display gets back when a span dissolves.
#[derive(Debug, Clone)]
pub enum Restore {
    Assignment(String, Assignment),
    System(String, String),
    /// Nothing recorded: only its live window closes.
    Nothing(String),
}

impl Restore {
    pub fn monitor_id(&self) -> &str {
        match self {
            Self::Assignment(id, _) | Self::System(id, _) | Self::Nothing(id) => id,
        }
    }
}

/// The span (active or suspended) that owns `monitor_id`.
pub fn owning_span<'a>(spans: &'a BTreeMap<String, SpanAssignment>, monitor_id: &str) -> Option<&'a str> {
    spans.iter().find(|(_, s)| s.monitor_ids.iter().any(|m| m == monitor_id)).map(|(id, _)| id.as_str())
}

/// Removes span `id`. Members other than `except` get their fallback back as an individual
/// assignment (or their OS wallpaper); the caller applies the returned restores.
pub fn dissolve_span(data: &mut Config, id: &str, except: Option<&str>) -> Vec<Restore> {
    let Some(mut span) = data.span_assignments.remove(id) else { return Vec::new() };
    span.monitor_ids
        .iter()
        .filter(|m| Some(m.as_str()) != except)
        .map(|m| {
            if let Some(a) = span.fallbacks.remove(m) {
                data.assignments.insert(m.clone(), a.clone());
                Restore::Assignment(m.clone(), a)
            } else if let Some(path) = span.system_wallpapers.remove(m) {
                Restore::System(m.clone(), path)
            } else {
                Restore::Nothing(m.clone())
            }
        })
        .collect()
}

/// Installs `span` (whose fallbacks are empty) as the single owner of its members: their
/// individual assignments become its fallbacks, spans sharing a member dissolve (their
/// fallbacks carry over for shared members, the rest are restored), and members without
/// either record their current OS wallpaper from `system`. Returns restores for displaced
/// non-members.
pub fn take_span(data: &mut Config, mut span: SpanAssignment, system: &BTreeMap<String, String>) -> Vec<Restore> {
    let members: BTreeSet<String> = span.monitor_ids.iter().cloned().collect();
    let intersecting: Vec<String> = data.span_assignments.iter().filter(|(_, s)| s.monitor_ids.iter().any(|m| members.contains(m))).map(|(id, _)| id.clone()).collect();
    let mut restores = Vec::new();
    for id in intersecting {
        let mut old = data.span_assignments.remove(&id).expect("listed above");
        for m in &old.monitor_ids {
            if members.contains(m) {
                if let Some(a) = old.fallbacks.remove(m) {
                    span.fallbacks.insert(m.clone(), a);
                } else if let Some(path) = old.system_wallpapers.remove(m) {
                    span.system_wallpapers.insert(m.clone(), path);
                }
            }
        }
        data.span_assignments.insert(id.clone(), old);
        restores.extend(dissolve_span(data, &id, None).into_iter().filter(|r| !members.contains(r.monitor_id())));
    }
    for m in &span.monitor_ids {
        if let Some(a) = data.assignments.remove(m) {
            span.fallbacks.insert(m.clone(), a);
        } else if !span.fallbacks.contains_key(m) && !span.system_wallpapers.contains_key(m) {
            if let Some(path) = system.get(m) {
                span.system_wallpapers.insert(m.clone(), path.clone());
            }
        }
    }
    data.span_assignments.insert(span_id(&span.monitor_ids), span);
    restores
}

/// What a saved span needs on the current layout. `current` holds its members' rects
/// when the span is still detected there (same members, still compatible), else `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanCheck {
    /// A member is disconnected, rotated or incompatible: suspend and keep.
    Suspend,
    /// Show it: first time, after suspension, or rebuilt because the geometry shifted.
    Show,
    /// Already showing this geometry.
    Keep,
}

pub fn check_span(span: &SpanAssignment, current: Option<&[Rect]>, only_changed: bool) -> SpanCheck {
    match current {
        None => SpanCheck::Suspend,
        Some(rects) if only_changed && !span.suspended && span.rects == rects => SpanCheck::Keep,
        Some(_) => SpanCheck::Show,
    }
}

/// `span:<sorted member ids>`, as `monitors::detect_spans` names groups.
pub fn span_id(monitor_ids: &[String]) -> String {
    let mut sorted: Vec<&str> = monitor_ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    format!("span:{}", sorted.join("|"))
}

/// Most recent wallpapers kept in history.
pub const RECENT_CAP: usize = 50;

/// One logged apply, newest first in `Config::recent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentEntry {
    pub item: Item,
    pub monitor_id: String,
    pub monitor_name: String,
    #[serde(default)]
    pub fit: Fit,
    pub applied_at: u64,
    /// `None` for entries logged before spans existed: a single display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<TargetKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Monitor,
    Span,
}

impl RecentEntry {
    fn key(&self) -> (&str, &str) {
        let item = if self.item.id.is_empty() { &self.item.src } else { &self.item.id };
        (item, &self.monitor_id)
    }
}

/// Log an apply: strip the transient score, drop any older entry for the same
/// item on the same display, put the new one first, and keep at most `cap`.
pub fn record_recent(recent: &mut Vec<RecentEntry>, mut entry: RecentEntry, cap: usize) {
    entry.item.score = None;
    recent.retain(|e| e.key() != entry.key());
    recent.insert(0, entry);
    recent.truncate(cap);
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default)]
    pub autostart_initialized: bool,
    #[serde(default)]
    pub pixabay_api_key: Option<String>,
    #[serde(default)]
    pub assignments: BTreeMap<String, Assignment>,
    /// span id -> wallpaper spanning those displays.
    #[serde(default)]
    pub span_assignments: BTreeMap<String, SpanAssignment>,
    #[serde(default)]
    pub local: Vec<Item>,
    #[serde(default)]
    pub recent: Vec<RecentEntry>,
    /// Never decreases: a removed item's id (and so its cacheable media URL) is not reused.
    #[serde(default)]
    pub next_local_id: u64,
    /// Re-encode live videos once per display into light proxies (see `proxy.rs`).
    #[serde(default = "default_true")]
    pub optimize_live_videos: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            autostart_initialized: false,
            pixabay_api_key: None,
            assignments: BTreeMap::new(),
            span_assignments: BTreeMap::new(),
            local: Vec::new(),
            recent: Vec::new(),
            next_local_id: 0,
            optimize_live_videos: true,
        }
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("autostart_initialized", &self.autostart_initialized)
            .field("pixabay_api_key", &self.pixabay_api_key.as_ref().map(|_| "<redacted>"))
            .field("assignments", &self.assignments)
            .field("span_assignments", &self.span_assignments)
            .field("local", &self.local)
            .field("recent", &self.recent)
            .field("next_local_id", &self.next_local_id)
            .field("optimize_live_videos", &self.optimize_live_videos)
            .finish()
    }
}

impl Config {
    /// Every item the backend holds a record of: history, then assignments (individual,
    /// spanned and span fallbacks), then the library. Local files, posters and media routes
    /// are authorized only from these.
    pub fn items(&self) -> impl Iterator<Item = &Item> {
        let spans = self.span_assignments.values().flat_map(|s| std::iter::once(&s.item).chain(s.fallbacks.values().map(|a| &a.item)));
        self.recent.iter().map(|r| &r.item).chain(self.assignments.values().map(|a| &a.item)).chain(spans).chain(self.local.iter())
    }

    pub fn items_mut(&mut self) -> impl Iterator<Item = &mut Item> {
        let spans = self.span_assignments.values_mut().flat_map(|s| std::iter::once(&mut s.item).chain(s.fallbacks.values_mut().map(|a| &mut a.item)));
        self.recent.iter_mut().map(|r| &mut r.item).chain(self.assignments.values_mut().map(|a| &mut a.item)).chain(spans).chain(self.local.iter_mut())
    }
}

/// Keep an existing stable assignment when multiple keys describe one display.
pub fn migrate_assignment_keys(assignments: &mut BTreeMap<String, Assignment>, monitors: &[Monitor]) -> bool {
    let mut changed = false;
    for monitor in monitors {
        if assignments.contains_key(&monitor.id) {
            continue;
        }
        let positioned = format!("{}@{},{}", monitor.name, monitor.x, monitor.y);
        let legacy = assignments.remove(&positioned).or_else(|| {
            let unique = monitors.iter().filter(|m| m.name == monitor.name).count() == 1;
            unique.then(|| assignments.remove(&monitor.name)).flatten()
        });
        if let Some(assignment) = legacy {
            assignments.insert(monitor.id.clone(), assignment);
            changed = true;
        }
    }
    changed
}

pub struct Store {
    path: PathBuf,
    pub data: Config,
}

impl Store {
    /// Missing file → defaults. Unparseable file → moved to `config.json.bak`
    /// (never silently overwritten) and defaults are used.
    pub fn load(path: PathBuf) -> Self {
        let data = match std::fs::read_to_string(&path) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                eprintln!("config unreadable ({e}); backing up to config.json.bak");
                let _ = std::fs::rename(&path, path.with_extension("json.bak"));
                Config::default()
            }),
            Err(_) => Config::default(),
        };
        Self { path, data }
    }

    /// Hands out the next `local-<n>` number. Ids still held by a library entry or an
    /// assignment, and every id handed out before, are skipped.
    pub fn take_local_id(&mut self) -> u64 {
        let used = self.data.items().filter_map(|i| i.id.strip_prefix("local-")?.parse::<u64>().ok()).max().map_or(0, |n| n + 1);
        let id = used.max(self.data.next_local_id);
        self.data.next_local_id = id + 1;
        id
    }

    pub fn save(&self) -> Result<(), String> {
        write_atomic(&self.path, &serde_json::to_vec_pretty(&self.data).map_err(|e| e.to_string())?)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Kind;

    fn entry(id: &str, monitor: &str, at: u64) -> RecentEntry {
        RecentEntry {
            item: Item { id: id.into(), kind: Kind::Image, title: id.into(), thumb: id.into(), src: id.into(), width: 1920, height: 1080, origin: "wallhaven".into(), score: Some(0.9) },
            monitor_id: monitor.into(),
            monitor_name: "Display 1".into(),
            fit: Fit::Cover,
            applied_at: at,
            target_kind: None,
            target_id: None,
        }
    }

    fn wall(id: &str) -> Item {
        Item { id: id.into(), kind: Kind::Image, title: id.into(), thumb: id.into(), src: format!("https://w.wallhaven.cc/{id}.jpg"), width: 3840, height: 1080, origin: "wallhaven".into(), score: None }
    }

    fn assigned(id: &str) -> Assignment {
        Assignment { item: wall(id), fit: Fit::Cover, applied_at: 1 }
    }

    fn rect(x: i32) -> Rect {
        Rect { x, y: 0, width: 1920, height: 1080 }
    }

    fn span(item: &str, members: &[&str]) -> SpanAssignment {
        SpanAssignment {
            item: wall(item),
            fit: Fit::Cover,
            applied_at: 2,
            monitor_ids: members.iter().map(|m| m.to_string()).collect(),
            axis: SpanAxis::Horizontal,
            bounds: Rect { x: 0, y: 0, width: 1920 * members.len() as u32, height: 1080 },
            rects: (0..members.len() as i32).map(|i| rect(1920 * i)).collect(),
            generation: Some("1-1-0".into()),
            fallbacks: BTreeMap::new(),
            system_wallpapers: BTreeMap::new(),
            suspended: false,
        }
    }

    fn ids<T>(map: &BTreeMap<String, T>) -> Vec<&str> {
        map.keys().map(String::as_str).collect()
    }

    #[test]
    fn legacy_config_loads_without_spans_and_spans_round_trip() {
        let legacy = r#"{"assignments":{},"local":[],"recent":[{"item":{"id":"a","kind":"image","title":"a","thumb":"a","src":"a","width":1,"height":1,"origin":"wallhaven"},"monitorId":"D1","monitorName":"Display 1","appliedAt":3}]}"#;
        let cfg: Config = serde_json::from_str(legacy).unwrap();
        assert!(cfg.span_assignments.is_empty());
        assert_eq!((cfg.recent[0].target_kind, cfg.recent[0].target_id.as_deref()), (None, None));
        // Legacy entries re-serialise without the new keys.
        assert!(!serde_json::to_string(&cfg.recent[0]).unwrap().contains("targetKind"));

        let mut cfg = Config::default();
        let mut s = span("pano", &["D1", "D2"]);
        s.fallbacks.insert("D1".into(), assigned("old"));
        s.system_wallpapers.insert("D2".into(), r"C:\Windows\Web\img0.jpg".into());
        cfg.span_assignments.insert(span_id(&s.monitor_ids), s);
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""spanAssignments":{"span:D1|D2":"#) && json.contains(r#""systemWallpapers""#), "{json}");
        let back: Config = serde_json::from_str(&json).unwrap();
        let s = &back.span_assignments["span:D1|D2"];
        assert_eq!((s.fallbacks["D1"].item.id.as_str(), s.generation.as_deref(), s.suspended), ("old", Some("1-1-0"), false));
    }

    #[test]
    fn taking_a_span_moves_member_assignments_into_fallbacks() {
        let mut cfg = Config::default();
        cfg.assignments.insert("D1".into(), assigned("a"));
        cfg.assignments.insert("D3".into(), assigned("portrait"));
        let system = BTreeMap::from([("D2".to_string(), "C:/sys.jpg".to_string())]);
        let restores = take_span(&mut cfg, span("pano", &["D1", "D2"]), &system);
        assert!(restores.is_empty());
        assert_eq!(ids(&cfg.assignments), ["D3"]);
        let s = &cfg.span_assignments["span:D1|D2"];
        assert_eq!(ids(&s.fallbacks), ["D1"]);
        assert_eq!(s.system_wallpapers, BTreeMap::from([("D2".to_string(), "C:/sys.jpg".to_string())]));
        assert_eq!(owning_span(&cfg.span_assignments, "D2"), Some("span:D1|D2"));
        assert_eq!(owning_span(&cfg.span_assignments, "D3"), None);
    }

    #[test]
    fn intersecting_span_dissolves_and_restores_only_displaced_non_members() {
        let mut cfg = Config::default();
        cfg.assignments.insert("D1".into(), assigned("a"));
        cfg.assignments.insert("D3".into(), assigned("c"));
        take_span(&mut cfg, span("pair", &["D2", "D3"]), &BTreeMap::from([("D2".to_string(), "C:/sys2.jpg".to_string())]));
        // The triple takes over D2 + D3 and D1.
        let restores = take_span(&mut cfg, span("triple", &["D1", "D2", "D3"]), &BTreeMap::new());
        assert!(restores.is_empty());
        assert_eq!(ids(&cfg.span_assignments), ["span:D1|D2|D3"]);
        let s = &cfg.span_assignments["span:D1|D2|D3"];
        assert_eq!(ids(&s.fallbacks), ["D1", "D3"]);
        assert_eq!(s.system_wallpapers["D2"], "C:/sys2.jpg");
        assert!(cfg.assignments.is_empty());

        // Now the pair D1 + D2 displaces D3, which gets its own wallpaper back.
        let restores = take_span(&mut cfg, span("left", &["D1", "D2"]), &BTreeMap::new());
        assert_eq!(restores.len(), 1);
        assert!(matches!(&restores[0], Restore::Assignment(m, a) if m == "D3" && a.item.id == "c"));
        assert_eq!(ids(&cfg.assignments), ["D3"]);
        assert_eq!(ids(&cfg.span_assignments), ["span:D1|D2"]);
        assert_eq!(ids(&cfg.span_assignments["span:D1|D2"].fallbacks), ["D1"]);
    }

    #[test]
    fn reapplying_the_same_span_keeps_its_fallbacks() {
        let mut cfg = Config::default();
        cfg.assignments.insert("D1".into(), assigned("a"));
        take_span(&mut cfg, span("one", &["D1", "D2"]), &BTreeMap::new());
        let restores = take_span(&mut cfg, span("two", &["D1", "D2"]), &BTreeMap::from([("D1".to_string(), "C:/tile.png".to_string())]));
        assert!(restores.is_empty());
        let s = &cfg.span_assignments["span:D1|D2"];
        assert_eq!((s.item.id.as_str(), s.fallbacks["D1"].item.id.as_str()), ("two", "a"));
        assert!(s.system_wallpapers.is_empty());
    }

    #[test]
    fn split_and_member_apply_restore_fallbacks() {
        let mut base = Config::default();
        base.assignments.insert("D1".into(), assigned("a"));
        take_span(&mut base, span("pano", &["D1", "D2", "D3"]), &BTreeMap::from([("D2".to_string(), "C:/sys.jpg".to_string())]));

        let mut split = base.clone();
        let restores = dissolve_span(&mut split, "span:D1|D2|D3", None);
        assert!(split.span_assignments.is_empty());
        assert_eq!(ids(&split.assignments), ["D1"]);
        let kinds: Vec<_> = restores.iter().map(|r| match r {
            Restore::Assignment(m, _) => format!("{m}=assignment"),
            Restore::System(m, p) => format!("{m}={p}"),
            Restore::Nothing(m) => format!("{m}=nothing"),
        }).collect();
        assert_eq!(kinds, ["D1=assignment", "D2=C:/sys.jpg", "D3=nothing"]);

        // Applying to D2 alone: D2's fallback is dropped (it gets the new wallpaper).
        let mut member = base.clone();
        let restores = dissolve_span(&mut member, "span:D1|D2|D3", Some("D2"));
        assert_eq!(restores.iter().map(Restore::monitor_id).collect::<Vec<_>>(), ["D1", "D3"]);
        assert!(member.span_assignments.is_empty());
        assert!(dissolve_span(&mut member, "span:missing", None).is_empty());
    }

    #[test]
    fn failed_save_rollback_restores_the_previous_state_exactly() {
        let mut cfg = Config::default();
        cfg.assignments.insert("D1".into(), assigned("a"));
        let previous = cfg.clone();
        take_span(&mut cfg, span("pano", &["D1", "D2"]), &BTreeMap::new());
        cfg = previous.clone();
        assert_eq!(serde_json::to_string(&cfg).unwrap(), serde_json::to_string(&previous).unwrap());
    }

    #[test]
    fn spans_suspend_when_members_vanish_or_rotate_and_rebuild_when_shifted() {
        use crate::monitors::{describe, detect_spans};
        let mon = |id: &str, x: i32, w: u32, h: u32| Monitor { id: id.into(), ..describe(0, Some(id), x, 0, w, h, 1.0, false) };
        let saved = span("pano", &["D1", "D2"]);
        let check = |ms: &[Monitor], only_changed| {
            let group = detect_spans(ms).into_iter().find(|g| g.id == "span:D1|D2");
            let rects: Option<Vec<Rect>> = group.map(|g| g.monitor_ids.iter().map(|id| crate::monitors::rect_of(ms.iter().find(|m| &m.id == id).unwrap())).collect());
            check_span(&saved, rects.as_deref(), only_changed)
        };
        let layout = [mon("D1", 0, 1920, 1080), mon("D2", 1920, 1920, 1080)];
        assert_eq!(check(&layout, true), SpanCheck::Keep);
        assert_eq!(check(&layout, false), SpanCheck::Show);
        assert_eq!(check(&layout[..1], true), SpanCheck::Suspend); // unplugged
        assert_eq!(check(&[mon("D1", 0, 1920, 1080), mon("D2", 1920, 1080, 1920)], true), SpanCheck::Suspend); // rotated
        assert_eq!(check(&[mon("D1", 0, 1920, 1080), mon("D2", 1930, 1920, 1080)], true), SpanCheck::Show); // shifted 10 px
        let mut suspended = saved.clone();
        suspended.suspended = true;
        assert_eq!(check_span(&suspended, Some(&saved.rects), true), SpanCheck::Show); // replugged
    }

    #[test]
    fn one_recent_entry_per_span_apply() {
        let mut recent = vec![];
        let span_entry = |at| RecentEntry { target_kind: Some(TargetKind::Span), target_id: Some("span:D1|D2".into()), ..entry("pano", "span:D1|D2", at) };
        record_recent(&mut recent, span_entry(1), 50);
        record_recent(&mut recent, entry("pano", "D1", 2), 50);
        record_recent(&mut recent, span_entry(3), 50);
        let order: Vec<_> = recent.iter().map(|e| (e.monitor_id.as_str(), e.applied_at, e.target_kind)).collect();
        assert_eq!(order, [("span:D1|D2", 3, Some(TargetKind::Span)), ("D1", 2, None)]);
    }

    #[test]
    fn items_cover_spans_and_their_fallbacks() {
        let mut cfg = Config::default();
        cfg.assignments.insert("D1".into(), assigned("a"));
        take_span(&mut cfg, span("pano", &["D1", "D2"]), &BTreeMap::new());
        let ids: Vec<_> = cfg.items().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["pano", "a"]);
        cfg.items_mut().for_each(|i| i.width = 7);
        assert!(cfg.items().all(|i| i.width == 7));
    }

    #[test]
    fn v011_config_without_new_fields_loads() {
        let json = r#"{"autostartInitialized":true,"assignments":{"D1":{"item":{"id":"scene-aurora","kind":"scene","title":"Aurora","thumb":"aurora","src":"aurora","width":0,"height":0,"origin":"builtin"},"fit":"cover"}},"local":[]}"#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.assignments["D1"].applied_at, 0);
        assert!(cfg.recent.is_empty());
    }

    #[test]
    fn record_recent_dedupes_strips_score_and_caps() {
        let mut recent = vec![];
        record_recent(&mut recent, entry("a", "D1", 1), 50);
        record_recent(&mut recent, entry("b", "D1", 2), 50);
        record_recent(&mut recent, entry("a", "D2", 3), 50); // other display: kept
        record_recent(&mut recent, entry("a", "D1", 4), 50); // same pair: moves to front
        let order: Vec<_> = recent.iter().map(|e| (e.item.id.as_str(), e.monitor_id.as_str(), e.applied_at)).collect();
        assert_eq!(order, [("a", "D1", 4), ("a", "D2", 3), ("b", "D1", 2)]);
        assert!(recent.iter().all(|e| e.item.score.is_none()));

        let mut recent = vec![];
        for i in 0..60 {
            record_recent(&mut recent, entry(&format!("w{i}"), "D1", i), RECENT_CAP);
        }
        assert_eq!(recent.len(), 50);
        assert_eq!(recent[0].item.id, "w59");
        assert_eq!(recent[49].item.id, "w10");
    }

    #[test]
    fn record_recent_falls_back_to_src_without_id() {
        let mut recent = vec![];
        let mut a = entry("", "D1", 1);
        a.item.src = "C:/a.png".into();
        let mut b = entry("", "D1", 2);
        b.item.src = "C:/b.png".into();
        let mut a2 = a.clone();
        a2.applied_at = 3;
        for e in [a, b, a2] {
            record_recent(&mut recent, e, 50);
        }
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].item.src, "C:/a.png");
    }

    #[test]
    fn migrates_legacy_keys_without_overwriting_assignments() {
        let name = r"\\.\DISPLAY1";
        let mut monitor = crate::monitors::describe(0, Some(name), 0, 0, 1920, 1080, 1.0, true);
        let positioned = monitor.id.clone();
        monitor.id = r"\\?\DISPLAY#DEL1234#instance#{guid}".into();
        let assignment = |fit| Assignment {
            item: Item { id: "scene-aurora".into(), kind: Kind::Scene, title: "Aurora".into(), thumb: "aurora".into(), src: "aurora".into(), width: 0, height: 0, origin: "builtin".into(), score: None },
            fit,
            applied_at: 0,
        };
        let monitors = [monitor];
        let stable = &monitors[0].id;
        for legacy in [name, &positioned] {
            let mut assignments = BTreeMap::from([
                (legacy.into(), assignment(Fit::Contain)),
                ("disconnected".into(), assignment(Fit::Fill)),
            ]);
            assert!(migrate_assignment_keys(&mut assignments, &monitors));
            assert_eq!(assignments.len(), 2);
            assert!(!assignments.contains_key(legacy));
            assert_eq!(assignments[stable].fit, Fit::Contain);
            assert_eq!(assignments["disconnected"].fit, Fit::Fill);

            assignments.insert(legacy.into(), assignment(Fit::Cover));
            assert!(!migrate_assignment_keys(&mut assignments, &monitors));
            assert_eq!(assignments[stable].fit, Fit::Contain);
            assert_eq!(assignments[legacy].fit, Fit::Cover);
        }
    }

    #[test]
    fn round_trips_and_tolerates_missing_file() {
        let dir = std::env::temp_dir().join(format!("parallax-test-{}", std::process::id()));
        let path = dir.join("config.json");
        let _ = std::fs::remove_file(&path);
        let mut s = Store::load(path.clone());
        assert!(s.data.assignments.is_empty());
        let item = Item { id: "scene-aurora".into(), kind: Kind::Scene, title: "Aurora".into(), thumb: "aurora".into(), src: "aurora".into(), width: 0, height: 0, origin: "builtin".into(), score: None };
        s.data.assignments.insert("D1".into(), Assignment { item, fit: Fit::Contain, applied_at: 0 });
        s.save().unwrap();
        let again = Store::load(path.clone());
        assert!(!again.data.autostart_initialized);
        s.data.autostart_initialized = true;
        s.data.assignments.clear();
        s.save().unwrap();
        assert!(!path.with_extension("json.tmp").exists());
        let overwritten = Store::load(path);
        assert!(overwritten.data.autostart_initialized);
        assert!(overwritten.data.assignments.is_empty());
        assert_eq!(again.data.assignments["D1"].fit, Fit::Contain);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_ids_are_never_reused() {
        let mut s = Store::load(std::env::temp_dir().join("parallax-ids-nonexistent").join("config.json"));
        let item = |n: u64| Item { id: format!("local-{n}"), kind: Kind::Video, title: "t".into(), thumb: "v".into(), src: "v".into(), width: 0, height: 0, origin: "local".into(), score: None };
        let (a, b) = (s.take_local_id(), s.take_local_id());
        assert_eq!((a, b), (0, 1));
        s.data.local.extend([item(a), item(b)]);
        s.data.local.retain(|i| i.id != "local-1"); // remove the highest id
        assert_eq!(s.take_local_id(), 2);
        // An assignment that outlived its library entry also holds its id.
        s.data.assignments.insert("D1".into(), Assignment { item: item(9), fit: Fit::Cover, applied_at: 0 });
        assert_eq!(s.take_local_id(), 10);
        // Old configs without the counter derive it from what they hold.
        let legacy: Config = serde_json::from_str(r#"{"local":[]}"#).unwrap();
        assert_eq!(legacy.next_local_id, 0);
    }

    #[test]
    fn video_optimization_defaults_on_for_existing_configs() {
        assert!(Config::default().optimize_live_videos);
        let old: Config = serde_json::from_str(r#"{"assignments":{},"local":[]}"#).unwrap();
        assert!(old.optimize_live_videos, "a config written before the setting existed keeps the default");
        let off: Config = serde_json::from_str(r#"{"optimizeLiveVideos":false}"#).unwrap();
        assert!(!off.optimize_live_videos);
        let round: Config = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert!(!round.optimize_live_videos);
    }
}
