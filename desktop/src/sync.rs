//! the sync engine from app/src/core, and the bridge that carries what it
//! says over to the ui thread.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use framecorder_app_lib::core::api::{About, Recording, Remote};
use framecorder_app_lib::core::engine::{DirSink, Engine, Listener, Progress, Status};
use framecorder_app_lib::core::space;
use framecorder_app_lib::core::store::Entry;
use framecorder_app_lib::headless::default_state_dir;

use crate::prefs;

static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

pub enum Msg {
    Status,
    Progress(Progress),
    Synced(Entry),
    Busy(bool),
    Removed,
    Remote(String, Option<Remote>),
    Recording(String, Recording),
    About(String, Option<About>),
    DownloadsPaused(Option<String>),
}

struct Bridge(async_channel::Sender<Msg>);

impl Listener for Bridge {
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

    fn downloads_paused(&self, reason: Option<&str>) {
        let _ = self.0.try_send(Msg::DownloadsPaused(reason.map(str::to_string)));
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
    pub state_dir: PathBuf,
}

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

pub fn plain_io_error(e: &std::io::Error) -> String {
    if space::is_full(e) {
        return "drive is full".into();
    }
    match e.kind() {
        ErrorKind::PermissionDenied => "permission denied".into(),
        ErrorKind::NotFound => "folder not found".into(),
        ErrorKind::ReadOnlyFilesystem => "drive is read-only".into(),
        _ => {
            let text = e.to_string();
            let clean = match text.find(" (os error") {
                Some(i) => &text[..i],
                None => &text,
            };
            clean.trim().to_lowercase()
        }
    }
}

fn write_probe(dir: &Path) -> Result<(), String> {
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".framecorder-write-test-{}-{seq}", std::process::id()));
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&probe);
    match file {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(plain_io_error(&e)),
    }
}

pub fn prepare_folder(dir: &Path, create: bool) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err("folder not found".into());
    }
    if create {
        if dir.exists() && !dir.is_dir() {
            return Err("isn't a folder".into());
        }
        std::fs::create_dir_all(dir).map_err(|e| plain_io_error(&e))?;
    } else {
        if !dir.exists() {
            return Err("folder not found".into());
        }
        if !dir.is_dir() {
            return Err("isn't a folder".into());
        }
    }
    let clips = dir.join("clips");
    if clips.exists() && !clips.is_dir() {
        return Err("a file named clips is in the way".into());
    }
    write_probe(dir)?;
    if clips.is_dir() {
        write_probe(&clips)?;
    }
    Ok(())
}

pub fn state_dir() -> PathBuf {
    default_state_dir()
}

pub fn start(rt: tokio::runtime::Handle, demo: bool) -> Result<(Core, async_channel::Receiver<Msg>), String> {
    let (state_dir, default_dir, custom_folder, download_dir, require_existing, folder_error) = if demo {
        let tmp = std::env::temp_dir().join("framecorder-demo");
        let dl = tmp.join("clips");
        std::fs::create_dir_all(&tmp).map_err(|e| format!("can't use {}: {e}", tmp.display()))?;
        std::fs::create_dir_all(&dl).map_err(|e| format!("can't use {}: {e}", dl.display()))?;
        (tmp, dl.clone(), None, dl, false, None)
    } else {
        let state = state_dir();
        std::fs::create_dir_all(&state).map_err(|e| format!("can't use {}: {e}", state.display()))?;
        let default = default_download_dir()?;
        let saved = prefs::load(&state).folder.filter(|p| !p.as_os_str().is_empty() && !same_folder(p, &default));
        match saved {
            Some(custom) => {
                let err = prepare_folder(&custom, false).err();
                (state, default, Some(custom.clone()), custom, true, err)
            }
            None => {
                let err = prepare_folder(&default, true).err();
                (state, default.clone(), None, default, false, err)
            }
        }
    };

    let (tx, rx) = async_channel::unbounded();
    let sink = Arc::new(DirSink::with_require_existing(download_dir.clone(), require_existing));
    let engine = Engine::new(
        rt.clone(),
        &state_dir,
        sink.clone(),
        Arc::new(Bridge(tx)),
        &framecorder_app_lib::core::device_name(),
        format!("desktop/{}", env!("CARGO_PKG_VERSION")),
    );
    if let Some(reason) = &folder_error {
        engine.pause_downloads(Some(reason.clone()));
    }
    if !demo {
        engine.start_all();
    }
    Ok((Core { engine, sink, rt, download_dir, default_dir, custom_folder, folder_error, state_dir }, rx))
}

/// a clip, the way the ui shows it
#[derive(Clone)]
pub struct Clip {
    pub key: String,
    /// the fingerprint of the frame it came from
    pub host: String,
    pub name: String,
    pub is_clip: bool,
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
            is_clip: e.kind == "clip",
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
        assert_eq!(prepare_folder(&missing, false).unwrap_err(), "folder not found");
        assert!(!missing.exists());

        let created = base.join("picked");
        prepare_folder(&created, true).unwrap();
        assert!(created.is_dir());
        assert_eq!(std::fs::read_dir(&created).unwrap().count(), 0);
        assert!(same_folder(&created, &created.join(".")));

        let file = base.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(prepare_folder(&file, false).unwrap_err(), "isn't a folder");
        assert_eq!(prepare_folder(&file, true).unwrap_err(), "isn't a folder");

        let blocked = base.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("clips"), b"x").unwrap();
        assert_eq!(prepare_folder(&blocked, true).unwrap_err(), "a file named clips is in the way");

        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let ro = base.join("readonly");
            std::fs::create_dir_all(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            assert_eq!(prepare_folder(&ro, true).unwrap_err(), "permission denied");
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        std::fs::remove_dir_all(&base).unwrap();
    }
}
