mod support;

use framecorder_app_lib::core::api::{Client, Recording, RecordingPatch, RemoteClip};
use serde_json::json;

const SETTINGS: &str = r#"{"shape":"wide","quality":"standard","fps":"auto","game_audio":true,"mic":false,"clips":true,"clip":30,"eye":"right","panels":false}"#;

#[tokio::test]
async fn identity_partial_settings_and_unpair_use_the_wire_contract() {
    let (addr, fp, rx, task) = support::server(vec![
        (200, "application/json", json!({"name":"frame","version":1,"fingerprint":"unused"}).to_string()),
        (200, "application/json", r#"{"token":"t","device_id":"d"}"#.into()),
        (200, "application/json", SETTINGS.into()),
        (200, "application/json", SETTINGS.into()),
        (200, "text/event-stream", format!("event: settings\ndata: {SETTINGS}\n\n")),
        (200, "video/mp4", "video".into()),
        (204, "application/json", String::new()),
    ]);
    let client = Client::pinned(&addr, &fp, "desktop/9.8.7").unwrap().with_token("token");
    client.hello().await.unwrap();
    client.pair("123456", "test").await.unwrap();
    let recording = client.recording().await.unwrap().unwrap();
    assert_eq!(recording.eye.as_deref(), Some("right"));
    assert_eq!(recording.panels, Some(false));
    client.set_recording(&RecordingPatch { mic: Some(false), ..Default::default() }).await.unwrap();
    let event = client.events().await.unwrap().next().await.unwrap();
    assert_eq!(event.event, "settings");
    assert_eq!(serde_json::from_str::<Recording>(&event.data).unwrap(), recording);
    let dir = tempfile::tempdir().unwrap();
    let clip = RemoteClip { id: "r-test".into(), kind: "recording".into(), name: "test.mp4".into(), size: 5, duration_s: None, created: 0 };
    client.download(&clip, &dir.path().join("test.part"), |_, _| {}).await.unwrap();
    client.unpair().await.unwrap();
    task.join().unwrap();
    let requests: Vec<_> = rx.try_iter().collect();
    assert_eq!(requests.len(), 7);
    for request in &requests {
        assert!(request.headers.iter().any(|h| h == "x-framecorder-app: desktop/9.8.7"));
        assert!(request.headers.iter().any(|h| h == "authorization: bearer token"));
    }
    assert!(requests[3].line.starts_with("PATCH /recording "));
    assert_eq!(serde_json::from_str::<serde_json::Value>(&requests[3].body).unwrap(), json!({"mic":false}));
    assert!(requests[6].line.starts_with("DELETE /pair "));
}

#[tokio::test]
async fn update_channels_are_optional_and_switch_over_the_paired_connection() {
    let (addr, fp, rx, task) = support::server(vec![
        (200, "application/json", json!({"installed":"0.2.1","available":false}).to_string()),
        (202, "application/json", json!({"started":true,"channel":"nightly"}).to_string()),
        (200, "application/json", json!({"installed":"0.2.1","available":true,"channel":"nightly","updating":true}).to_string()),
    ]);
    let client = Client::pinned(&addr, &fp, "desktop/test").unwrap().with_token("token");
    assert_eq!(client.update_status().await.unwrap().unwrap().channel, None);
    client.set_update_channel("nightly").await.unwrap();
    let status = client.update_status().await.unwrap().unwrap();
    assert_eq!(status.channel.as_deref(), Some("nightly"));
    assert!(status.updating);
    task.join().unwrap();
    let req = rx.try_iter().nth(1).unwrap();
    assert!(req.line.starts_with("POST /update/channel "));
    assert!(req.headers.iter().any(|h| h == "authorization: bearer token"));
    assert_eq!(serde_json::from_str::<serde_json::Value>(&req.body).unwrap(), json!({"channel":"nightly"}));
}

#[test]
fn older_recording_settings_keep_unknown_capabilities_optional() {
    let old = r#"{"shape":"wide","quality":"standard","fps":"auto","game_audio":true,"mic":true,"clips":false,"clip":30}"#;
    let recording: Recording = serde_json::from_str(old).unwrap();
    assert_eq!(recording.eye, None);
    assert_eq!(recording.panels, None);
    for eye in ["left", "right", "both", "future"] {
        let value = json!({"shape":"wide", "quality":"high", "fps":"auto",
            "game_audio":true, "mic":true, "clips":true, "clip":30, "eye":eye});
        let recording: Recording = serde_json::from_value(value).unwrap();
        assert_eq!(recording.eye.as_deref(), Some(eye));
    }
}

struct Quiet;
impl framecorder_app_lib::core::engine::Listener for Quiet {
    fn status(&self, _: &framecorder_app_lib::core::engine::Status) {}
    fn progress(&self, _: &framecorder_app_lib::core::engine::Progress) {}
    fn synced(&self, _: &framecorder_app_lib::core::store::Entry) {}
}

#[tokio::test]
async fn unpair_forgets_locally_even_when_the_headset_is_older() {
    use framecorder_app_lib::core::{
        engine::{DirSink, Engine, Forgot},
        store::{Host, Hosts},
    };
    use std::sync::Arc;
    for (status, expected) in [(204, Forgot::Both), (404, Forgot::LocalOnly)] {
        let (addr, fp, rx, task) = support::server(vec![(status, "application/json", String::new())]);
        let dir = tempfile::tempdir().unwrap();
        Hosts::load(dir.path())
            .upsert(Host { fingerprint: fp.clone(), name: "frame".into(), addr, token: "t".into(), device_id: "d".into(), paired_at: 0 })
            .unwrap();
        let engine = Engine::new(
            tokio::runtime::Handle::current(),
            dir.path(),
            Arc::new(DirSink::new(dir.path().join("videos"))),
            Arc::new(Quiet),
            "test",
            "desktop/test".into(),
        );
        assert_eq!(engine.unpair(&fp).await.unwrap(), expected);
        assert!(engine.hosts().is_empty());
        assert!(Hosts::load(dir.path()).list().is_empty());
        assert!(rx.recv().unwrap().line.starts_with("DELETE /pair "));
        task.join().unwrap();
    }
}

struct SettingsEvents(tokio::sync::mpsc::UnboundedSender<(String, Recording)>);
impl framecorder_app_lib::core::engine::Listener for SettingsEvents {
    fn status(&self, _: &framecorder_app_lib::core::engine::Status) {}
    fn progress(&self, _: &framecorder_app_lib::core::engine::Progress) {}
    fn synced(&self, _: &framecorder_app_lib::core::store::Entry) {}
    fn recording(&self, host: &str, settings: &Recording) {
        self.0.send((host.into(), settings.clone())).unwrap();
    }
}

#[tokio::test]
async fn engine_delivers_settings_events_and_stops_its_session() {
    use framecorder_app_lib::core::{
        engine::{DirSink, Engine},
        store::{Host, Hosts},
    };
    use std::sync::Arc;
    let (addr, fp, _requests, task) = support::server(vec![
        (200, "application/json", json!({"name":"frame","version":1,"fingerprint":"unused"}).to_string()),
        (200, "text/event-stream", format!("event: settings\ndata: {SETTINGS}\n\n")),
        (200, "application/json", "[]".into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    Hosts::load(dir.path())
        .upsert(Host { fingerprint: fp.clone(), name: "frame".into(), addr, token: "t".into(), device_id: "d".into(), paired_at: 0 })
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Engine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        Arc::new(DirSink::new(dir.path().join("videos"))),
        Arc::new(SettingsEvents(tx)),
        "test",
        "desktop/test".into(),
    );
    engine.start_all();
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv()).await;
    engine.stop().await;
    task.join().unwrap();
    let (host, settings) = result.unwrap().unwrap();
    assert_eq!(host, fp);
    assert_eq!(settings.eye.as_deref(), Some("right"));
    assert_eq!(settings.panels, Some(false));
}

struct UpdateEvents(tokio::sync::mpsc::UnboundedSender<framecorder_app_lib::core::api::UpdateStatus>);
impl framecorder_app_lib::core::engine::Listener for UpdateEvents {
    fn status(&self, status: &framecorder_app_lib::core::engine::Status) {
        if let Some(update) = &status.update {
            let _ = self.0.send(update.clone());
        }
    }
    fn progress(&self, _: &framecorder_app_lib::core::engine::Progress) {}
    fn synced(&self, _: &framecorder_app_lib::core::store::Entry) {}
}

#[tokio::test(flavor = "current_thread")]
async fn failed_update_check_retries_the_requested_update_promptly() {
    use framecorder_app_lib::core::{
        engine::{DirSink, Engine},
        store::{Host, Hosts},
    };
    use std::sync::Arc;
    let hello = json!({"name":"frame","version":1,"fingerprint":"unused"}).to_string();
    let (saw_tx, saw_rx) = tokio::sync::oneshot::channel();
    let mut saw_tx = Some(saw_tx);
    let (addr, fp, requests, task) = support::server_with_hook(
        vec![
            (200, "application/json", hello.clone()),
            (204, "application/json", String::new()),
            (200, "application/json", hello),
            (200, "text/event-stream", ": keepalive\n\n".into()),
            (200, "application/json", "[]".into()),
            (502, "application/json", r#"{"error":"release check failed"}"#.into()),
            (200, "application/json", r#"{"installed":"0.2.0","latest":null,"available":false,"updating":false}"#.into()),
        ],
        move |line| {
            if line.starts_with("GET /update ") {
                if let Some(tx) = saw_tx.take() {
                    let _ = tx.send(());
                }
            }
        },
    );
    let dir = tempfile::tempdir().unwrap();
    Hosts::load(dir.path())
        .upsert(Host {
            fingerprint: fp.clone(),
            name: "frame".into(),
            addr: addr.clone(),
            token: "t".into(),
            device_id: "d".into(),
            paired_at: 0,
        })
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Engine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        Arc::new(DirSink::new(dir.path().join("videos"))),
        Arc::new(UpdateEvents(tx)),
        "test",
        "desktop/test".into(),
    );
    engine.start_update(&fp).await.unwrap();
    engine.start_all();
    saw_rx.await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(4)).await;
    tokio::time::resume();
    let result = tokio::time::timeout(std::time::Duration::from_secs(6), rx.recv()).await;
    engine.stop().await;
    if result.is_err() {
        let client = Client::pinned(&addr, &fp, "desktop/test").unwrap();
        let _ = client.update_status().await;
    }
    task.join().unwrap();
    let update = result.expect("a failed update check must retry in four seconds").unwrap();
    assert_eq!(update.installed, "0.2.0");
    assert!(!update.updating);
    let requests: Vec<_> = requests.try_iter().collect();
    assert_eq!(requests.iter().filter(|r| r.line.starts_with("GET /update ")).count(), 2);
}

struct PauseEvents {
    synced: tokio::sync::mpsc::UnboundedSender<framecorder_app_lib::core::store::Entry>,
    paused: tokio::sync::mpsc::UnboundedSender<Option<String>>,
}

impl framecorder_app_lib::core::engine::Listener for PauseEvents {
    fn status(&self, _: &framecorder_app_lib::core::engine::Status) {}
    fn progress(&self, _: &framecorder_app_lib::core::engine::Progress) {}
    fn synced(&self, entry: &framecorder_app_lib::core::store::Entry) {
        let _ = self.synced.send(entry.clone());
    }
    fn downloads_paused(&self, reason: Option<&str>) {
        let _ = self.paused.send(reason.map(str::to_string));
    }
}

#[tokio::test]
async fn missing_custom_folder_pauses_without_recreating_and_resumes_into_new_folder() {
    use framecorder_app_lib::core::{
        engine::{DirSink, Engine, State},
        store::{Host, Hosts},
    };
    use std::sync::Arc;
    use std::time::Duration;

    let hello = json!({"name":"frame","version":1,"fingerprint":"unused"}).to_string();
    let clip = json!([{"id":"c-1","kind":"clip","name":"clip1.mp4","size":5,"duration_s":2.0,"created":100}]).to_string();
    let (addr, fp, requests, task) = support::server(vec![
        (200, "application/json", hello),
        (200, "text/event-stream", ": keepalive\n\n".into()),
        (200, "application/json", clip),
        (404, "application/json", "{}".into()),
        (200, "video/mp4", "hello".into()),
        (403, "application/json", r#"{"error":"delete off"}"#.into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("unplugged/vr");
    let replacement = dir.path().join("other-drive");
    std::fs::create_dir_all(&replacement).unwrap();

    Hosts::load(dir.path())
        .upsert(Host { fingerprint: fp.clone(), name: "frame".into(), addr, token: "t".into(), device_id: "d".into(), paired_at: 0 })
        .unwrap();

    let (synced_tx, mut synced_rx) = tokio::sync::mpsc::unbounded_channel();
    let (paused_tx, mut paused_rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = Arc::new(DirSink::managed(missing.clone(), true));
    let engine = Engine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        sink.clone(),
        Arc::new(PauseEvents { synced: synced_tx, paused: paused_tx }),
        "test",
        "desktop/test".into(),
    );
    engine.start_all();

    let reason = tokio::time::timeout(Duration::from_secs(2), paused_rx.recv()).await.unwrap().unwrap();
    assert!(reason.is_some());
    assert!(!missing.exists());
    assert_eq!(engine.statuses()[0].state, State::Connected);
    assert!(engine.downloads_paused());

    sink.set_root(replacement.clone(), true);
    engine.resume_downloads();

    let resumed = tokio::time::timeout(Duration::from_secs(2), paused_rx.recv()).await.unwrap().unwrap();
    assert_eq!(resumed, None);

    let entry = tokio::time::timeout(Duration::from_secs(2), synced_rx.recv()).await.unwrap().unwrap();
    assert_eq!(entry.location, replacement.join("clips/clip1.mp4").to_string_lossy());
    assert_eq!(std::fs::read(&entry.location).unwrap(), b"hello");
    assert!(!missing.exists());

    let seen = tokio::task::spawn_blocking(move || {
        (0..6).map(|_| requests.recv_timeout(Duration::from_secs(2)).unwrap()).collect::<Vec<_>>()
    })
    .await
    .unwrap();
    assert!(seen.iter().any(|r| r.line.starts_with("GET /clips/c-1/file ")));
    assert!(seen.iter().any(|r| r.line.starts_with("DELETE /clips/c-1 ")));

    engine.stop().await;
    task.join().unwrap();
}

#[tokio::test]
async fn folder_deleted_mid_http_request_pauses_without_recreating() {
    use framecorder_app_lib::core::{
        engine::{DirSink, Engine, State},
        store::{Host, Hosts},
    };
    use std::sync::Arc;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let custom = dir.path().join("removable/vr");
    let replacement = dir.path().join("healthy");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::create_dir_all(&replacement).unwrap();

    let remove_custom = custom.clone();
    let hello = json!({"name":"frame","version":1,"fingerprint":"unused"}).to_string();
    let clip = json!([{"id":"c-1","kind":"clip","name":"clip1.mp4","size":5,"duration_s":2.0,"created":100}]).to_string();
    let (addr, fp, requests, task) = support::server_with_hook(
        vec![
            (200, "application/json", hello),
            (200, "text/event-stream", ": keepalive\n\n".into()),
            (200, "application/json", clip),
            (404, "application/json", "{}".into()),
            (200, "video/mp4", "hello".into()),
            (200, "video/mp4", "hello".into()),
            (403, "application/json", r#"{"error":"delete off"}"#.into()),
        ],
        move |line| {
            if line.starts_with("GET /clips/c-1/file ") && remove_custom.exists() {
                let _ = std::fs::remove_dir_all(&remove_custom);
            }
        },
    );

    Hosts::load(dir.path())
        .upsert(Host { fingerprint: fp.clone(), name: "frame".into(), addr, token: "t".into(), device_id: "d".into(), paired_at: 0 })
        .unwrap();

    let (synced_tx, mut synced_rx) = tokio::sync::mpsc::unbounded_channel();
    let (paused_tx, mut paused_rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = Arc::new(DirSink::managed(custom.clone(), true));
    let engine = Engine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        sink.clone(),
        Arc::new(PauseEvents { synced: synced_tx, paused: paused_tx }),
        "test",
        "desktop/test".into(),
    );
    engine.start_all();

    let reason = tokio::time::timeout(Duration::from_secs(2), paused_rx.recv()).await.unwrap().unwrap();
    assert_eq!(reason.as_deref(), Some("folder not found"));
    assert!(!custom.exists());
    assert_eq!(engine.statuses()[0].state, State::Connected);
    assert!(synced_rx.try_recv().is_err());

    sink.set_root(replacement.clone(), true);
    engine.resume_downloads();

    let entry = tokio::time::timeout(Duration::from_secs(2), synced_rx.recv()).await.unwrap().unwrap();
    assert_eq!(entry.location, replacement.join("clips/clip1.mp4").to_string_lossy());
    assert_eq!(std::fs::read(&entry.location).unwrap(), b"hello");
    assert!(!custom.exists());

    let seen = tokio::task::spawn_blocking(move || {
        (0..7).map(|_| requests.recv_timeout(Duration::from_secs(2)).unwrap()).collect::<Vec<_>>()
    })
    .await
    .unwrap();
    assert_eq!(seen.iter().filter(|r| r.line.starts_with("GET /clips/c-1/file ")).count(), 2);
    assert_eq!(seen.iter().filter(|r| r.line.starts_with("DELETE /clips/c-1 ")).count(), 1);

    engine.stop().await;
    task.join().unwrap();
}

#[tokio::test]
async fn folder_switch_mid_transfer_retries_in_new_folder_without_pausing() {
    use framecorder_app_lib::core::{
        engine::{DirSink, Engine},
        store::{Host, Hosts},
    };
    use std::sync::Arc;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let old_root = dir.path().join("old-drive");
    let new_root = dir.path().join("new-drive");
    std::fs::create_dir_all(&old_root).unwrap();
    std::fs::create_dir_all(&new_root).unwrap();

    let sink = Arc::new(DirSink::managed(old_root.clone(), true));
    let hook_sink = sink.clone();
    let hook_old = old_root.clone();
    let hook_new = new_root.clone();
    let hello = json!({"name":"frame","version":1,"fingerprint":"unused"}).to_string();
    let clip = json!([{"id":"c-1","kind":"clip","name":"clip1.mp4","size":5,"duration_s":2.0,"created":100}]).to_string();
    let (addr, fp, requests, task) = support::server_with_hook(
        vec![
            (200, "application/json", hello),
            (200, "text/event-stream", ": keepalive\n\n".into()),
            (200, "application/json", clip),
            (404, "application/json", "{}".into()),
            (200, "video/mp4", "hello".into()),
            (200, "video/mp4", "hello".into()),
            (403, "application/json", r#"{"error":"delete off"}"#.into()),
        ],
        move |line| {
            if line.starts_with("GET /clips/c-1/file ") && hook_old.exists() {
                hook_sink.set_root(hook_new.clone(), true);
                let _ = std::fs::remove_dir_all(&hook_old);
            }
        },
    );

    Hosts::load(dir.path())
        .upsert(Host { fingerprint: fp.clone(), name: "frame".into(), addr, token: "t".into(), device_id: "d".into(), paired_at: 0 })
        .unwrap();

    let (synced_tx, mut synced_rx) = tokio::sync::mpsc::unbounded_channel();
    let (paused_tx, mut paused_rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Engine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        sink.clone(),
        Arc::new(PauseEvents { synced: synced_tx, paused: paused_tx }),
        "test",
        "desktop/test".into(),
    );
    engine.start_all();

    let entry = tokio::time::timeout(Duration::from_secs(2), synced_rx.recv()).await.unwrap().unwrap();
    assert_eq!(entry.location, new_root.join("clips/clip1.mp4").to_string_lossy());
    assert_eq!(std::fs::read(&entry.location).unwrap(), b"hello");
    assert!(!old_root.exists());
    assert!(!engine.downloads_paused());
    assert!(paused_rx.try_recv().is_err());

    let _ = tokio::task::spawn_blocking(move || {
        (0..7).map(|_| requests.recv_timeout(Duration::from_secs(2)).unwrap()).collect::<Vec<_>>()
    })
    .await
    .unwrap();

    engine.stop().await;
    task.join().unwrap();
}
