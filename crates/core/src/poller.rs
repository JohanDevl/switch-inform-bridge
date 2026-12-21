//! Snapshot cache and read scheduling.
//!
//! A single task reads the switch at a fixed, slow interval and stores the
//! result in a cache. Informs are always built from the cache: the number of
//! switch sessions is independent of the inform rate.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, RwLock};
use tracing::{info, warn};

use crate::backend::{BackendError, SwitchBackend, SwitchSnapshot};

/// Hard floor for the interval between two reads.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(60);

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
        g.last = Some(Cached {
            snapshot: snap,
            rates,
            read_at: Instant::now(),
            read_took: took,
        });
        g.consecutive_failures = 0;
        g.last_error = None;
    }

    async fn record_failure(&self, err: &BackendError) -> u32 {
        let mut g = self.inner.write().await;
        g.consecutive_failures = g.consecutive_failures.saturating_add(1);
        g.last_error = Some(err.to_string());
        g.consecutive_failures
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
            // A counter going backwards means the switch rebooted or was cleared.
            let rate = |new: u64, old: u64| {
                if new >= old {
                    (new - old) as f64 / dt
                } else {
                    0.0
                }
            };
            PortRates {
                rx_bps: rate(p.rx_bytes, old.rx_bytes),
                tx_bps: rate(p.tx_bytes, old.tx_bytes),
            }
        })
        .collect()
}

/// Run the poll loop until `shutdown` becomes true.
///
/// A read in progress is never cancelled (the backend bounds its duration and
/// must log out); shutdown is only observed between reads.
pub async fn run(
    backend: Arc<dyn SwitchBackend>,
    cache: SnapshotCache,
    policy: PollPolicy,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut failures: u32;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let started = Instant::now();
        // Run the read in its own task so that a shutdown signal cannot drop it
        // half-way: we always await its completion.
        let b = backend.clone();
        let res = tokio::spawn(async move { b.read().await }).await;
        let took = started.elapsed();
        match res {
            Ok(Ok(snap)) => {
                failures = 0;
                info!(
                    ports = snap.ports.len(),
                    took_ms = took.as_millis() as u64,
                    "switch read ok"
                );
                cache.store(snap, took).await;
            }
            Ok(Err(e)) => {
                failures = cache.record_failure(&e).await;
                warn!(error = %e, consecutive_failures = failures, "switch read failed");
            }
            Err(join) => {
                let e = BackendError::Parse(format!("read task panicked: {join}"));
                failures = cache.record_failure(&e).await;
                warn!(consecutive_failures = failures, "switch read task panicked");
            }
        }
        let delay = policy.next_delay(failures);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.changed() => {}
        }
    }
    info!("poller stopped");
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
}
