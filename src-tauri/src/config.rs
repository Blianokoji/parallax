//! Persisted settings: per-monitor assignments and the local library.
use crate::library::Item;
use crate::monitors::Monitor;
use std::io::Write;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default)]
    pub autostart_initialized: bool,
    #[serde(default)]
    pub pixabay_api_key: Option<String>,
    #[serde(default)]
    pub assignments: BTreeMap<String, Assignment>,
    #[serde(default)]
    pub local: Vec<Item>,
    #[serde(default)]
    pub recent: Vec<RecentEntry>,
    /// Never decreases: a removed item's id (and so its cacheable media URL) is not reused.
    #[serde(default)]
    pub next_local_id: u64,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("autostart_initialized", &self.autostart_initialized)
            .field("pixabay_api_key", &self.pixabay_api_key.as_ref().map(|_| "<redacted>"))
            .field("assignments", &self.assignments)
            .field("local", &self.local)
            .field("recent", &self.recent)
            .field("next_local_id", &self.next_local_id)
            .finish()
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
        let assigned = self.data.assignments.values().map(|a| &a.item);
        let recent = self.data.recent.iter().map(|r| &r.item);
        let used = self.data.local.iter().chain(assigned).chain(recent).filter_map(|i| i.id.strip_prefix("local-")?.parse::<u64>().ok()).max().map_or(0, |n| n + 1);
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
        }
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
}
