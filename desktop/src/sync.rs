//! the sync engine from app/src/core, and the bridge that carries what it
//! says over to the ui thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use framecorder_app_lib::core::api::{About, Recording, Remote};
use framecorder_app_lib::core::engine::{DirSink, Engine, Listener, Progress, Status};
use framecorder_app_lib::core::store::Entry;
use framecorder_app_lib::headless::default_state_dir;

use crate::prefs;

/// what the engine says, in the order it says it
pub enum Msg {
    Status,
    Progress(Progress),
    Synced(Entry),
    Busy(bool),
    Removed,
    /// what a frame's tab is up to, by fingerprint. None once we've lost touch
    Remote(String, Option<Remote>),
    Recording(String, Recording),
    /// a frame's battery and storage, by fingerprint. None once we've lost touch
    About(String, Option<About>),
}

struct Bridge(async_channel::Sender<Msg>);

impl Listener for Bridge {
    // the engine stores a status before it calls this, so the ui just re-reads them all
    fn status(&self, _status: &Status) {
        let _ = self.0.try_send(Msg::Status);
    }

    fn progress(&self, progress: &Progress) {
        let _ = self.0.try_send(Msg::Progress(progress.clone()));
    }

    fn synced(&self, entry: &Entry) {
        let _ = self.0.try_send(Msg::Synced(entry.clone()));
    }

    fn busy(&self, busy: bool) {
        let _ = self.0.try_send(Msg::Busy(busy));
    }

    fn removed(&self, _host: &str, _id: &str) {
        let _ = self.0.try_send(Msg::Removed);
    }

    fn remote(&self, host: &str, remote: Option<&Remote>) {
        let _ = self.0.try_send(Msg::Remote(host.to_string(), remote.cloned()));
    }

    fn recording(&self, host: &str, recording: &Recording) {
        let _ = self.0.try_send(Msg::Recording(host.to_string(), recording.clone()));
    }

    fn about(&self, host: &str, about: Option<&About>) {
        let _ = self.0.try_send(Msg::About(host.to_string(), about.cloned()));
    }
}

#[derive(Clone)]
pub struct Core {
    pub engine: Arc<Engine>,
    pub sink: Arc<DirSink>,
    pub rt: tokio::runtime::Handle,
    pub download_dir: PathBuf,
    pub default_dir: PathBuf,
    pub custom_folder: Option<PathBuf>,
    pub folder_error: Option<String>,
    pub screenshots_dir: PathBuf,
    pub custom_screenshots_folder: Option<PathBuf>,
    pub screenshots_folder_error: Option<String>,
    pub state_dir: PathBuf,
}

pub type FolderErrors = (Option<String>, Option<String>);

pub fn folder_errors((root, required, shots): &(PathBuf, bool, Option<PathBuf>), probe: bool) -> FolderErrors {
    let (videos, images) = DirSink::check_folders(root, *required, shots.as_deref(), probe);
    (videos.err(), images.err())
}

impl Core {
    pub fn set_folders(&mut self, videos: Option<PathBuf>, screenshots: Option<PathBuf>) {
        self.download_dir = videos.clone().unwrap_or_else(|| self.default_dir.clone());
        self.screenshots_dir = screenshots.clone().unwrap_or_else(|| self.download_dir.join("screenshots"));
        self.sink.set_root(self.download_dir.clone(), videos.is_some());
        self.sink.set_screenshots(screenshots.clone());
        self.custom_folder = videos;
        self.custom_screenshots_folder = screenshots;
    }
}

/// where clips land: ~/Videos/framecorder (~/Movies/framecorder on a mac)
pub fn default_download_dir() -> Result<PathBuf, String> {
    let videos = dirs::video_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(if cfg!(target_os = "macos") { "Movies" } else { "Videos" })))
        .ok_or("can't find a videos folder")?;
    Ok(videos.join("framecorder"))
}

