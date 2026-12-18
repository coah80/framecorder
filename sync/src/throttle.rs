//! Keeps transfers from getting in the way of a game. While a VR game is
//! running every transfer shares one slow lane, otherwise they go flat out.
//! Whether a game is running only gets checked while something's actually
//! being sent, so an idle daemon never wakes up for it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const CHECK_EVERY: Duration = Duration::from_secs(5);
/// How far ahead of schedule a sender may get, so pacing isn't choppy.
const BURST: Duration = Duration::from_millis(250);

pub struct Throttle {
    /// Bytes per second while a game runs, 0 for no limit at all.
    game_rate: f64,
    limited: AtomicBool,
    active: AtomicUsize,
    next: Mutex<Instant>,
    wake: Condvar,
    /// When the checker last looked, if its answer is still good.
    checked: Mutex<Option<Instant>>,
}

pub struct Transfer<'a>(&'a Throttle);

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Throttle {
    pub fn new(game_rate_mb: f64) -> Arc<Self> {
        Arc::new(Self {
            game_rate: (game_rate_mb.max(0.0) * 1_000_000.0).round(),
            limited: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            next: Mutex::new(Instant::now()),
            wake: Condvar::new(),
            checked: Mutex::new(None),
        })
    }

    pub fn start(&self) -> Transfer<'_> {
        if self.active.fetch_add(1, Ordering::SeqCst) == 0 && self.game_rate > 0.0 {
            let mut checked = self.checked.lock().unwrap();
            if checked.is_none_or(|t| t.elapsed() > CHECK_EVERY) {
                // assume the worst until the checker has had a fresh look
                self.limited.store(true, Ordering::SeqCst);
                *checked = None;
            }
            self.wake.notify_all();
        }
        Transfer(self)
    }

    fn limited(&self) -> bool {
        self.limited.load(Ordering::Relaxed)
    }

    fn pace_at(&self, bytes: usize, now: Instant) -> Duration {
        if !self.limited() || self.game_rate <= 0.0 {
            return Duration::ZERO;
        }
        let mut next = self.next.lock().unwrap();
        if *next + BURST < now {
            *next = now;
        }
        let wait = next.saturating_duration_since(now + BURST);
        *next += Duration::from_secs_f64(bytes as f64 / self.game_rate);
        wait
    }

    pub fn pace(&self, bytes: usize) {
        let wait = self.pace_at(bytes, Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }

    /// Runs forever. Sleeps on a condvar while nothing is being sent.
    pub fn run_checker(&self, mut game_running: impl FnMut() -> bool) {
        if self.game_rate <= 0.0 {
            return;
        }
        let mut was = None;
        loop {
            {
                let mut checked = self.checked.lock().unwrap();
                while self.active.load(Ordering::SeqCst) == 0 {
                    checked = self.wake.wait(checked).unwrap();
                }
            }
            let game = game_running();
            if was != Some(game) {
                log::info!("{}", if game { "game running, slowing transfers down" } else { "no game, full speed" });
                was = Some(game);
            }
            let mut checked = self.checked.lock().unwrap();
            self.limited.store(game, Ordering::SeqCst);
            *checked = Some(Instant::now());
            // until it's time to look again, or a transfer starts after a quiet spell
            let _ = self.wake.wait_timeout(checked, CHECK_EVERY).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paces_to_the_game_rate_only_when_limited() {
        let zero = Throttle::new(0.0);
        let _zt = zero.start();
        assert!(!zero.limited());
        zero.run_checker(|| panic!("zero rate should return immediately"));

        let t = Throttle::new(1.0);
        let now = Instant::now();
        assert_eq!(t.pace_at(10_000_000, now), Duration::ZERO);

        let _transfer = t.start();
        assert!(t.limited());
        *t.next.lock().unwrap() = now;
        let total: Duration = (0..10).map(|_| t.pace_at(100_000, now)).sum();
        assert_eq!(t.pace_at(100_000, now), Duration::from_millis(750));
        assert!(total > Duration::ZERO);
    }

    #[test]
    fn checker_only_runs_during_transfers() {
        let t = Throttle::new(8.0);
        let checks = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let (t2, c2) = (t.clone(), checks.clone());
        std::thread::spawn(move || {
            t2.run_checker(|| {
                let n = c2.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = done_tx.try_send(n);
                false
            })
        });
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        let transfer = t.start();
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        while t.limited() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(!t.limited(), "checker said no game");
        drop(transfer);
    }
}
