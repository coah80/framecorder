//! inotify on the video folders and our state folder. Blocks in read() the
//! whole time, so it costs nothing while nothing happens.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::Arc;

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};

use crate::config::Paths;
use crate::devices::Devices;
use crate::events::Hub;
use crate::library::{Change, Library};

pub struct Watcher {
    inotify: Inotify,
    paths: Paths,
    library: Arc<Library>,
    hub: Arc<Hub>,
    devices: Arc<Devices>,
    parent: Option<WatchDescriptor>,
    videos: Option<WatchDescriptor>,
    clips: Option<WatchDescriptor>,
    screenshots: Option<WatchDescriptor>,
    state: Option<WatchDescriptor>,
    config: Option<WatchDescriptor>,
    settings: serde_json::Value,
}

fn files_mask() -> WatchMask {
    WatchMask::MOVED_TO | WatchMask::MOVED_FROM | WatchMask::CLOSE_WRITE | WatchMask::DELETE
}

impl Watcher {
    pub fn new(paths: &Paths, library: Arc<Library>, hub: Arc<Hub>, devices: Arc<Devices>) -> io::Result<Self> {
        let inotify = Inotify::init()?;
        let mut w = Self {
            inotify,
            paths: paths.clone(),
            library,
            hub,
            devices,
            parent: None,
            videos: None,
            clips: None,
            screenshots: None,
            state: None,
            config: None,
            settings: crate::recording::status(paths),
        };
        if let Some(parent) = paths.videos.parent() {
            w.parent = w.inotify.watches().add(parent, WatchMask::CREATE | WatchMask::MOVED_TO | WatchMask::ONLYDIR).ok();
        }
        w.state = Some(
            w.inotify
                .watches()
                .add(&paths.state, files_mask() | WatchMask::ONLYDIR)?,
        );
        if let Some(parent) = paths.recording().parent() {
            w.config = Some(
                w.inotify
                    .watches()
                    .add(parent, files_mask() | WatchMask::ONLYDIR)?,
            );
        }
        w.watch_videos();
        // scan after the watches are up so nothing slips between the two
        w.library.rescan();
        Ok(w)
    }

    fn watch_videos(&mut self) {
        let mut watches = self.inotify.watches();
        if self.videos.is_none() {
            self.videos = watches.add(&self.paths.videos, files_mask() | WatchMask::CREATE | WatchMask::ONLYDIR).ok();
        }
        for (watch, dir) in [(&mut self.clips, &self.paths.clips), (&mut self.screenshots, &self.paths.screenshots)] {
            if watch.is_none() {
                *watch = watches.add(dir, files_mask() | WatchMask::ONLYDIR | WatchMask::DONT_FOLLOW).ok();
            }
        }
    }

