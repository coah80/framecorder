//! Runs the recorder as its own process and steers it over stdin, so the UI
//! never touches video and a crash in either one can't take down both. With
//! clipping on it stays up the whole time (the replay buffer lives in it),
//! otherwise it runs for one recording at a time.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::settings::Settings;

/// How long a quitting recorder gets to finish its files before we give up on it.
const STOP_GRACE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Recording,
    Clip,
    Screenshot,
}

/// What the recorder says on stdout.
#[derive(Debug, PartialEq)]
pub enum Event {
    /// A recording actually started writing into this file.
    Started(PathBuf),
    Saved { kind: Kind, path: PathBuf, bytes: u64, secs: f64 },
    /// A clip was asked for mid recording; the recording has it anyway.
    ClipWhileRecording,
    Failed { kind: Option<Kind>, message: String },
    Perf { fps: f64, target: u32, gpu_ms: f64 },
    Throttled { celsius: Option<u32>, fps: u32 },
    Hot { celsius: u32, fps: u32 },
    PowerLimit { fps: u32 },
    Cooled { fps: u32 },
}

pub fn parse_event(line: &str) -> Option<Event> {
    let (word, rest) = line.trim_end().split_once(' ')?;
    let kind = |k: &str| match k {
        "recording" => Some(Kind::Recording),
        "clip" => Some(Kind::Clip),
        "screenshot" => Some(Kind::Screenshot),
        _ => None,
    };
    match word {
        "recording" => Some(Event::Started(PathBuf::from(rest))),
        "saved" => {
            let mut parts = rest.splitn(4, ' ');
            let kind = kind(parts.next()?)?;
            let bytes = parts.next()?.parse().ok()?;
            let secs = parts.next()?.parse().ok()?;
            Some(Event::Saved { kind, path: PathBuf::from(parts.next()?), bytes, secs })
        }
        "busy" if rest == "recording" => Some(Event::ClipWhileRecording),
        "perf" => {
            let mut parts = rest.split(' ');
            let (fps, target, gpu_ms) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
            Some(Event::Perf { fps, target, gpu_ms })
        }
        "throttled" => {
            let (temp, fps) = rest.split_once(' ')?;
            let celsius = if temp == "-" { None } else { Some(temp.parse().ok()?) };
            Some(Event::Throttled { celsius, fps: fps.parse().ok()? })
        }
        "hot" => {
            let (celsius, fps) = rest.split_once(' ')?;
            Some(Event::Hot { celsius: celsius.parse().ok()?, fps: fps.parse().ok()? })
        }
        "power" => Some(Event::PowerLimit { fps: rest.parse().ok()? }),
        "cooled" => Some(Event::Cooled { fps: rest.parse().ok()? }),
        "failed" => {
            let (k, message) = rest.split_once(' ').unwrap_or((rest, ""));
            Some(Event::Failed { kind: kind(k), message: message.to_string() })
        }
        _ => None,
    }
}

pub struct Recorder {
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<Event>,
    log: PathBuf,
    /// What it was started with, to tell when settings changed underneath it.
    pub args: Vec<String>,
    pub replay: Option<u32>,
    paused: bool,
    live: bool,
    quitting: Option<Instant>,
}

pub struct KeybindRelease {
    pub armed_at: Instant,
    pub released_at: Option<Instant>,
}

pub enum Screenshot {
    Waiting(Option<KeybindRelease>),
    Saving { buzz: bool },
    Standalone { job: StillCapture, buzz: bool },
}

const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(15);

pub struct StillCapture {
    child: Child,
    started: Instant,
    stderr: File,
}

impl StillCapture {
    fn spawn(command: &mut Command) -> Result<Self> {
        let fd = unsafe { libc::memfd_create(c"screenshot-stderr".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("opening the screenshot log");
        }
        let stderr = unsafe { File::from_raw_fd(fd) };
        let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(stderr.try_clone()?).spawn()?;
        Ok(Self { child, started: Instant::now(), stderr })
    }

    pub fn poll(&mut self) -> Result<bool> {
        match self.child.try_wait()? {
            Some(status) if status.success() => Ok(true),
            Some(_) => {
                let start = self.stderr.metadata()?.len().saturating_sub(16 * 1024);
                self.stderr.seek(SeekFrom::Start(start))?;
                let mut text = Vec::new();
                self.stderr.read_to_end(&mut text)?;
                anyhow::bail!("{}", error_message(&String::from_utf8_lossy(&text)))
            }
            None if self.started.elapsed() >= SCREENSHOT_TIMEOUT => anyhow::bail!("Screenshot timed out"),
            None => Ok(false),
        }
    }
}

impl Drop for StillCapture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Screenshot {
    pub fn waiting(from_keybind: bool) -> Self {
        Self::Waiting(from_keybind.then(|| KeybindRelease {
            armed_at: Instant::now(),
            released_at: None,
        }))
    }

