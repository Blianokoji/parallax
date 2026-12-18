//! Persisted settings: per-monitor assignments and the local library.
use crate::library::Item;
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

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default)]
    pub assignments: BTreeMap<String, Assignment>,
    #[serde(default)]
    pub local: Vec<Item>,
    /// Never decreases: a removed item's id (and so its cacheable media URL) is not reused.
    #[serde(default)]
    pub next_local_id: u64,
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
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Kind;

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
        let again = Store::load(path);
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