    pub fn run(mut self) {
        let mut buf = [0u8; 4096];
        loop {
            let events: Vec<(WatchDescriptor, EventMask, Option<std::ffi::OsString>)> =
                match self.inotify.read_events_blocking(&mut buf) {
                    Ok(events) => events.map(|e| (e.wd, e.mask, e.name.map(OsStr::to_os_string))).collect(),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::error!("inotify stopped working: {e}");
                        return;
                    }
                };
            for (wd, mask, name) in events {
                self.handle(&wd, mask, name.as_deref());
            }
        }
    }

    fn handle(&mut self, wd: &WatchDescriptor, mask: EventMask, name: Option<&OsStr>) {
        if mask.contains(EventMask::Q_OVERFLOW) {
            log::warn!("missed some file events, rescanning");
            self.publish(self.library.rescan());
            self.devices.reload();
            self.settings_changed(false);
            return;
        }
        let is = |w: &Option<WatchDescriptor>| w.as_ref() == Some(wd);

        if mask.contains(EventMask::IGNORED) {
            // the folder itself went away
            let dir = if is(&self.videos) {
                self.videos = None;
                self.paths.videos.clone()
            } else if is(&self.clips) {
                self.clips = None;
                self.paths.clips.clone()
            } else if is(&self.screenshots) {
                self.screenshots = None;
                self.paths.screenshots.clone()
            } else {
                return;
            };
            log::info!("{} is gone", dir.display());
            let gone = self.library.drop_dir(&dir);
            self.publish(gone.into_iter().map(Change::Removed).collect());
            return;
        }

        let Some(name) = name.and_then(OsStr::to_str) else {
            return;
        };

        if is(&self.config) && name == "ui.conf" {
            self.settings_changed(true);
        }

        if is(&self.state) {
            if name == "devices.json" {
                self.devices.reload();
            }
            // the tab writes it whole and renames it into place
            if name == "status.json"
                && mask.intersects(
                    EventMask::MOVED_TO
                        | EventMask::CLOSE_WRITE
                        | EventMask::DELETE
                        | EventMask::MOVED_FROM,
                )
            {
                self.hub
                    .broadcast("remote", &crate::remote::status(&self.paths).to_string());
                self.settings_changed(false);
            }
            return;
        }

        if mask.contains(EventMask::ISDIR) {
            let appeared = mask.intersects(EventMask::CREATE | EventMask::MOVED_TO);
            let named = |dir: &Path| dir.file_name() == Some(OsStr::new(name));
            let ours = (is(&self.parent) && named(&self.paths.videos))
                || (is(&self.videos) && (named(&self.paths.clips) || named(&self.paths.screenshots)));
            if appeared && ours {
                self.watch_videos();
                self.publish(self.library.rescan());
            }
            return;
        }

        let dir = if is(&self.videos) {
            &self.paths.videos
        } else if is(&self.clips) {
            &self.paths.clips
        } else if is(&self.screenshots) {
            &self.paths.screenshots
        } else {
            return;
        };
        let path = dir.join(name);
        if mask.intersects(EventMask::MOVED_TO | EventMask::CLOSE_WRITE) {
            if let Some(clip) = self.library.add(&path) {
                log::info!("new: {}", clip.name);
                self.hub.send(&Change::New(clip));
            }
        } else if mask.intersects(EventMask::MOVED_FROM | EventMask::DELETE) {
            if let Some(id) = self.library.remove(&path) {
                log::info!("removed: {name}");
                self.hub.send(&Change::Removed(id));
            }
        }
    }

    fn settings_changed(&mut self, force: bool) {
        if let Some(folder) = self.paths.moved() {
            crate::restart_in(&folder);
        }
        let settings = crate::recording::status(&self.paths);
        if force || settings != self.settings {
            self.hub.broadcast("settings", &settings.to_string());
            self.settings = settings;
        }
    }

    fn publish(&self, changes: Vec<Change>) {
        for change in &changes {
            self.hub.send(change);
        }
    }
}