    pub fn standalone(settings: &Settings, panel: bool, path: PathBuf, buzz: bool) -> Result<Self> {
        let exe = std::env::current_exe()?.with_file_name("framecorder");
        let mut command = Command::new(exe);
        command.args(settings.recorder_args(panel)).arg("--screenshot").arg(path);
        StillCapture::spawn(&mut command).map(|job| Self::Standalone { job, buzz })
    }

    pub fn saving(&self) -> bool {
        matches!(self, Self::Saving { .. })
    }

    pub fn buzz_on_save(&self) -> bool {
        matches!(self, Self::Saving { buzz: true } | Self::Standalone { buzz: true, .. })
    }
}

fn error_message(text: &str) -> String {
    let line = text.lines().rev().find(|l| l.contains("ERROR"))
        .or_else(|| text.lines().last()).unwrap_or("the recorder stopped unexpectedly");
    line.split_once("] ").map_or(line, |(_, m)| m).trim().to_string()
}

impl Recorder {
    pub fn stale(&self, settings: &Settings, panel: bool) -> bool {
        self.replay != settings.clipping() || self.args != settings.recorder_args(panel)
    }

    pub fn start(settings: &Settings, panel: bool) -> Result<Self> {
        if let Ok(folder) = settings.folder() {
            super::settings::finish_leftovers(&folder);
        }
        Self::spawn(settings.recorder_args(panel), settings.clipping(), !settings.record_tab, "recorder")
    }

    pub fn start_view(view: &str, args: Vec<String>, paused: bool) -> Result<Self> {
        Self::spawn(args, None, paused, &format!("recorder-{view}"))
    }

    fn spawn(args: Vec<String>, replay: Option<u32>, paused: bool, log_name: &str) -> Result<Self> {
        let exe = std::env::current_exe()?.with_file_name("framecorder");
        let log = log_path(log_name)?;
        let log_file = File::create(&log).with_context(|| format!("creating {}", log.display()))?;

        let mut cmd = Command::new(&exe);
        if let Some(secs) = replay {
            cmd.args(["--replay", &secs.to_string()]);
        }
        cmd.args(&args).arg("--control");
        if paused {
            cmd.arg("--start-paused");
        }
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(log_file).env("RUST_LOG", "info");
        unsafe {
            cmd.pre_exec(|| {
                // If the UI dies, the recorder still finishes its files.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGINT);
                Ok(())
            });
        }
        let mut child = cmd.spawn().with_context(|| format!("starting {}", exe.display()))?;
        log::info!("recorder started (pid {}, clipping {:?})", child.id(), replay);

        let (tx, events) = mpsc::channel();
        let stdout = child.stdout.take().context("no stdout from the recorder")?;
        std::thread::Builder::new().name("recorder-events".into()).spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                match parse_event(&line) {
                    Some(e) => {
                        if tx.send(e).is_err() {
                            break;
                        }
                    }
                    None => log::debug!("recorder said: {line}"),
                }
            }
        })?;

        Ok(Self { stdin: child.stdin.take(), child, events, log, args, replay, paused, live: false, quitting: None })
    }

    fn send(&mut self, line: &str) -> bool {
        let ok = self.stdin.as_mut().is_some_and(|s| writeln!(s, "{line}").and_then(|_| s.flush()).is_ok());
        if !ok {
            log::warn!("couldn't tell the recorder to {line}");
        }
        ok
    }

    pub fn set_paused(&mut self, paused: bool) {
        if paused != self.paused && self.quitting.is_none() {
            self.paused = paused;
            self.send(if paused { "pause" } else { "resume" });
        }
    }

    pub fn set_live(&mut self, enabled: bool) {
        if self.live == enabled {
            return;
        }
        self.live = enabled;
        if let Some(path) = super::remote::live_socket() {
            self.send(&if enabled { format!("live {}", path.display()) } else { "live".into() });
        }
    }

    pub fn keyframe(&mut self) {
        self.send("keyframe");
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn record(&mut self, path: &Path) {
        self.send(&format!("record {}", path.display()));
    }

    pub fn screenshot(&mut self, path: &Path) -> Result<()> {
        anyhow::ensure!(self.send(&format!("screenshot {}", path.display())), "Recorder stopped");
        Ok(())
    }

    pub fn stop_record(&mut self) {
        self.send("stop-record");
    }

    /// Saves what's in the replay buffer into `path`.
    pub fn clip(&mut self, path: &Path) {
        let secs = self.replay.unwrap_or_default();
        self.send(&format!("clip {secs} {}", path.display()));
    }

    /// Asks it to wrap up and exit; anything being written gets finished.
    pub fn quit(&mut self) {
        if self.quitting.is_none() {
            self.send("quit");
            self.stdin = None;
            self.quitting = Some(Instant::now());
        }
    }

    pub fn quitting(&self) -> bool {
        self.quitting.is_some()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn events(&mut self) -> Vec<Event> {
        self.events.try_iter().collect()
    }

    /// Whether it has exited: Ok when it was asked to, Err with its last
    /// complaint otherwise.
    pub fn exited(&mut self) -> Option<std::result::Result<(), String>> {
        if self.quitting.is_some_and(|s| s.elapsed() > STOP_GRACE) {
            log::warn!("recorder didn't stop in time, killing it");
            let _ = self.child.kill();
        }
        let status = match self.child.try_wait() {
            Ok(Some(status)) => status,
            Ok(None) => return None,
            Err(e) => return Some(Err(format!("lost track of the recorder: {e}"))),
        };
        if status.success() && self.quitting.is_some() {
            return Some(Ok(()));
        }
        if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
            return Some(Err(format!("The recorder was killed (signal {sig})")));
        }
        Some(Err(self.last_error()))
    }

    /// What it cost, from the recorder's perf summary line, shortened for the
    /// tab: "cpu 4.1% · gpu 2.3%".
    pub fn cost(&self) -> Option<String> {
        let text = std::fs::read_to_string(&self.log).ok()?;
        let line = text.lines().rev().find(|l| l.contains("perf summary:"))?;
        let pick = |key: &str| {
            let rest = &line[line.find(key)? + key.len()..];
            Some(rest.split_whitespace().next()?.trim_end_matches(',').to_string())
        };
        Some(format!("cpu {} · gpu {}", pick("recorder cpu ")?, pick("gpu ")?))
    }

    /// The recorder's last complaint, for showing in the UI.
    fn last_error(&self) -> String {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        error_message(&text)
    }

    /// Stops and waits, for when the UI itself is shutting down.
    pub fn finish(mut self) {
        self.quit();
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).context("HOME isn't set")
}

