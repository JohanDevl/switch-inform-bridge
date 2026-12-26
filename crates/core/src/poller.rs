//! Snapshot cache and read scheduling.
//!
//! A single task reads the switch at a fixed, slow interval and stores the
//! result in a cache. Informs are always built from the cache: the number of
//! switch sessions is independent of the inform rate.
//!
//! With port control, the same task also makes the write sessions, between two
//! reads: there is never more than one session with the switch.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, RwLock};
use tokio::time::Instant as TokioInstant;
use tracing::{info, warn};

use crate::backend::{BackendError, PortState, SwitchBackend, SwitchSnapshot, WriteOutcome};
use crate::control::{Next, PortControl, Write};

/// Hard floor for the interval between two reads.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Pause between a write session and the session before or after it.
pub const SESSION_GAP: Duration = Duration::from_secs(10);

/// Default number of read intervals without a successful read after which the
/// cache is stale and the agent stops informing.
pub const DEFAULT_STALE_AFTER_INTERVALS: u32 = 5;

#[derive(Debug, Clone, Copy)]
pub struct PollPolicy {
    interval: Duration,
    max_backoff: Duration,
}

impl PollPolicy {
    /// `interval` is clamped to at least [`MIN_POLL_INTERVAL`]; `max_backoff`
    /// to at least `interval`.
    pub fn new(interval: Duration, max_backoff: Duration) -> Self {
        let interval = interval.max(MIN_POLL_INTERVAL);
        Self {
            interval,
            max_backoff: max_backoff.max(interval),
        }
    }
    pub fn interval(&self) -> Duration {
        self.interval
    }
    /// Age after which the cache is stale: `intervals` x the read interval
    /// (at least 2 intervals, so that a single failed read never counts).
    pub fn stale_after(&self, intervals: u32) -> Duration {
        self.interval.saturating_mul(intervals.max(2))
    }
    /// Delay before the next read after `failures` consecutive failures
    /// (0 = last read succeeded). Doubles per failure, capped.
    pub fn next_delay(&self, failures: u32) -> Duration {
        let factor = 1u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX);
        self.interval.saturating_mul(factor).min(self.max_backoff)
    }
}

/// Per-port byte rates computed from two consecutive snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PortRates {
    pub rx_bps: f64,
    pub tx_bps: f64,
}

#[derive(Debug, Clone)]
pub struct Cached {
    pub snapshot: SwitchSnapshot,
    pub rates: Vec<PortRates>,
    pub read_at: Instant,
    /// Duration of the read that produced this snapshot.
    pub read_took: Duration,
    /// Per port (aligned with `snapshot.ports`) and per direction `[rx, tx]`:
    /// the counter reported at the previous read, from which the reported
    /// counter ramps up to this read's. `None`: report this read's counter
    /// (minus its offset) as it is.
    pub ramp_from: Vec<[Option<u64>; 2]>,
    /// Per port (aligned with `snapshot.ports`), `[rx, tx]`: amount subtracted
    /// from the counters read before reporting them. It absorbs the intervals
    /// whose delta is unusable (beyond the link capacity), so that the
    /// reported counter holds its value instead of jumping. Reset to 0 when
    /// the switch's counter goes backwards. Missing entries count as 0.
    pub offsets: Vec<[u64; 2]>,
    /// Time between the previous read and this one: length of the ramp.
    pub ramp_span: Duration,
}

impl Cached {
    /// Byte counters `(rx, tx)` of the port at `i` to report at `now`.
    ///
    /// The controller derives its rates from the counters of consecutive
    /// informs, not from the `*-r` fields we send. The switch is read once a
    /// minute but informs go out every ~10 s, so raw counters would show 0
    /// most of the time and a spike when they move. Instead the reported
    /// counters ramp linearly, over one read interval, from the previous
    /// read's values to this read's values: their slope is the measured rate,
    /// and they never exceed a value actually read (they lag one interval
    /// behind the switch). Each direction is handled on its own:
    /// * a direction whose delta is unusable (beyond the link capacity: the
    ///   switch rebooted and its counter already grew past the old value)
    ///   **holds** its last reported value for the interval instead of
    ///   jumping, which the controller would turn into a spike;
    /// * a direction whose counter went backwards (reboot, counters cleared)
    ///   is reported as read, so that the controller sees the reset;
    /// * the other direction keeps ramping normally in both cases.
    pub fn counters_at(&self, i: usize, now: Instant) -> (u64, u64) {
        let Some(p) = self.snapshot.ports.get(i) else {
            return (0, 0);
        };
        let off = self.offsets.get(i).copied().unwrap_or([0, 0]);
        let cur = [
            p.rx_bytes.saturating_sub(off[0]),
            p.tx_bytes.saturating_sub(off[1]),
        ];
        let from = self.ramp_from.get(i).copied().unwrap_or([None, None]);
        let f = if self.ramp_span.is_zero() {
            1.0
        } else {
            (now.saturating_duration_since(self.read_at).as_secs_f64()
                / self.ramp_span.as_secs_f64())
            .min(1.0)
        };
        let at = |d: usize| match from[d] {
            Some(a) if a <= cur[d] => a + ((cur[d] - a) as f64 * f) as u64,
            _ => cur[d],
        };
        (at(0), at(1))
    }
}