/// Blocks on the mount table, which wakes it when a drive goes in or comes
/// out: the folder list changes, and recordings may go somewhere else now.
pub fn mounts(paths: &Paths, hub: &Hub) {
    use std::io::{Read, Seek};
    use std::os::fd::AsRawFd;
    let Ok(mut table) = std::fs::File::open("/proc/self/mountinfo") else { return };
    let mut text = Vec::new();
    loop {
        // reading it is what arms the next wakeup
        text.clear();
        if table.rewind().and_then(|_| table.read_to_end(&mut text)).is_err() {
            return;
        }
        let mut fd = libc::pollfd { fd: table.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
        if unsafe { libc::poll(&mut fd, 1, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if let Some(folder) = paths.moved() {
            crate::restart_in(&folder);
        }
        hub.broadcast("settings", &crate::recording::status(paths).to_string());
    }
}

pub fn ensure_dirs(paths: &Paths) -> io::Result<()> {
    std::fs::create_dir_all(&paths.clips)?;
    create_private_dir(&paths.state)
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::fake_mp4;

    fn pump(watcher: &mut Watcher, timeout_ms: i32) -> bool {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: watcher.inotify.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut fd, 1, timeout_ms) } != 1 {
            return false;
        }
        let mut buf = [0; 4096];
        let events: Vec<_> = watcher
            .inotify
            .read_events(&mut buf)
            .unwrap()
            .map(|e| (e.wd, e.mask, e.name.map(OsStr::to_os_string)))
            .collect();
        for (wd, mask, name) in events {
            watcher.handle(&wd, mask, name.as_deref());
        }
        true
    }

    #[test]
    fn rename_to_mp4_sends_new_and_delete_sends_removed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(&dir.path().join("Videos/framecorder"), &dir.path().join("state"));
        ensure_dirs(&paths).unwrap();
        fake_mp4(&paths.videos.join("old.mp4"), 1);

        let library = Arc::new(Library::new(&paths));
        let hub = Arc::new(Hub::default());
        let devices = Arc::new(Devices::load(&paths.devices()));
        let mut watcher = Watcher::new(&paths, library.clone(), hub.clone(), devices).unwrap();
        assert_eq!(library.list().len(), 1, "existing files count as finished");
        let rx = hub.subscribe("test", true);
        let legacy = hub.subscribe("legacy", false);

        let part = paths.clips.join("x.mp4.part");
        fake_mp4(&part, 5);
        while pump(&mut watcher, 0) {}
        assert!(rx.try_recv().is_err());

        std::fs::rename(&part, paths.clips.join("x.mp4")).unwrap();
        let msg = loop {
            if let Ok(msg) = rx.try_recv() {
                break msg;
            }
            assert!(pump(&mut watcher, 1000), "no clip event");
        };
        assert!(msg.starts_with("event: new\ndata: {"), "{msg}");
        assert!(msg.contains(r#""id":"c-x""#) && msg.contains(r#""kind":"clip""#) && msg.contains(r#""duration_s":5.0"#));
        assert_eq!(legacy.try_recv().unwrap(), msg);

        std::fs::create_dir(&paths.screenshots).unwrap();
        let png = paths.screenshots.join("x.png");
        let part = png.with_extension("png.part");
        std::fs::write(&part, include_bytes!("../../assets/icons/128x128.png")).unwrap();
        std::fs::rename(part, &png).unwrap();
        let msg = loop {
            if let Ok(msg) = rx.try_recv() {
                break msg;
            }
            assert!(pump(&mut watcher, 1000), "no screenshot event");
        };
        assert!(msg.contains(r#""kind":"screenshot""#) && msg.contains(r#""duration_s":null"#));
        std::fs::remove_file(png).unwrap();
        let msg = loop {
            if let Ok(msg) = rx.try_recv() {
                break msg;
            }
            assert!(pump(&mut watcher, 1000), "no screenshot removal event");
        };
        assert!(msg.contains(r#""id":"s-x""#));
        assert!(legacy.try_recv().is_err());

        std::fs::remove_file(paths.clips.join("x.mp4")).unwrap();
        let msg = loop {
            if let Ok(msg) = rx.try_recv() {
                break msg;
            }
            assert!(pump(&mut watcher, 1000), "no clip removal event");
        };
        assert_eq!(&*msg, "event: removed\ndata: {\"id\":\"c-x\"}\n\n");
    }

    #[test]
    fn settings_events_follow_atomic_changes_direct_writes_and_removal() {
        use serde_json::{json, Value};
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(&dir.path().join("v"), &dir.path().join("state"));
        ensure_dirs(&paths).unwrap();
        let hub = Arc::new(Hub::default());
        let mut watcher = Watcher::new(
            &paths,
            Arc::new(Library::new(&paths)),
            hub.clone(),
            Arc::new(Devices::load(&paths.devices())),
        )
        .unwrap();
        let rx = hub.subscribe("test", true);
        for (change, expected) in [
            (0, json!({"eye": "right", "panels": true})),
            (1, json!({"eye": "left", "panels": true})),
            (2, json!({"eye": "left", "panels": false})),
            (3, json!({"eye": "left", "panels": true})),
            (4, json!({"eye": "left", "panels": true})),
        ] {
            match change {
                0 => crate::config::write_atomic(&paths.recording(), b"eye=right\n").unwrap(),
                1 => std::fs::write(paths.recording(), "eye=left\n").unwrap(),
                2 => crate::config::write_atomic(&paths.status(), br#"{"panels":false}"#).unwrap(),
                3 => std::fs::remove_file(paths.recording()).unwrap(),
                _ => std::fs::write(paths.recording(), "onboarded=true\n").unwrap(),
            }
            if change == 3 {
                std::fs::remove_file(paths.status()).unwrap();
            }
            loop {
                if let Some(msg) = rx
                    .try_iter()
                    .find(|msg| msg.starts_with("event: settings\n"))
                {
                    let data = msg.strip_prefix("event: settings\ndata: ").unwrap().trim();
                    let settings: Value = serde_json::from_str(data).unwrap();
                    assert_eq!(settings["eye"], expected["eye"]);
                    assert_eq!(settings["panels"], expected["panels"]);
                    assert_eq!(settings, crate::recording::status(&paths));
                    break;
                }
                assert!(pump(&mut watcher, 1000), "no settings event");
            }
        }
    }

    #[test]
    fn picks_up_revoked_devices() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(&dir.path().join("v"), &dir.path().join("state"));
        ensure_dirs(&paths).unwrap();
        std::fs::write(
            paths.devices(),
            r#"[{"id":"a","name":"a","token_sha256":"2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae","paired_at":0,"last_seen":0}]"#,
        )
        .unwrap();
        let devices = Arc::new(Devices::load(&paths.devices()));
        assert!(devices.check("foo").is_some());
        let library = Arc::new(Library::new(&paths));
        let mut watcher = Watcher::new(&paths, library, Arc::new(Hub::default()), devices.clone()).unwrap();

        crate::config::write_atomic(&paths.devices(), b"[]").unwrap();
        while devices.check("foo").is_some() {
            assert!(pump(&mut watcher, 1000), "devices.json change wasn't picked up");
        }
    }
}
