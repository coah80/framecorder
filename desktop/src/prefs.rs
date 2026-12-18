//! the app's own settings, in the same prefs.json the tauri app uses, next
//! to the pairings.

use std::path::{Path, PathBuf};

use framecorder_app_lib::core::store::write_atomic;
use serde::{Deserialize, Serialize};

const FILE: &str = "prefs.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Release,
    Nightly,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Nightly => "nightly",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<Channel>,
    /// closing the window leaves it syncing from the tray. off: closing quits,
    /// and there's no tray icon
    pub background: bool,
    /// clips as a grid, or a list
    pub grid: bool,
    /// a system notification per clip that lands
    pub notify: bool,
    pub stats: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshots_folder: Option<PathBuf>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { channel: None, background: true, grid: true, notify: true, stats: true, folder: None, screenshots_folder: None }
    }
}

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

pub fn load(dir: &Path) -> Prefs {
    std::fs::read(path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save(dir: &Path, prefs: &Prefs) -> std::io::Result<()> {
    write_atomic(&path(dir), &serde_json::to_vec_pretty(prefs)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_round_trips_and_older_prefs_stay_compatible() {
        let dir = std::env::temp_dir().join(format!("framecorder-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(path(&dir), r#"{"background":false,"grid":false,"notify":true,"stats":false}"#).unwrap();
        let old = load(&dir);
        assert_eq!(old.folder, None);
        assert_eq!(old.channel, None);
        assert_eq!(old.screenshots_folder, None);
        assert!(!old.background);
        assert!(!old.grid);
        assert!(!old.stats);

        save(&dir, &old).unwrap();
        let raw = std::fs::read_to_string(path(&dir)).unwrap();
        assert!(!raw.contains("\"folder\""));
        assert!(!raw.contains("screenshots_folder"));
        assert!(!raw.contains("channel"));

        let custom = Prefs {
            channel: Some(Channel::Nightly),
            folder: Some(PathBuf::from("/mnt/games/framecorder")),
            screenshots_folder: Some(PathBuf::from("/mnt/photos")),
            ..old
        };
        save(&dir, &custom).unwrap();
        assert_eq!(load(&dir), custom);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