fn log_path(name: &str) -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .map_or_else(|| home().map(|h| h.join(".local/state")), Ok)?
        .join("framecorder");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{name}.log")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_recorder(settings: &Settings) -> (Recorder, mpsc::Sender<Event>) {
        let mut child = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (tx, events) = mpsc::channel();
        let recorder = Recorder {
            stdin: child.stdin.take(),
            child,
            events,
            log: PathBuf::new(),
            args: settings.recorder_args(false),
            replay: settings.clipping(),
            paused: false,
            live: false,
            quitting: None,
        };
        (recorder, tx)
    }

    #[test]
    fn recording_clock_and_saved_note_follow_the_recorder() {
        let mut observed = Vec::new();
        for paused in [true, false] {
            let settings = Settings { onboarded: true, ..Settings::default() };
            let mut app = super::super::App::new(settings.clone(), false, false);
            let (mut recorder, events) = test_recorder(&settings);
            recorder.paused = paused;
            app.recorder = Some(recorder);
            app.toggle_recording();
            let running = app.recording.as_ref().unwrap().running_since.is_some();
            events.send(parse_event("saved recording 100 7.0 /tmp/test.mp4").unwrap()).unwrap();
            app.check_recorder();
            let mut recorder = app.recorder.take().unwrap();
            recorder.quit();
            recorder.child.wait_with_output().unwrap();
            observed.push((running, app.recording.is_none(), app.note.as_ref().unwrap().0.contains("00:00:07")));
        }
        assert_eq!(observed, [(false, true, true), (true, true, true)]);
    }

    #[test]
    fn promo_footage_wraps_up_when_the_recording_stops() {
        let settings = Settings { onboarded: true, ..Settings::default() };
        let mut app = super::super::App::new(settings.clone(), false, false);
        let (recorder, _events) = test_recorder(&settings);
        app.recorder = Some(recorder);
        app.toggle_recording();
        let (view, _view_events) = test_recorder(&settings);
        app.extras.push(("panels", view));
        app.auto_pause(true);
        app.toggle_recording();
        let (_, view) = app.extras.pop().unwrap();
        let mut recorder = app.recorder.take().unwrap();
        recorder.stdin = None;
        recorder.child.wait_with_output().unwrap();
        assert_eq!(view.child.wait_with_output().unwrap().stdout, b"pause\nquit\n");
    }

    #[test]
    fn live_keeps_capture_until_the_last_viewer_leaves() {
        let settings = Settings { onboarded: true, clips: false, ..Settings::default() };
        let mut app = super::super::App::new(settings.clone(), false, false);
        let (recorder, _events) = test_recorder(&settings);
        app.recorder = Some(recorder);
        app.live_viewers = 1;
        app.check_recorder();
        assert!(!app.recorder.as_ref().unwrap().quitting());
        assert!(app.recording.is_none());
        app.live_viewers = 0;
        app.check_recorder();
        let mut recorder = app.recorder.take().unwrap();
        assert!(recorder.quitting());
        recorder.stdin = None;
        let output = recorder.child.wait_with_output().unwrap();
        assert!(output.stdout.starts_with(b"live "));
        assert!(output.stdout.ends_with(b"live\nquit\n"));
    }

    #[test]
    fn remote_record_retries_until_the_old_recorder_has_stopped() {
        let settings = Settings { onboarded: true, ..Settings::default() };
        let mut app = super::super::App::new(settings.clone(), false, false);
        let (mut recorder, _) = test_recorder(&settings);
        recorder.args = vec!["previous settings".into()];
        app.recorder = Some(recorder);
        let result = app.handle_remote(super::super::remote::Command::Record, "a phone");
        let mut recorder = app.recorder.take().unwrap();
        recorder.stdin = None;
        let output = recorder.child.wait_with_output().unwrap();
        assert!(result.contains("try Record again"), "{result}");
        assert!(app.recording.is_none());
        assert_eq!(output.stdout, b"quit\n");
    }

    #[test]
    fn standalone_screenshot_is_reaped_on_timeout_and_shutdown() {
        for timeout in [true, false] {
            let mut app = super::super::App::new(Settings::default(), false, false);
            let mut job = StillCapture::spawn(Command::new("sleep").arg("60")).unwrap();
            let pid = job.child.id() as libc::pid_t;
            if timeout {
                job.started -= SCREENSHOT_TIMEOUT;
            }
            app.screenshot = Some(Screenshot::Standalone { job, buzz: true });
            app.check_screenshot(false);
            if timeout {
                assert!(app.screenshot.is_none());
                assert_eq!(app.note, Some(("Screenshot timed out".into(), false)));
            } else {
                assert!(app.screenshot.is_some());
                drop(app);
            }
            assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) }, -1);
            assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
        }
    }

    #[test]
    fn screenshot_waits_for_the_tab_without_restarting_the_recording() {
        let settings = Settings { onboarded: true, clips: false, record_tab: false, ..Settings::default() };
        let mut app = super::super::App::new(settings.clone(), true, false);
        let (recorder, events) = test_recorder(&settings);
        app.recorder = Some(recorder);
        app.toggle_recording();
        app.auto_pause(true);
        app.request_screenshot(false);
        app.check_screenshot(false);
        assert!(matches!(app.screenshot, Some(Screenshot::Waiting(_))));
        app.auto_pause(false);
        app.check_screenshot(false);
        assert!(matches!(app.screenshot, Some(Screenshot::Waiting(_))));
        app.tab_hidden_at = Some(Instant::now() - super::super::RESUME_DELAY);
        app.auto_pause(false);
        app.check_screenshot(false);
        events.send(parse_event("saved screenshot 512 0 /tmp/a b.png").unwrap()).unwrap();
        app.check_recorder();
        assert_eq!(app.buzz, Some(Kind::Screenshot));
        assert!(app.screenshot.is_none());
        assert!(app.recording.as_ref().unwrap().running_since.is_some());
        let mut recorder = app.recorder.take().unwrap();
        recorder.stdin = None;
        let output = String::from_utf8(recorder.child.wait_with_output().unwrap().stdout).unwrap();
        assert!(output.contains("\npause\nresume\nscreenshot "));
        assert!(output.contains("/screenshots/") && output.ends_with(".png\n"));
    }

    #[test]
    fn screenshot_hides_active_toast_and_waits_before_capturing() {
        let settings = Settings { onboarded: true, clips: false, record_tab: true, ..Settings::default() };
        let mut app = super::super::App::new(settings.clone(), true, false);
        let (recorder, _events) = test_recorder(&settings);
        app.recorder = Some(recorder);
        app.toast_until = Some(Instant::now() + super::super::TOAST_FOR);
        app.request_screenshot(false);
        assert!(app.toast_until.is_none());
        assert!(app.toast_hidden_at.is_some());
        app.check_screenshot(false);
        assert!(matches!(app.screenshot, Some(Screenshot::Waiting(None))));
        app.toast_hidden_at = Some(Instant::now() - super::super::TOAST_HIDE_DELAY);
        app.check_screenshot(false);
        assert!(matches!(app.screenshot, Some(Screenshot::Saving { buzz: true })));
        let mut recorder = app.recorder.take().unwrap();
        recorder.stdin = None;
        let output = String::from_utf8(recorder.child.wait_with_output().unwrap().stdout).unwrap();
        assert!(output.starts_with("screenshot "));
        assert!(output.contains("/screenshots/") && output.ends_with(".png\n"));
    }

    #[test]
    fn keybind_screenshot_waits_for_release_and_ring_clear_without_double_buzz() {
        let settings = Settings { onboarded: true, clips: false, record_tab: true, ..Settings::default() };
        let mut app = super::super::App::new(settings.clone(), true, false);
        let (recorder, events) = test_recorder(&settings);
        app.recorder = Some(recorder);
        app.request_screenshot(true);
        assert_eq!(app.buzz, Some(Kind::Screenshot));
        app.buzz = None;
        app.check_screenshot(true);
        assert!(matches!(app.screenshot, Some(Screenshot::Waiting(Some(KeybindRelease { released_at: None, .. })))));
        app.check_screenshot(false);
        assert!(matches!(app.screenshot, Some(Screenshot::Waiting(Some(KeybindRelease { released_at: Some(_), .. })))));
        if let Some(Screenshot::Waiting(Some(wait))) = &mut app.screenshot {
            wait.released_at = Some(Instant::now() - super::super::RING_CLEAR_DELAY);
        }
        app.check_screenshot(false);
        assert!(matches!(app.screenshot, Some(Screenshot::Saving { buzz: false })));
        events.send(parse_event("saved screenshot 512 0 /tmp/a.png").unwrap()).unwrap();
        app.check_recorder();
        assert!(app.screenshot.is_none());
        assert_eq!(app.toast, Some(("Screenshot saved".into(), true)));
        assert_eq!(app.buzz, None);
        let mut recorder = app.recorder.take().unwrap();
        recorder.stdin = None;
        let output = String::from_utf8(recorder.child.wait_with_output().unwrap().stdout).unwrap();
        assert!(output.starts_with("screenshot "));

        let mut app = super::super::App::new(settings.clone(), true, false);
        let (recorder, _events) = test_recorder(&settings);
        app.recorder = Some(recorder);
        app.request_screenshot(true);
        if let Some(Screenshot::Waiting(Some(wait))) = &mut app.screenshot {
            wait.armed_at -= super::super::RELEASE_TIMEOUT;
        }
        app.check_screenshot(true);
        assert!(matches!(app.screenshot, Some(Screenshot::Saving { buzz: false })));
        let mut recorder = app.recorder.take().unwrap();
        recorder.stdin = None;
        let output = String::from_utf8(recorder.child.wait_with_output().unwrap().stdout).unwrap();
        assert!(output.starts_with("screenshot "));
    }

    #[test]
    fn parses_what_the_recorder_says() {
        assert_eq!(parse_event("recording /home/a/x.mp4"), Some(Event::Started("/home/a/x.mp4".into())));
        assert_eq!(
            parse_event("saved clip 1234 30.5 /home/a/b c.mp4\n"),
            Some(Event::Saved { kind: Kind::Clip, path: "/home/a/b c.mp4".into(), bytes: 1234, secs: 30.5 })
        );
        assert_eq!(
            parse_event("failed recording no video was recorded"),
            Some(Event::Failed { kind: Some(Kind::Recording), message: "no video was recorded".into() })
        );
        assert_eq!(
            parse_event("failed command bad clip length"),
            Some(Event::Failed { kind: None, message: "bad clip length".into() })
        );
        assert_eq!(parse_event("busy recording"), Some(Event::ClipWhileRecording));
        assert_eq!(parse_event("perf 71.5 72 4.44"), Some(Event::Perf { fps: 71.5, target: 72, gpu_ms: 4.44 }));
        assert_eq!(parse_event("throttled 96 45"), Some(Event::Throttled { celsius: Some(96), fps: 45 }));
        assert_eq!(parse_event("throttled - 45"), Some(Event::Throttled { celsius: None, fps: 45 }));
        assert_eq!(parse_event("hot 95 45"), Some(Event::Hot { celsius: 95, fps: 45 }));
        assert_eq!(parse_event("power 45"), Some(Event::PowerLimit { fps: 45 }));
        assert_eq!(parse_event("cooled 90"), Some(Event::Cooled { fps: 90 }));
        assert_eq!(parse_event("hello"), None);
    }
}
