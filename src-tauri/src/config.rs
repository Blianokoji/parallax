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
        let used = self.data.local.iter().chain(assigned).filter_map(|i| i.id.strip_prefix("local-")?.parse::<u64>().ok()).max().map_or(0, |n| n + 1);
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

    #[test]
    fn migrates_legacy_keys_without_overwriting_assignments() {
        let name = r"\\.\DISPLAY1";
        let mut monitor = crate::monitors::describe(0, Some(name), 0, 0, 1920, 1080, 1.0, true);
        let positioned = monitor.id.clone();
        monitor.id = r"\\?\DISPLAY#DEL1234#instance#{guid}".into();
        let assignment = |fit| Assignment {
            item: Item { id: "scene-aurora".into(), kind: Kind::Scene, title: "Aurora".into(), thumb: "aurora".into(), src: "aurora".into(), width: 0, height: 0, origin: "builtin".into(), score: None },
            fit,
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
        s.data.assignments.insert("D1".into(), Assignment { item, fit: Fit::Contain });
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
        s.data.assignments.insert("D1".into(), Assignment { item: item(9), fit: Fit::Cover });
        assert_eq!(s.take_local_id(), 10);
        // Old configs without the counter derive it from what they hold.
        let legacy: Config = serde_json::from_str(r#"{"local":[]}"#).unwrap();
        assert_eq!(legacy.next_local_id, 0);
    }
}