/// Shared cache. Cheap to clone.
#[derive(Clone)]
pub struct SnapshotCache {
    inner: Arc<RwLock<CacheInner>>,
}

struct CacheInner {
    last: Option<Cached>,
    consecutive_failures: u32,
    last_error: Option<String>,
    /// Creation of the cache: reference for staleness before the first read.
    created: Instant,
}

impl Default for SnapshotCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(CacheInner {
                last: None,
                consecutive_failures: 0,
                last_error: None,
                created: Instant::now(),
            })),
        }
    }

    /// True when the last successful read (or the creation of the cache, if
    /// no read ever succeeded) is older than `max_age` at `now`. A stale cache
    /// must not be reported to the controller as the current state.
    pub async fn is_stale(&self, now: Instant, max_age: Duration) -> bool {
        let g = self.inner.read().await;
        let since = g.last.as_ref().map(|c| c.read_at).unwrap_or(g.created);
        now.saturating_duration_since(since) > max_age
    }

    pub async fn get(&self) -> Option<Cached> {
        self.inner.read().await.last.clone()
    }

    pub async fn consecutive_failures(&self) -> u32 {
        self.inner.read().await.consecutive_failures
    }

    pub async fn last_error(&self) -> Option<String> {
        self.inner.read().await.last_error.clone()
    }

    async fn store(&self, snap: SwitchSnapshot, took: Duration) {
        let mut g = self.inner.write().await;
        let rates = match &g.last {
            Some(prev) => compute_rates(&prev.snapshot, &snap),
            None => vec![PortRates::default(); snap.ports.len()],
        };
        // Per port and per direction, see `ramp_step`.
        let (ramp_from, offsets, ramp_span) = match &g.last {
            Some(prev) => {
                let span = snap
                    .taken_at
                    .duration_since(prev.snapshot.taken_at)
                    .unwrap_or_default();
                let (from, offsets) = snap
                    .ports
                    .iter()
                    .zip(&rates)
                    .map(|(p, r)| {
                        let Some(oi) = prev.snapshot.ports.iter().position(|o| o.index == p.index)
                        else {
                            return ([None, None], [0, 0]);
                        };
                        let old = &prev.snapshot.ports[oi];
                        let old_off = prev.offsets.get(oi).copied().unwrap_or([0, 0]);
                        let rx = ramp_step(p.rx_bytes, old.rx_bytes, old_off[0], r.rx_bps);
                        let tx = ramp_step(p.tx_bytes, old.tx_bytes, old_off[1], r.tx_bps);
                        ([rx.0, tx.0], [rx.1, tx.1])
                    })
                    .unzip();
                (from, offsets, span)
            }
            None => (
                vec![[None, None]; snap.ports.len()],
                vec![[0, 0]; snap.ports.len()],
                Duration::ZERO,
            ),
        };
        g.last = Some(Cached {
            snapshot: snap,
            rates,
            read_at: Instant::now(),
            read_took: took,
            ramp_from,
            offsets,
            ramp_span,
        });
        g.consecutive_failures = 0;
        g.last_error = None;
    }

    /// Update the link and administrative state of the ports seen during a
    /// write session. Counters, rates and the age of the cache are left alone:
    /// they come from full reads only.
    async fn merge_ports(&self, observed: &[PortState]) {
        let mut g = self.inner.write().await;
        let Some(c) = g.last.as_mut() else {
            return;
        };
        for o in observed {
            if let Some(p) = c.snapshot.ports.iter_mut().find(|p| p.index == o.index) {
                p.enabled = o.enabled;
                p.admin_read = o.admin_read;
                p.up = o.up;
                p.full_duplex = o.full_duplex;
                // The last known speed bounds the next rate computation, like
                // for a port that goes down between two reads.
                if o.up {
                    p.speed_mbps = o.speed_mbps;
                }
            }
        }
    }

    async fn ports(&self) -> Vec<PortState> {
        let g = self.inner.read().await;
        g.last
            .as_ref()
            .map(|c| c.snapshot.ports.clone())
            .unwrap_or_default()
    }

    async fn record_failure(&self, err: &BackendError) -> u32 {
        let mut g = self.inner.write().await;
        g.consecutive_failures = g.consecutive_failures.saturating_add(1);
        g.last_error = Some(err.to_string());
        g.consecutive_failures
    }
}

