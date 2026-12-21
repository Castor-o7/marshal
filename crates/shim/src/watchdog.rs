//! MAR-167: reconnect a connection the shim has heard nothing on.
//!
//! myko's client pings the daemon every second while connected and never
//! checks for the pong, so a dead connection (a Mac asleep, a half-open
//! socket) reads as connected until the kernel gives up, about 16 minutes on
//! the daemon's side. A send in that window got no reply, and MAR-166's one
//! resend went down the same dead connection. Here the shim watches what it
//! receives: every frame, pongs included, sets myko's `last_message`. When
//! nothing has arrived for [`Config::silence`] on a connection that looks up,
//! it drops the connection and connects again.
//!
//! It can't storm: the silence is counted only while connected (when myko's
//! pings go out) and only after the first [`Config::grace`] of a connection
//! and of a wake from sleep, and at most one reconnect is made per
//! [`Config::min_between`]. Each reconnect is one log line saying how long it
//! had heard nothing; the count since start rides in the health file, where
//! `marshal-shim doctor` reads it.

use hyphae::Watchable;
use myko::client::{ConnectionStatus, MykoClient};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Config {
    /// How long a connection may be silent before it's reconnected. A daemon
    /// that answers late still answers: each second's pong arrives, only
    /// later, so a steady delay under this never trips it.
    pub silence: Duration,
    /// How long after a connect, or a wake, before silence counts.
    pub grace: Duration,
    /// The least time between two reconnects.
    pub min_between: Duration,
    /// How often it looks.
    pub tick: Duration,
    /// How far the wall clock may run ahead of the monotonic one between two
    /// ticks before that's taken as a sleep.
    pub wake_jump: Duration,
}

impl Config {
    pub(crate) const DEFAULT: Self = Self {
        silence: Duration::from_secs(5),
        grace: Duration::from_secs(5),
        min_between: Duration::from_secs(30),
        tick: Duration::from_millis(250),
        wake_jump: Duration::from_secs(2),
    };
}

/// The watchdog's state, on a monotonic clock, apart from any socket so its
/// rules can be tested on their own.
#[derive(Debug)]
pub(crate) struct Watch {
    cfg: Config,
    /// When a frame last arrived.
    heard: Instant,
    /// The latest connect or wake: silence counts only from the end of its
    /// grace. `None` while not connected.
    since: Option<Instant>,
    last_reconnect: Option<Instant>,
}

impl Watch {
    pub(crate) fn new(cfg: Config, now: Instant) -> Self {
        Self {
            cfg,
            heard: now,
            since: None,
            last_reconnect: None,
        }
    }

    /// A frame arrived.
    pub(crate) fn heard(&mut self, now: Instant) {
        self.heard = now;
    }

    /// The connection came up.
    pub(crate) fn connected(&mut self, now: Instant) {
        self.since = Some(now);
    }

    /// The connection went down: nothing to watch until it's up again.
    pub(crate) fn disconnected(&mut self) {
        self.since = None;
    }

    /// The machine woke from sleep: give the connection its grace again.
    pub(crate) fn woke(&mut self, now: Instant) {
        if self.since.is_some() {
            self.since = Some(now);
        }
    }

    /// How long it has heard nothing, if that's long enough to reconnect now.
    /// A `Some` is taken as the reconnect being made.
    pub(crate) fn check(&mut self, now: Instant) -> Option<Duration> {
        let since = self.since?;
        let counts_from = since + self.cfg.grace;
        if now < counts_from {
            return None;
        }
        // What the log reports: since the last frame, or the connect or wake.
        let silent = now.saturating_duration_since(self.heard.max(since));
        let counted = now.saturating_duration_since(self.heard.max(counts_from));
        if counted < self.cfg.silence {
            return None;
        }
        if self
            .last_reconnect
            .is_some_and(|last| now.saturating_duration_since(last) < self.cfg.min_between)
        {
            return None;
        }
        self.last_reconnect = Some(now);
        // Nothing is watched again until the new connection is up.
        self.since = None;
        Some(silent)
    }
}

/// Whether the wall clock ran ahead of the monotonic one by more than
/// `jump` between two ticks: the machine slept between them. (Rust's
/// `Instant` stops during sleep on macOS and Linux; the wall clock doesn't.)
fn slept(wall: Duration, mono: Duration, jump: Duration) -> bool {
    wall.saturating_sub(mono) > jump
}

