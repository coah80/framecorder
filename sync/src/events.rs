//! Fans library changes out to every open /events stream.

use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

use crate::library::{Change, Clip};

/// How many events a slow listener may fall behind before we drop it. It
/// reconnects and diffs /clips, so nothing's lost.
const BACKLOG: usize = 64;

#[derive(Default)]
pub struct Hub {
    subs: Mutex<Vec<Subscriber>>,
}

struct Subscriber {
    device: String,
    screenshots: bool,
    tx: SyncSender<Arc<str>>,
}

impl Hub {
    /// One stream per device. A new one replaces the old, which then ends,
    /// so a phone that roamed off and back doesn't leave a dead one behind.
    pub fn subscribe(&self, device: &str, screenshots: bool) -> Receiver<Arc<str>> {
        let (tx, rx) = sync_channel(BACKLOG);
        let mut subs = self.subs.lock().unwrap();
        subs.retain(|s| s.device != device);
        subs.push(Subscriber { device: device.into(), screenshots, tx });
        rx
    }

    #[cfg(test)]
    pub fn listeners(&self) -> usize {
        self.subs.lock().unwrap().len()
    }

    pub fn send(&self, change: &Change) {
        self.push(sse_message(change).into(), change.is_screenshot());
    }

    /// Anything that isn't a library change, like the tab starting to record.
    pub fn broadcast(&self, event: &str, data: &str) {
        self.push(format!("event: {event}\ndata: {data}\n\n").into(), false);
    }

    fn push(&self, msg: Arc<str>, screenshot: bool) {
        self.subs.lock().unwrap().retain(|s| (screenshot && !s.screenshots) || match s.tx.try_send(msg.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => false,
        });
    }
}

pub fn sse_message(change: &Change) -> String {
    match change {
        Change::New(clip) => format!("event: new\ndata: {}\n\n", clip_json(clip)),
        Change::Removed(id) => format!("event: removed\ndata: {}\n\n", serde_json::json!({ "id": id })),
    }
}

pub fn clip_json(clip: &Clip) -> String {
    serde_json::to_string(clip).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn one_stream_per_device() {
        let hub = Hub::default();
        let old = hub.subscribe("a", false);
        let other = hub.subscribe("b", true);
        let new = hub.subscribe("a", false);
        assert!(matches!(old.recv_timeout(Duration::from_millis(10)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected)));
        hub.send(&Change::Removed("r-x".into()));
        assert!(new.try_recv().is_ok());
        assert!(other.try_recv().is_ok());
        assert_eq!(hub.listeners(), 2);
    }

    #[test]
    fn slow_listeners_get_dropped() {
        let hub = Hub::default();
        let _rx = hub.subscribe("a", false);
        for _ in 0..=BACKLOG {
            hub.send(&Change::Removed("r-x".into()));
        }
        assert_eq!(hub.listeners(), 0);
    }
}