/// One direction of one port between two reads: where its reported counter
/// ramps from, and the offset to subtract from now on.
///
/// * counter went backwards (reboot, cleared): no ramp, offset 0, the reset
///   is reported as read; if an earlier offset makes the new value still
///   higher than what was reported, hold instead (no decrease to show, and
///   no spike);
/// * unchanged, or a usable rate: ramp from the previous reported value;
/// * grown with no usable rate (beyond the link capacity): hold the previous
///   reported value by moving the offset, instead of a spike.
fn ramp_step(new: u64, old: u64, old_offset: u64, rate: f64) -> (Option<u64>, u64) {
    let prev_reported = old.saturating_sub(old_offset);
    if new < old {
        if new < prev_reported {
            (None, 0)
        } else {
            (Some(prev_reported), new - prev_reported)
        }
    } else if new == old || rate > 0.0 {
        (Some(prev_reported), old_offset)
    } else {
        (Some(prev_reported), old_offset + (new - old))
    }
}

fn compute_rates(prev: &SwitchSnapshot, cur: &SwitchSnapshot) -> Vec<PortRates> {
    let dt = cur
        .taken_at
        .duration_since(prev.taken_at)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    cur.ports
        .iter()
        .map(|p| {
            let Some(old) = prev.ports.iter().find(|o| o.index == p.index) else {
                return PortRates::default();
            };
            if dt <= 0.0 {
                return PortRates::default();
            }
            // Highest rate the link could carry over the interval (5 % margin
            // for counter/timestamp jitter). 0 when the port was down at both
            // reads: no bound is known then.
            let link_mbps = p.speed_mbps.max(old.speed_mbps);
            let max_bps = f64::from(link_mbps) * 1_000_000.0 / 8.0 * 1.05;
            // A counter going backwards means the switch rebooted or its
            // counters were cleared; a delta above the link capacity means the
            // same happened and the counter has already grown past its old
            // value. Either way the interval has no usable delta: report 0
            // rather than a spike. The next read computes from this one.
            let rate = |new: u64, old: u64| {
                if new < old {
                    return 0.0;
                }
                let r = (new - old) as f64 / dt;
                if link_mbps > 0 && r > max_bps {
                    0.0
                } else {
                    r
                }
            };
            PortRates {
                rx_bps: rate(p.rx_bytes, old.rx_bytes),
                tx_bps: rate(p.tx_bytes, old.tx_bytes),
            }
        })
        .collect()
}

/// One read of the switch into the cache. Returns the number of consecutive
/// failures (0 = success).
async fn read_switch(backend: &Arc<dyn SwitchBackend>, cache: &SnapshotCache) -> u32 {
    let started = Instant::now();
    // Run the read in its own task so that a shutdown signal cannot drop it
    // half-way: we always await its completion.
    let b = backend.clone();
    let res = tokio::spawn(async move { b.read().await }).await;
    let took = started.elapsed();
    match res {
        Ok(Ok(snap)) => {
            info!(
                ports = snap.ports.len(),
                took_ms = took.as_millis() as u64,
                "switch read ok"
            );
            cache.store(snap, took).await;
            0
        }
        Ok(Err(e)) => {
            let failures = cache.record_failure(&e).await;
            warn!(error = %e, consecutive_failures = failures, "switch read failed");
            failures
        }
        Err(join) => {
            let e = BackendError::Parse(format!("read task panicked: {join}"));
            let failures = cache.record_failure(&e).await;
            warn!(consecutive_failures = failures, "switch read task panicked");
            failures
        }
    }
}

/// One write session. Returns true when it settled the order.
async fn write_port(
    backend: &Arc<dyn SwitchBackend>,
    cache: &SnapshotCache,
    control: &PortControl,
    w: Write,
) -> bool {
    // Own task, always awaited: same reason as for a read.
    let b = backend.clone();
    let res = tokio::spawn(async move { b.set_port_enabled(w.port, w.enabled).await }).await;
    let outcome = match res {
        Ok(Ok(report)) => {
            cache.merge_ports(&report.observed).await;
            Ok(report.outcome)
        }
        Ok(Err(e)) => Err(e),
        // Whether the write was sent is unknown: assume it was.
        Err(join) => Ok(WriteOutcome::Uncertain(format!(
            "write task panicked: {join}"
        ))),
    };
    control.finish(w, &outcome)
}

/// Run the poll loop, read-only, until `shutdown` becomes true.
///
/// A read in progress is never cancelled (the backend bounds its duration and
/// must log out); shutdown is only observed between sessions.
pub async fn run(
    backend: Arc<dyn SwitchBackend>,
    cache: SnapshotCache,
    policy: PollPolicy,
    shutdown: watch::Receiver<bool>,
) {
    run_with_control(backend, cache, policy, None, shutdown).await;
}