pub fn same_folder(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// the same state folder as the tauri app and headless mode, so pairings carry over
pub fn state_dir() -> PathBuf {
    default_state_dir()
}

/// starts syncing every paired frame. a demo gets an empty state and folder of
/// its own, so nothing real is touched
pub fn start(rt: tokio::runtime::Handle, demo: bool) -> Result<(Core, async_channel::Receiver<Msg>), String> {
    let state_dir = if demo { crate::demo::dir() } else { state_dir() };
    std::fs::create_dir_all(&state_dir).map_err(|e| format!("can't use {}: {e}", state_dir.display()))?;
    let default_dir = if demo { state_dir.join("clips") } else { default_download_dir()? };
    let saved = if demo { prefs::Prefs::default() } else { prefs::load(&state_dir) };
    let custom_folder = custom_path(saved.folder, &default_dir);
    let download_dir = custom_folder.clone().unwrap_or_else(|| default_dir.clone());
    let default_images = download_dir.join("screenshots");
    let custom_screenshots_folder = custom_path(saved.screenshots_folder, &default_images);
    let screenshots_dir = custom_screenshots_folder.clone().unwrap_or(default_images);
    let (tx, rx) = async_channel::unbounded();
    let sink = Arc::new(DirSink::managed_with_screenshots(
        download_dir.clone(), custom_folder.is_some(), custom_screenshots_folder.clone(),
    ));
    let (folder_error, screenshots_folder_error) = folder_errors(&sink.snapshot_all(), true);
    let engine = Engine::new(
        rt.clone(),
        &state_dir,
        sink.clone(),
        Arc::new(Bridge(tx)),
        &framecorder_app_lib::core::device_name(),
        format!("desktop/{}", env!("CARGO_PKG_VERSION")),
    );
    if let Some(reason) = folder_error.as_ref().or(screenshots_folder_error.as_ref()) {
        engine.pause_downloads(Some(reason.clone()));
    }
    if !demo {
        engine.start_all();
    }
    Ok((Core {
        engine, sink, rt, download_dir, default_dir, custom_folder, folder_error, state_dir,
        screenshots_dir, custom_screenshots_folder, screenshots_folder_error,
    }, rx))
}

pub fn custom_path(path: Option<PathBuf>, default: &Path) -> Option<PathBuf> {
    path.filter(|p| !p.as_os_str().is_empty() && !same_folder(p, default))
}

/// a clip, the way the ui shows it
#[derive(Clone)]
pub struct Clip {
    pub key: String,
    /// the fingerprint of the frame it came from
    pub host: String,
    pub name: String,
    pub kind: String,
    pub size: u64,
    pub created: i64,
    pub duration_s: Option<f64>,
    /// when it landed here
    pub synced_at: i64,
    pub location: PathBuf,
}

impl Clip {
    pub fn from(e: &Entry) -> Self {
        Self {
            key: e.key(),
            host: e.host.clone(),
            name: e.name.clone(),
            kind: e.kind.clone(),
            size: e.size,
            created: e.created,
            duration_s: e.duration_s,
            synced_at: e.synced_at,
            location: PathBuf::from(&e.location),
        }
    }
}

/// when the newest clip from this frame landed, if anything has
pub fn last_sync(clips: &[Clip], fingerprint: &str) -> Option<i64> {
    clips.iter().filter(|c| c.host == fingerprint).map(|c| c.synced_at).max()
}

/// the library: every clip whose file is still here, newest first. one
/// deleted or moved out of the folder drops out of it, and the engine still
/// remembers syncing it, so it never comes down again
pub fn library(engine: &Engine) -> Vec<Clip> {
    let mut clips: Vec<Clip> =
        engine.clips().iter().filter(|e| Path::new(&e.location).exists()).map(Clip::from).collect();
    clips.sort_by_key(|c| std::cmp::Reverse(c.created));
    clips
}

/// only one of us syncs at a time, two would download everything twice
pub fn single_instance(state_dir: &Path, wait: std::time::Duration) -> Result<std::fs::File, String> {
    let path = state_dir.join("desktop.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("can't open {}: {e}", path.display()))?;
    let start = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < wait => {
                std::thread::sleep(std::time::Duration::from_millis(50).min(wait.saturating_sub(start.elapsed())));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if wait.is_zero() {
                    let _ = std::fs::write(show_marker(state_dir), b"");
                    return Err("framecorder is already open, bringing it up".into());
                }
                return Err("the old framecorder app hasn't finished closing. open framecorder again".into());
            }
            Err(std::fs::TryLockError::Error(e)) => {
                log::warn!("couldn't lock {}: {e}, carrying on", path.display());
                return Ok(file);
            }
        }
    }
}

/// a file the second launch leaves, so the first one knows to show itself
pub fn show_marker(state_dir: &Path) -> PathBuf {
    state_dir.join("show")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn check_folder(dir: &Path, create: bool) -> Result<(), String> {
        DirSink::check_folders(dir, !create, None, true).0
    }

    #[test]
    fn instance_lock_handoff() {
        let dir = std::env::temp_dir().join(format!("framecorder-instance-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = single_instance(&dir, Duration::ZERO).unwrap();
        assert!(single_instance(&dir, Duration::ZERO).unwrap_err().contains("already open"));
        assert!(show_marker(&dir).exists());
        std::fs::remove_file(show_marker(&dir)).unwrap();

        assert!(single_instance(&dir, Duration::from_millis(1)).unwrap_err().contains("hasn't finished closing"));
        assert!(!show_marker(&dir).exists());
        drop(old);
        let replacement = single_instance(&dir, Duration::from_secs(10)).unwrap();
        assert!(!show_marker(&dir).exists());
        drop(replacement);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn folder_validation_handles_missing_blocked_and_readonly_dirs() {
        let base = std::env::temp_dir().join(format!("framecorder-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let missing = base.join("unplugged");
        assert_eq!(check_folder(&missing, false).unwrap_err(), "folder not found");
        assert!(!missing.exists());

        let created = base.join("picked");
        check_folder(&created, true).unwrap();
        assert!(created.is_dir());
        assert_eq!(std::fs::read_dir(&created).unwrap().count(), 0);
        assert!(same_folder(&created, &created.join(".")));

        let file = base.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(check_folder(&file, false).unwrap_err(), "isn't a folder");
        assert_eq!(check_folder(&file, true).unwrap_err(), "isn't a folder");

        let blocked = base.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("clips"), b"x").unwrap();
        assert_eq!(check_folder(&blocked, true).unwrap_err(), "a file named clips is in the way");

        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let ro = base.join("readonly");
            std::fs::create_dir_all(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            assert_eq!(check_folder(&ro, true).unwrap_err(), "permission denied");
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        std::fs::remove_dir_all(&base).unwrap();
    }
}