/// Watch `client` and call `reconnect` when it has heard nothing for too
/// long. Returns the count of reconnects made since start.
pub(crate) fn spawn(
    client: Arc<MykoClient>,
    reconnect: impl Fn() + Send + Sync + 'static,
    cfg: Config,
) -> Arc<AtomicU64> {
    let count = Arc::new(AtomicU64::new(0));
    let heard = Arc::new(std::sync::Mutex::new(Instant::now()));
    let heard_for_frames = Arc::clone(&heard);
    let frames = client.messages();
    let guard = frames.subscribe(move |signal| {
        if let hyphae::Signal::Value(_) = signal
            && let Ok(mut at) = heard_for_frames.lock()
        {
            *at = Instant::now();
        }
    });
    frames.own(guard);

    let count_for_task = Arc::clone(&count);
    tokio::spawn(async move {
        let mut watch = Watch::new(cfg, Instant::now());
        let mut was_up = false;
        let (mut last_mono, mut last_wall) = (Instant::now(), SystemTime::now());
        loop {
            tokio::time::sleep(cfg.tick).await;
            let (now, wall) = (Instant::now(), SystemTime::now());
            if slept(
                wall.duration_since(last_wall).unwrap_or_default(),
                now.saturating_duration_since(last_mono),
                cfg.wake_jump,
            ) {
                log::info!(
                    "[marshal-shim] watchdog: woke from sleep; the connection gets its grace again"
                );
                watch.woke(now);
            }
            (last_mono, last_wall) = (now, wall);

            let up = matches!(
                client.connection_status_sync(),
                ConnectionStatus::Connected(_)
            );
            if up && !was_up {
                watch.connected(now);
            } else if !up && was_up {
                watch.disconnected();
            }
            was_up = up;
            if let Ok(at) = heard.lock() {
                watch.heard(*at);
            }
            if let Some(silent) = watch.check(now) {
                let n = count_for_task.fetch_add(1, Ordering::SeqCst) + 1;
                log::warn!(
                    "[marshal-shim] watchdog: heard nothing from the daemon for {} ms on a connection that looked up; reconnecting (watchdog reconnect {n} since start)",
                    silent.as_millis()
                );
                was_up = false;
                reconnect();
            }
        }
    });
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;
    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn cfg() -> Config {
        Config::DEFAULT
    }

    /// A dead connection is reconnected once it has been silent 5 s past its
    /// grace, and the reconnect names the whole silence.
    #[test]
    fn a_silent_connection_is_reconnected() {
        let t0 = Instant::now();
        let mut w = Watch::new(cfg(), t0);
        w.connected(t0);
        // Heard steadily through the grace and a little past it.
        for s in 1..=7 {
            w.heard(t0 + S(s));
            assert_eq!(w.check(t0 + S(s)), None);
        }
        // Then nothing.
        assert_eq!(w.check(t0 + S(11)), None);
        assert_eq!(w.check(t0 + S(12)), Some(S(5)));
    }

    /// The first seconds of a connection don't count, nor those after a wake.
    #[test]
    fn the_grace_after_a_connect_and_a_wake_doesnt_count() {
        let t0 = Instant::now();
        let mut w = Watch::new(cfg(), t0 - S(60));
        w.connected(t0);
        // Nothing ever heard on it: counted only from the end of the grace.
        assert_eq!(w.check(t0 + S(9)), None);
        w.woke(t0 + S(9));
        assert_eq!(w.check(t0 + S(13)), None);
        assert_eq!(w.check(t0 + S(18)), None);
        assert!(w.check(t0 + S(19)).is_some());
    }

    /// Not connected: nothing to watch, however long the silence.
    #[test]
    fn a_connection_that_is_down_is_not_watched() {
        let t0 = Instant::now();
        let mut w = Watch::new(cfg(), t0);
        assert_eq!(w.check(t0 + S(60)), None);
        w.connected(t0);
        w.disconnected();
        assert_eq!(w.check(t0 + S(60)), None);
    }

    /// At most one reconnect per 30 s, however silent each new connection is.
    #[test]
    fn it_cannot_storm() {
        let t0 = Instant::now();
        let mut w = Watch::new(cfg(), t0);
        let mut made = vec![];
        w.connected(t0);
        let mut t = t0;
        while t < t0 + S(120) {
            t += MS(250);
            if w.check(t).is_some() {
                made.push(t);
                // The new connection comes up at once, and is just as silent.
                w.connected(t);
            }
        }
        assert!(made.len() <= 4, "{} reconnects in 120 s", made.len());
        for pair in made.windows(2) {
            assert!(pair[1] - pair[0] >= S(30), "{made:?}");
        }
    }

    /// A daemon that answers 3 s late still answers each second: never.
    #[test]
    fn late_answers_dont_trip_it() {
        let t0 = Instant::now();
        let mut w = Watch::new(cfg(), t0);
        w.connected(t0);
        let mut t = t0;
        while t < t0 + S(120) {
            t += MS(250);
            // Pings go out each second; each pong lands 3 s after its ping.
            if t >= t0 + S(3) && (t - t0).as_millis().is_multiple_of(1000) {
                w.heard(t);
            }
            assert_eq!(w.check(t), None, "at {:?}", t - t0);
        }
    }

    /// The wall clock running ahead of the monotonic one is a sleep.
    #[test]
    fn a_wall_clock_jump_is_a_wake() {
        assert!(!slept(MS(250), MS(250), S(2)));
        assert!(!slept(MS(1900), MS(250), S(2)));
        assert!(slept(S(960), MS(250), S(2)));
        // The wall clock set back is no sleep.
        assert!(!slept(Duration::ZERO, MS(250), S(2)));
    }
}