/// Same as [`run`], also carrying out the orders of `control`, if any. All the
/// sessions with the switch are made here, one after the other.
pub async fn run_with_control(
    backend: Arc<dyn SwitchBackend>,
    cache: SnapshotCache,
    policy: PollPolicy,
    control: Option<Arc<PortControl>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut next_read = TokioInstant::now();
    let mut last_read_start = next_read;
    let mut last_session_end = next_read;
    let mut read_ok = false;
    loop {
        if *shutdown.borrow() {
            break;
        }
        if TokioInstant::now() >= next_read {
            last_read_start = TokioInstant::now();
            let failures = read_switch(&backend, &cache).await;
            read_ok = failures == 0;
            last_session_end = TokioInstant::now();
            next_read = last_session_end + policy.next_delay(failures);
            if let (Some(c), true) = (&control, read_ok) {
                c.on_read(&cache.ports().await);
            }
            // A stop requested during the read comes before any order.
            continue;
        }
        let mut wake = next_read;
        if let Some(c) = &control {
            let now = TokioInstant::now();
            match c.next(now, read_ok, &cache.ports().await) {
                Next::Write(_) if now < last_session_end + SESSION_GAP => {
                    wake = wake.min(last_session_end + SESSION_GAP);
                }
                Next::Write(w) => {
                    let done = write_port(&backend, &cache, c, w).await;
                    last_session_end = TokioInstant::now();
                    if !done {
                        // Only a read can tell: do not wait for a long
                        // configured interval, but keep the floor between reads.
                        next_read = next_read.min(last_read_start + MIN_POLL_INTERVAL);
                    }
                    next_read = next_read.max(last_session_end + SESSION_GAP);
                    continue;
                }
                Next::Wait(until) => wake = until.map_or(wake, |t| t.min(wake)),
            }
        }
        tokio::select! {
            _ = tokio::time::sleep_until(wake) => {}
            // An error means that the sender is gone: nobody can stop us any
            // more, so stop now.
            r = shutdown.changed() => if r.is_err() { break },
            _ = submitted(control.as_deref()) => {}
        }
    }
    if let Some(c) = &control {
        c.log_unfinished();
    }
    info!("poller stopped");
}

async fn submitted(control: Option<&PortControl>) {
    match control {
        Some(c) => c.submitted().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{HardwareInfo, PortState};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::SystemTime;

    struct Counting {
        reads: AtomicU32,
        fail: bool,
    }

    #[async_trait]
    impl SwitchBackend for Counting {
        fn hardware(&self) -> HardwareInfo {
            HardwareInfo {
                vendor: "t".into(),
                model: "t".into(),
                ports: vec![],
                poe: false,
            }
        }
        async fn read(&self) -> Result<SwitchSnapshot, BackendError> {
            let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail {
                return Err(BackendError::LoginRefused);
            }
            Ok(snap(u64::from(n) * 1000, n.into()))
        }
    }

    fn snap(bytes: u64, secs: u64) -> SwitchSnapshot {
        SwitchSnapshot {
            taken_at: SystemTime::UNIX_EPOCH + Duration::from_secs(secs * 60),
            model_read: None,
            firmware_read: None,
            ports: vec![PortState {
                index: 1,
                rx_bytes: bytes,
                tx_bytes: bytes * 2,
                ..Default::default()
            }],
            mac_table: vec![],
            uptime_s: None,
        }
    }

    #[test]
    fn interval_has_a_floor_of_one_minute() {
        let p = PollPolicy::new(Duration::from_secs(5), Duration::from_secs(1));
        assert_eq!(p.interval(), Duration::from_secs(60));
        assert_eq!(p.next_delay(0), Duration::from_secs(60));
        assert_eq!(p.next_delay(5), Duration::from_secs(60)); // backoff capped at >= interval
    }

    #[test]
    fn backoff_doubles_then_caps() {
        let p = PollPolicy::new(Duration::from_secs(60), Duration::from_secs(900));
        assert_eq!(p.next_delay(1), Duration::from_secs(120));
        assert_eq!(p.next_delay(2), Duration::from_secs(240));
        assert_eq!(p.next_delay(4), Duration::from_secs(900));
        assert_eq!(p.next_delay(200), Duration::from_secs(900));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_respect_the_interval() {
        let backend = Arc::new(Counting {
            reads: AtomicU32::new(0),
            fail: false,
        });
        let cache = SnapshotCache::new();
        let (tx, rx) = watch::channel(false);
        let policy = PollPolicy::new(Duration::from_secs(60), Duration::from_secs(900));
        let h = tokio::spawn(run(backend.clone(), cache.clone(), policy, rx));
        // 10 virtual minutes => reads at t=0,60,...,600 at most: 11.
        tokio::time::sleep(Duration::from_secs(600) + Duration::from_millis(500)).await;
        // Hammer the cache like a fast inform loop would: no extra reads.
        for _ in 0..1000 {
            assert!(cache.get().await.is_some());
        }
        let n = backend.reads.load(Ordering::SeqCst);
        assert_eq!(n, 11, "one read per minute, got {n}");
        tx.send(true).unwrap();
        h.await.unwrap();
        assert_eq!(backend.reads.load(Ordering::SeqCst), 11);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_back_off() {
        let backend = Arc::new(Counting {
            reads: AtomicU32::new(0),
            fail: true,
        });
        let cache = SnapshotCache::new();
        let (tx, rx) = watch::channel(false);
        let policy = PollPolicy::new(Duration::from_secs(60), Duration::from_secs(900));
        let h = tokio::spawn(run(backend.clone(), cache.clone(), policy, rx));
        // Reads at t=0, +120, +240, +480, +900, +900... => by t=1800: 0,120,360,840,1740 => 5.
        tokio::time::sleep(Duration::from_secs(1800)).await;
        assert_eq!(backend.reads.load(Ordering::SeqCst), 5);
        assert_eq!(cache.consecutive_failures().await, 5);
        assert!(cache.get().await.is_none());
        tx.send(true).unwrap();
        h.await.unwrap();
    }

    /// A switch with one port to control, recording its sessions.
    struct Controlled {
        enabled: std::sync::Mutex<bool>,
        /// Outcomes of the next writes, then `Confirmed`. Only `Confirmed`
        /// changes the port.
        script: std::sync::Mutex<Vec<WriteOutcome>>,
        /// `(kind, start, end)` of each session.
        sessions: std::sync::Mutex<Vec<(char, TokioInstant, TokioInstant)>>,
        busy: AtomicU32,
    }

    impl Controlled {
        fn new(script: Vec<WriteOutcome>) -> Arc<Self> {
            Arc::new(Self {
                enabled: std::sync::Mutex::new(true),
                script: std::sync::Mutex::new(script),
                sessions: std::sync::Mutex::new(vec![]),
                busy: AtomicU32::new(0),
            })
        }
        async fn session(&self, kind: char) {
            assert_eq!(self.busy.fetch_add(1, Ordering::SeqCst), 0, "two sessions");
            let start = TokioInstant::now();
            tokio::time::sleep(Duration::from_secs(4)).await;
            let mut s = self.sessions.lock().unwrap();
            s.push((kind, start, TokioInstant::now()));
            self.busy.fetch_sub(1, Ordering::SeqCst);
        }
        fn state(&self) -> PortState {
            let enabled = *self.enabled.lock().unwrap();
            PortState {
                index: 1,
                up: enabled,
                enabled,
                admin_read: Some(enabled),
                speed_mbps: if enabled { 1000 } else { 0 },
                ..Default::default()
            }
        }
        fn kinds(&self) -> String {
            self.sessions.lock().unwrap().iter().map(|s| s.0).collect()
        }
    }

    #[async_trait]
    impl SwitchBackend for Controlled {
        fn hardware(&self) -> HardwareInfo {
            HardwareInfo {
                vendor: "t".into(),
                model: "t".into(),
                ports: vec![],
                poe: false,
            }
        }
        async fn read(&self) -> Result<SwitchSnapshot, BackendError> {
            self.session('r').await;
            let mut s = snap(1000, 1);
            s.ports = vec![PortState {
                rx_bytes: 42,
                ..self.state()
            }];
            Ok(s)
        }
        async fn set_port_enabled(
            &self,
            port: u16,
            enabled: bool,
        ) -> Result<crate::backend::WriteReport, BackendError> {
            assert_eq!(port, 1);
            self.session('w').await;
            let outcome = {
                let mut s = self.script.lock().unwrap();
                if s.is_empty() {
                    WriteOutcome::Confirmed
                } else {
                    s.remove(0)
                }
            };
            if outcome == WriteOutcome::Confirmed {
                *self.enabled.lock().unwrap() = enabled;
            }
            Ok(crate::backend::WriteReport {
                observed: match outcome {
                    WriteOutcome::Uncertain(_) => vec![],
                    _ => vec![self.state()],
                },
                outcome,
            })
        }
    }

    struct ControlLab {
        switch: Arc<Controlled>,
        cache: SnapshotCache,
        control: Arc<PortControl>,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    fn control_lab(script: Vec<WriteOutcome>) -> ControlLab {
        let switch = Controlled::new(script);
        let cache = SnapshotCache::new();
        let control = Arc::new(PortControl::new([1]));
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(run_with_control(
            switch.clone(),
            cache.clone(),
            PollPolicy::new(Duration::from_secs(60), Duration::from_secs(900)),
            Some(control.clone()),
            rx,
        ));
        ControlLab {
            switch,
            cache,
            control,
            stop,
            task,
        }
    }

    async fn secs(n: u64) {
        tokio::time::sleep(Duration::from_secs(n)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_order_is_written_between_two_reads_and_reported_at_once() {
        let lab = control_lab(vec![]);
        secs(5).await; // first read: 0 to 4 s
        lab.control.submit(&[(1, false)]);
        secs(20).await;
        assert_eq!(lab.switch.kinds(), "rw");
        // The cache shows what the write session read back, without waiting
        // for the next read; counters are untouched.
        let p = lab.cache.get().await.unwrap().snapshot.ports[0].clone();
        assert_eq!((p.enabled, p.admin_read, p.up), (false, Some(false), false));
        assert_eq!((p.rx_bytes, p.speed_mbps), (42, 1000));
        assert_eq!(lab.control.pending(), 0);
        secs(600).await;
        lab.stop.send(true).unwrap();
        lab.task.await.unwrap();
        // One write only, sessions apart from each other, reads never closer
        // than a minute.
        assert_eq!(lab.switch.kinds().matches('w').count(), 1);
        let s = lab.switch.sessions.lock().unwrap().clone();
        for w in s.windows(2) {
            assert!(w[1].1 - w[0].2 >= SESSION_GAP);
        }
        let reads: Vec<_> = s.iter().filter(|s| s.0 == 'r').collect();
        for w in reads.windows(2) {
            assert!(w[1].1 - w[0].1 >= MIN_POLL_INTERVAL);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_a_write_session_is_signalled_with_the_cache_up_to_date() {
        let unknown = WriteOutcome::Uncertain("timeout".into());
        for (script, enabled) in [(vec![], false), (vec![unknown], true)] {
            let lab = control_lab(script);
            let mut ended = lab.control.write_sessions();
            secs(30).await;
            assert!(!ended.has_changed().unwrap(), "no write yet");
            lab.control.submit(&[(1, false)]);
            tokio::time::timeout(Duration::from_secs(60), ended.changed())
                .await
                .expect("the end of the session is signalled")
                .unwrap();
            assert_eq!(lab.switch.kinds(), "rw");
            let c = lab.cache.get().await.unwrap();
            assert_eq!(c.snapshot.ports[0].enabled, enabled);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_waits_for_a_read_and_is_retried_once() {
        for failure in [
            WriteOutcome::NotApplied,
            WriteOutcome::Uncertain("timeout".into()),
        ] {
            let lab = control_lab(vec![failure.clone(); 5]);
            secs(5).await;
            lab.control.submit(&[(1, false)]);
            secs(1800).await;
            let kinds = lab.switch.kinds();
            assert!(kinds.starts_with("rwrwrr"), "{failure:?}: {kinds}");
            assert_eq!(kinds.matches('w').count(), 2, "{failure:?}: {kinds}");
            assert_eq!(lab.control.pending(), 0);
            // The controller keeps seeing the real state.
            assert!(lab.cache.get().await.unwrap().snapshot.ports[0].enabled);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_lets_the_write_finish_and_drops_pending_orders() {
        let lab = control_lab(vec![]);
        secs(5).await;
        lab.control.submit(&[(1, false)]);
        // Sessions: read 0-4 s, write from 14 s (gap) to 18 s.
        secs(11).await;
        lab.control.submit(&[(1, true)]);
        lab.stop.send(true).unwrap();
        lab.task.await.unwrap();
        assert_eq!(lab.switch.kinds(), "rw", "the session was completed");
        assert_eq!(lab.control.pending(), 1, "the new order was not started");
    }

    #[test]
    fn stale_after_counts_intervals_with_a_floor_of_two() {
        let p = PollPolicy::new(Duration::from_secs(60), Duration::from_secs(900));
        assert_eq!(p.stale_after(5), Duration::from_secs(300));
        assert_eq!(p.stale_after(0), Duration::from_secs(120));
    }

    #[tokio::test]
    async fn cache_goes_stale_without_successful_reads() {
        let max = Duration::from_secs(300);
        let cache = SnapshotCache::new();
        let t0 = Instant::now();
        // No read yet: measured from the creation of the cache.
        assert!(!cache.is_stale(t0, max).await);
        assert!(cache.is_stale(t0 + Duration::from_secs(301), max).await);
        cache.store(snap(1, 1), Duration::ZERO).await;
        let t1 = Instant::now();
        assert!(!cache.is_stale(t1 + Duration::from_secs(299), max).await);
        // Failures do not refresh the cache.
        cache.record_failure(&BackendError::LoginRefused).await;
        assert!(cache.is_stale(t1 + Duration::from_secs(301), max).await);
        // A new successful read does.
        cache.store(snap(2, 2), Duration::ZERO).await;
        assert!(!cache.is_stale(Instant::now(), max).await);
    }

    #[test]
    fn rates_from_counters_and_reset_detection() {
        let a = snap(1_000, 1);
        let b = snap(7_000, 2); // +6000 bytes over 60 s
        let r = compute_rates(&a, &b);
        assert!((r[0].rx_bps - 100.0).abs() < 1e-9);
        assert!((r[0].tx_bps - 200.0).abs() < 1e-9);
        let r = compute_rates(&b, &snap(10, 3)); // counters went down: switch reboot
        assert_eq!(r[0], PortRates::default());
    }

    fn at_speed(mut s: SwitchSnapshot, mbps: u32) -> SwitchSnapshot {
        s.ports[0].up = mbps > 0;
        s.ports[0].speed_mbps = mbps;
        s
    }

    #[test]
    fn a_delta_beyond_the_link_capacity_is_a_reset_not_a_spike() {
        // 1 Gbit/s link: at most 125 MB/s, i.e. 7.5 GB per minute.
        let a = at_speed(snap(1_000, 1), 1000);
        let ok = at_speed(snap(1_000 + 7_000_000_000, 2), 1000);
        let r = compute_rates(&a, &ok);
        assert!((r[0].rx_bps - 7_000_000_000.0 / 60.0).abs() < 1.0);
        // Reboot then more traffic than the old counter: impossible at 1 Gbit/s.
        let spike = at_speed(snap(1_000 + 9_000_000_000, 2), 1000);
        let r = compute_rates(&a, &spike);
        assert_eq!(r[0].rx_bps, 0.0);
        // A port up at either read keeps its bound; down at both: no bound.
        let r = compute_rates(&a, &at_speed(snap(1_000 + 9_000_000_000, 2), 0));
        assert_eq!(r[0].rx_bps, 0.0);
        let r = compute_rates(&snap(1_000, 1), &snap(1_000 + 9_000_000_000, 2));
        assert!(r[0].rx_bps > 0.0);
    }

    /// Counters an inform would report `secs` after the last read.
    async fn reported(cache: &SnapshotCache, secs: u64) -> (u64, u64) {
        let c = cache.get().await.unwrap();
        c.counters_at(0, c.read_at + Duration::from_secs(secs))
    }

    #[tokio::test]
    async fn counters_ramp_between_reads_so_informs_see_a_steady_rate() {
        let cache = SnapshotCache::new();
        cache.store(snap(1_000, 1), Duration::ZERO).await;
        // First read: nothing to ramp from.
        assert_eq!(reported(&cache, 0).await, (1_000, 2_000));
        assert_eq!(reported(&cache, 30).await, (1_000, 2_000));
        // Second read 60 s later: +6000 / +12000 bytes. The reported counters
        // start from the previous read and reach this one after 60 s.
        cache.store(snap(7_000, 2), Duration::ZERO).await;
        assert_eq!(reported(&cache, 0).await, (1_000, 2_000));
        // Every 10 s inform sees the same increment: 1000 B rx, 2000 B tx.
        let mut last = reported(&cache, 0).await;
        for t in (10..=60).step_by(10) {
            let now = reported(&cache, t).await;
            assert_eq!((now.0 - last.0, now.1 - last.1), (1_000, 2_000), "t={t}");
            last = now;
        }
        // Never beyond the value actually read.
        assert_eq!(reported(&cache, 600).await, (7_000, 14_000));
        // Third read: the ramp continues from there, without going back.
        cache.store(snap(13_000, 3), Duration::ZERO).await;
        assert_eq!(reported(&cache, 0).await, (7_000, 14_000));
        assert_eq!(reported(&cache, 30).await, (10_000, 20_000));
    }

    #[tokio::test]
    async fn a_counter_reset_is_reported_as_is_without_a_ramp() {
        let cache = SnapshotCache::new();
        cache.store(snap(9_000, 1), Duration::ZERO).await;
        cache.store(snap(500, 2), Duration::ZERO).await; // switch rebooted
        assert_eq!(reported(&cache, 0).await, (500, 1_000));
        assert_eq!(reported(&cache, 30).await, (500, 1_000));
        // The next interval ramps normally from the post-reboot values.
        cache.store(snap(6_500, 3), Duration::ZERO).await;
        assert_eq!(reported(&cache, 30).await, (3_500, 7_000));
    }

    fn snap_rx_tx(rx: u64, tx: u64, minute: u64, mbps: u32) -> SwitchSnapshot {
        let mut s = at_speed(snap(0, minute), mbps);
        s.ports[0].rx_bytes = rx;
        s.ports[0].tx_bytes = tx;
        s
    }

    #[tokio::test]
    async fn a_delta_beyond_the_link_capacity_holds_instead_of_jumping() {
        let cache = SnapshotCache::new();
        // 1 Gbit/s link: at most ~7.9 GB per minute.
        cache
            .store(snap_rx_tx(1_000, 2_000, 1, 1000), Duration::ZERO)
            .await;
        cache
            .store(snap_rx_tx(7_000, 14_000, 2, 1000), Duration::ZERO)
            .await;
        assert_eq!(reported(&cache, 60).await, (7_000, 14_000));
        // Reboot, then more traffic than the old counter within one minute:
        // rx grew by 9 GB, impossible at 1 Gbit/s. tx is normal (+6000).
        cache
            .store(
                snap_rx_tx(7_000 + 9_000_000_000, 20_000, 3, 1000),
                Duration::ZERO,
            )
            .await;
        // rx holds its last reported value over the whole interval; tx ramps.
        assert_eq!(reported(&cache, 0).await, (7_000, 14_000));
        assert_eq!(reported(&cache, 30).await, (7_000, 17_000));
        assert_eq!(reported(&cache, 60).await, (7_000, 20_000));
        // The next interval ramps rx from the held value with the real slope
        // (+6000 B over 60 s): never a 9 GB jump.
        cache
            .store(
                snap_rx_tx(7_000 + 9_000_000_000 + 6_000, 26_000, 4, 1000),
                Duration::ZERO,
            )
            .await;
        assert_eq!(reported(&cache, 0).await, (7_000, 20_000));
        assert_eq!(reported(&cache, 30).await, (10_000, 23_000));
        assert_eq!(reported(&cache, 60).await, (13_000, 26_000));
        // A later reset below the reported value is shown as a reset and
        // clears the offset.
        cache
            .store(snap_rx_tx(500, 300, 5, 1000), Duration::ZERO)
            .await;
        assert_eq!(reported(&cache, 30).await, (500, 300));
        cache
            .store(snap_rx_tx(6_500, 6_300, 6, 1000), Duration::ZERO)
            .await;
        assert_eq!(reported(&cache, 30).await, (3_500, 3_300));
    }

    #[tokio::test]
    async fn a_reset_in_one_direction_does_not_stop_the_other_from_ramping() {
        let cache = SnapshotCache::new();
        cache
            .store(snap_rx_tx(9_000, 1_000, 1, 1000), Duration::ZERO)
            .await;
        // rx counter went backwards; tx grew by 6000 in 60 s.
        cache
            .store(snap_rx_tx(100, 7_000, 2, 1000), Duration::ZERO)
            .await;
        // rx: the reset is reported as read. tx: steady ramp, no jump.
        assert_eq!(reported(&cache, 0).await, (100, 1_000));
        assert_eq!(reported(&cache, 30).await, (100, 4_000));
        assert_eq!(reported(&cache, 60).await, (100, 7_000));
    }

    #[test]
    fn ramp_step_cases() {
        // Reset below the reported value: reported as read.
        assert_eq!(ramp_step(5, 10, 3, 0.0), (None, 0));
        // Reset still above the reported value (offset in force): hold.
        assert_eq!(ramp_step(8, 10, 3, 0.0), (Some(7), 1));
        // Unchanged or usable rate: ramp from the previous reported value.
        assert_eq!(ramp_step(10, 10, 3, 0.0), (Some(7), 3));
        assert_eq!(ramp_step(20, 10, 3, 1.0), (Some(7), 3));
        // Unusable delta: hold (the offset absorbs it).
        assert_eq!(ramp_step(20, 10, 3, 0.0), (Some(7), 13));
    }

    #[tokio::test]
    async fn rates_stay_constant_between_reads_and_follow_the_next_one() {
        let cache = SnapshotCache::new();
        cache.store(snap(0, 1), Duration::ZERO).await;
        // First read: no previous snapshot, no rate yet.
        assert_eq!(cache.get().await.unwrap().rates[0], PortRates::default());
        cache.store(snap(6_000, 2), Duration::ZERO).await;
        // Every inform served from the cache sees the same rate.
        for _ in 0..10 {
            let c = cache.get().await.unwrap();
            assert!((c.rates[0].rx_bps - 100.0).abs() < 1e-9);
        }
        // A failed read keeps the last rate; the next good read averages over
        // the whole gap (two minutes) instead of spiking.
        cache.record_failure(&BackendError::LoginRefused).await;
        assert!((cache.get().await.unwrap().rates[0].rx_bps - 100.0).abs() < 1e-9);
        cache.store(snap(18_000, 4), Duration::ZERO).await;
        assert!((cache.get().await.unwrap().rates[0].rx_bps - 100.0).abs() < 1e-9);
    }
}
