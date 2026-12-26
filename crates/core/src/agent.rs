//! Inform loop: periodically POST the cached status to the controller and
//! process its replies.
//!
//! The agent never talks to the switch. It only reads the [`SnapshotCache`];
//! with port control, it queues orders that the poll task carries out.
//! It only ever talks to the configured inform URL: URLs suggested by the
//! controller are logged and ignored. It sends no discovery broadcast.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::backend::HardwareInfo;
use crate::codec;
use crate::control::PortControl;
use crate::mac::Mac;
use crate::payload::{self, DeviceIdentity};
use crate::poller::SnapshotCache;
use crate::response::{self, Outcome};
use crate::secret::AuthKey;
use crate::state::{AdoptionState, StateStore};

pub const DEFAULT_INFORM_INTERVAL: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const ERROR_BACKOFF: Duration = Duration::from_secs(30);
/// Delay before the immediate re-inform that follows a command
/// (`setparam`, `upgrade`, `reboot`, `cmd`...). Long enough that a controller
/// repeating a command cannot turn the loop into a fast ping-pong. Also the
/// shortest wait before the early inform that follows a write session.
pub const INFORM_NOW_DELAY: Duration = Duration::from_secs(3);
/// After this many immediate re-informs in a row, use the normal interval.
pub const MAX_INFORM_NOW_STREAK: u32 = 3;

pub struct Agent {
    pub identity: DeviceIdentity,
    pub hardware: HardwareInfo,
    pub cache: SnapshotCache,
    pub store: StateStore,
    pub started: Instant,
    /// No inform is sent while the last successful switch read is older than
    /// this: the controller then shows the device offline instead of a frozen
    /// state (ports up, counters stuck).
    pub stale_after: Duration,
    /// Port control, if enabled in the configuration.
    pub control: Option<Arc<PortControl>>,
}

/// Delay before the next inform. `streak` counts the immediate re-informs in
/// a row and is reset by a normal reply.
pub fn next_inform_delay(inform_now: bool, streak: &mut u32, interval: Duration) -> Duration {
    if inform_now && *streak < MAX_INFORM_NOW_STREAK {
        *streak += 1;
        INFORM_NOW_DELAY.min(interval)
    } else {
        *streak = 0;
        interval
    }
}

/// Resolves once a write session has ended since the last inform, so that the
/// controller sees the result without waiting for the interval it asked for,
/// but not before [`INFORM_NOW_DELAY`]. Never resolves without port control.
/// One early inform per write session at most, and those are themselves
/// limited ([`crate::control::WRITE_GAP`]).
async fn write_finished(sessions: Option<&mut watch::Receiver<u64>>) {
    let earliest = tokio::time::Instant::now() + INFORM_NOW_DELAY;
    if let Some(s) = sessions {
        if s.changed().await.is_ok() {
            return tokio::time::sleep_until(earliest).await;
        }
    }
    std::future::pending().await
}

#[derive(Debug, thiserror::Error)]
pub enum InformError {
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("controller answered HTTP {0}")]
    Status(u16),
    #[error("cannot decode controller reply: {0}")]
    Decode(#[from] codec::CodecError),
}

impl Agent {
    /// One inform round trip. Returns the decoded reply.
    pub async fn inform_once(
        &self,
        client: &reqwest::Client,
        id: &DeviceIdentity,
        state: &AdoptionState,
    ) -> Result<serde_json::Value, InformError> {
        let cached = self.cache.get().await;
        let body = payload::build(
            id,
            &self.hardware,
            state,
            cached.as_ref(),
            self.started.elapsed().as_secs(),
        );
        let json = serde_json::to_vec(&body).map_err(|e| InformError::Http(e.to_string()))?;
        let packet = codec::encode(&json, id.mac, &state.authkey, state.cipher)?;
        let resp = client
            .post(&id.inform_url)
            .header("Content-Type", "application/x-binary")
            .header("User-Agent", "AirControl Agent v1.0")
            .body(packet)
            .timeout(HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|e| InformError::Http(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(InformError::Status(status));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| InformError::Http(e.without_url().to_string()))?;
        // After a "forget", the controller answers with the factory key.
        match codec::decode(&bytes, &state.authkey) {
            Ok((_, v)) => Ok(v),
            Err(e) if !state.authkey.is_default() => {
                let (_, v) = codec::decode(&bytes, &AuthKey::default_key()).map_err(|_| e)?;
                warn!("controller reply used the factory key: device was probably forgotten");
                Ok(v)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Start-up part of port control. Nothing here can lead to a write.
    fn prepare_control(&self, state: &mut AdoptionState) {
        let Some(control) = &self.control else {
            // Port control was switched off: forget what the controller asked
            // for, so that switching it on again starts from a new baseline.
            if state.port_desired.take().is_some() {
                if let Err(e) = self.store.save(state) {
                    warn!(error = %e, "cannot remove the port states from the adoption state");
                }
            }
            return;
        };
        match &state.port_desired {
            Some(desired) => control.set_desired(desired),
            // Adopted before port control was enabled. The controller only
            // sends its configuration when something changes in it, and there
            // is no reliable way to ask: Network 10.6 takes any version the
            // device reports as its own.
            None if state.adopted => warn!(
                "port control has no baseline yet: the next configuration received only \
                 serves as one. Change any setting of this device in the controller once \
                 (e.g. a port name) before using port control"
            ),
            None => {}
        }
    }

    /// Apply a controller reply to the adoption state, persist it, and queue
    /// the port orders it carries, if any.
    fn process(&self, reply: &Value, state: &mut AdoptionState, mac: Mac) -> Outcome {
        let key = state.authkey.clone();
        let out = response::handle_with_control(reply, state, self.control.is_some());
        if out.state_changed {
            // Remember which MAC the key belongs to (see
            // `AdoptionState::issued_for_other_mac`).
            state.mac = state.adopted.then_some(mac);
            let saved = self.store.save(state);
            if let Err(e) = &saved {
                error!(
                    error = %e,
                    "cannot persist adoption state: the device will not \
                     reconnect after a restart"
                );
            }
            self.pass_orders(&key, state, &out.port_changes, saved.is_ok());
        }
        out
    }

    /// Hand the wanted states of a processed reply to port control.
    fn pass_orders(
        &self,
        key_before: &AuthKey,
        state: &AdoptionState,
        changes: &[(u16, bool)],
        saved: bool,
    ) {
        let Some(control) = &self.control else {
            return;
        };
        if *key_before != state.authkey {
            control.reset();
        }
        if let Some(desired) = &state.port_desired {
            control.set_desired(desired);
        }
        if changes.is_empty() {
            return;
        }
        if saved {
            control.submit(changes);
        } else {
            // An order that is not recorded could be taken for a new one
            // after a restart.
            error!(
                ?changes,
                "port orders dropped: the state file cannot be written"
            );
        }
    }

    /// Run until `shutdown` becomes true.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let client = match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "cannot build HTTP client");
                return;
            }
        };
        let mut state = match self.store.load() {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "state file unreadable, starting unadopted");
                AdoptionState::default()
            }
        };
        // State files written before the MAC was recorded: record it now
        // instead of waiting for the next state change, so that the start-up
        // check (`issued_for_other_mac`) covers them from the next restart.
        if state.record_missing_mac(self.identity.mac) {
            match self.store.save(&state) {
                Ok(()) => info!(mac = %self.identity.mac, "recorded the MAC of the adoption state"),
                Err(e) => warn!(error = %e, "cannot record the MAC in the adoption state"),
            }
        }
        self.prepare_control(&mut state);
        info!(
            model = self.identity.model.code,
            mac = %self.identity.mac,
            adopted = state.adopted,
            cipher = ?state.cipher,
            "inform agent started"
        );
        let mut id = self.identity.clone();
        let mut interval = DEFAULT_INFORM_INTERVAL;
        let mut last_kind = String::new();
        let mut now_streak = 0u32;
        let mut paused = false;
        let mut writes = self.control.as_ref().map(|c| c.write_sessions());
        loop {
            if *shutdown.borrow() {
                break;
            }
            if self.cache.is_stale(Instant::now(), self.stale_after).await {
                if !paused {
                    let last_error = self.cache.last_error().await;
                    error!(
                        stale_after_s = self.stale_after.as_secs(),
                        last_error = ?last_error,
                        "no successful switch read for too long: informs paused, \
                         the controller will show the device offline"
                    );
                    paused = true;
                }
                tokio::select! {
                    _ = tokio::time::sleep(DEFAULT_INFORM_INTERVAL) => {}
                    _ = shutdown.changed() => {}
                }
                continue;
            }
            if paused {
                info!("switch read succeeded again: informs resumed");
                paused = false;
                last_kind.clear();
            }
            if id.inform_ip.is_empty() {
                id.inform_ip = resolve_host_ip(&id.inform_url).await.unwrap_or_default();
            }
            // This inform reports every write session that ended before it.
            if let Some(w) = &mut writes {
                w.mark_unchanged();
            }
            let mut informed = true;
            let delay = match self.inform_once(&client, &id, &state).await {
                Ok(reply) => {
                    let out = self.process(&reply, &mut state, id.mac);
                    if out.kind != last_kind {
                        info!(kind = %out.kind, adopted = state.adopted, "controller reply");
                        last_kind = out.kind.clone();
                    } else {
                        debug!(kind = %out.kind, "controller reply");
                    }
                    if let Some(i) = out.interval {
                        interval = i;
                    }
                    next_inform_delay(out.inform_now, &mut now_streak, interval)
                }
                Err(e) => {
                    warn!(error = %e, "inform failed");
                    last_kind.clear();
                    now_streak = 0;
                    informed = false;
                    // Re-resolve the controller address next time (it may have moved).
                    if self.identity.inform_ip.is_empty() {
                        id.inform_ip.clear();
                    }
                    ERROR_BACKOFF
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                // Not after a failed inform: its back-off is kept.
                _ = write_finished(writes.as_mut().filter(|_| informed)) => {}
                _ = shutdown.changed() => {}
            }
        }
        info!("inform agent stopped");
    }
}

/// IP address of the host part of an http(s) URL (resolved if it is a name).
pub async fn resolve_host_ip(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, tail) = v6.split_once(']')?;
        (
            h,
            tail.strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(80),
        )
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (authority, 80),
        }
    };
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip.to_string());
    }
    match tokio::net::lookup_host((host, port)).await {
        Ok(mut addrs) => addrs.next().map(|a| a.ip().to_string()),
        Err(e) => {
            warn!(error = %e, "cannot resolve the inform host");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reinform_after_a_command_waits_and_cannot_ping_pong() {
        let interval = Duration::from_secs(10);
        let mut streak = 0;
        // A controller repeating a command on every reply.
        let delays: Vec<_> = (0..8)
            .map(|_| next_inform_delay(true, &mut streak, interval))
            .collect();
        assert!(delays.iter().all(|d| *d >= INFORM_NOW_DELAY));
        let fast = delays.iter().filter(|d| **d < interval).count();
        // At most MAX_INFORM_NOW_STREAK quick re-informs per normal interval.
        assert_eq!(
            &delays[..4],
            &[
                INFORM_NOW_DELAY,
                INFORM_NOW_DELAY,
                INFORM_NOW_DELAY,
                interval
            ]
        );
        assert_eq!(fast, 6);
        // A normal reply resets the streak.
        let mut streak = 2;
        assert_eq!(next_inform_delay(false, &mut streak, interval), interval);
        assert_eq!(streak, 0);
        // Never longer than the interval itself.
        let mut streak = 0;
        let short = Duration::from_secs(2);
        assert_eq!(next_inform_delay(true, &mut streak, short), short);
    }

    /// An agent with port control on ports 5 and 6, its state file, and the
    /// state as [`Agent::run`] would load and prepare it.
    struct Lab {
        dir: tempfile::TempDir,
        agent: Agent,
        state: AdoptionState,
    }

    impl Lab {
        fn start_in(dir: tempfile::TempDir, control: bool) -> Self {
            let agent = Agent {
                identity: DeviceIdentity {
                    mac: "02:00:00:00:00:01".parse().unwrap(),
                    ip: "192.0.2.10".into(),
                    hostname: "t".into(),
                    model: crate::models::by_code("USLP8P").unwrap(),
                    firmware: "1.0.0".into(),
                    inform_url: "http://192.0.2.1:8080/inform".into(),
                    inform_ip: "192.0.2.1".into(),
                    uplink_port: 1,
                    uplink_neighbor: None,
                    static_clients: vec![],
                },
                hardware: HardwareInfo {
                    vendor: "t".into(),
                    model: "t".into(),
                    ports: vec![],
                    poe: false,
                },
                cache: SnapshotCache::new(),
                store: StateStore::new(dir.path().join("state.json")),
                started: Instant::now(),
                stale_after: Duration::from_secs(300),
                control: control.then(|| Arc::new(PortControl::new([5, 6]))),
            };
            let mut state = agent.store.load().unwrap();
            agent.prepare_control(&mut state);
            Self { dir, agent, state }
        }
        fn new() -> Self {
            Self::start_in(tempfile::tempdir().unwrap(), true)
        }
        /// Stop, then start again on the same state file.
        fn restart(self, control: bool) -> Self {
            Self::start_in(self.dir, control)
        }
        /// Process a message captured from UniFi Network 10.6, and return the
        /// number of pending orders.
        fn receive(&mut self, captured: &str) -> usize {
            let p = format!(
                "{}/tests/fixtures/setparam/{captured}.json",
                env!("CARGO_MANIFEST_DIR")
            );
            self.receive_json(serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap())
        }
        fn receive_json(&mut self, reply: Value) -> usize {
            let mac = self.agent.identity.mac;
            self.agent.process(&reply, &mut self.state, mac);
            self.agent.control.as_ref().map_or(0, |c| c.pending())
        }
    }

    #[tokio::test]
    async fn adoption_and_unrelated_settings_never_order_a_write() {
        let mut lab = Lab::new();
        assert_eq!(lab.receive("adoption_key"), 0);
        // The very first configuration already has port 5 disabled.
        assert_eq!(lab.receive("port5_disabled"), 0, "baseline only");
        assert_eq!(lab.receive("port5_disabled"), 0, "sent again");
        assert_eq!(lab.receive("port5_enabled"), 1, "a real change");
        let mut lab = Lab::new();
        lab.receive("adoption_key");
        lab.receive("adoption_config");
        assert_eq!(lab.receive("port6_fixed_speed"), 0, "another setting");
        assert_eq!(lab.receive("port5_disabled"), 1);
    }

    #[tokio::test]
    async fn a_restart_orders_nothing_by_itself() {
        let mut lab = Lab::new();
        lab.receive("adoption_key");
        lab.receive("adoption_config");
        assert_eq!(lab.receive("port5_disabled"), 1);
        // The pending order is not kept, and the same configuration sent
        // again after the restart is not a change.
        let mut lab = lab.restart(true);
        assert!(!lab.state.port_desired.as_ref().unwrap()[&5]);
        assert_eq!(lab.receive("port5_disabled"), 0);
        // A change made while the bridge was stopped is one.
        let mut lab = lab.restart(true);
        assert_eq!(lab.receive("port5_enabled"), 1);
    }

    #[tokio::test]
    async fn a_new_adoption_starts_from_a_new_baseline() {
        // Forgotten in the controller while a port was disabled: the new
        // configuration has every port enabled, which is not an order.
        let mut lab = Lab::new();
        lab.receive("adoption_key");
        lab.receive("adoption_config");
        lab.receive("port5_disabled");
        assert_eq!(
            lab.receive_json(serde_json::json!({"_type":"setdefault"})),
            0
        );
        assert_eq!(lab.state.port_desired, None);
        lab.receive("adoption_key");
        assert_eq!(lab.receive("adoption_config"), 0);

        // Same thing when the new key arrives without a `setdefault`.
        assert_eq!(lab.receive("port5_disabled"), 1);
        let rekey = serde_json::json!({"_type": "setparam",
            "mgmt_cfg": "authkey=ffeeddccbbaa99887766554433221100\n"});
        assert_eq!(lab.receive_json(rekey), 0, "pending order dropped");
        assert_eq!(lab.receive("adoption_config"), 0);
    }

    #[tokio::test]
    async fn enabling_control_later_starts_with_a_baseline() {
        // Adopted by a read-only bridge, port 5 already disabled in UniFi.
        let mut lab = Lab::new().restart(false);
        lab.receive("adoption_key");
        lab.receive("adoption_config");
        assert_eq!(lab.receive("port5_disabled"), 0);
        assert_eq!(lab.state.port_desired, None);
        let version = lab.state.cfgversion.clone();
        // Control enabled: the next configuration is only the baseline, and
        // the reported version is left alone.
        let mut lab = lab.restart(true);
        assert_eq!(lab.state.cfgversion, version);
        assert_eq!(lab.receive("port5_disabled"), 0);
        assert_eq!(lab.receive("port5_enabled"), 1);
        // Control disabled again: the baseline is forgotten.
        let lab = lab.restart(false);
        assert_eq!(lab.agent.store.load().unwrap().port_desired, None);
    }

    #[tokio::test]
    async fn an_order_that_cannot_be_recorded_is_dropped() {
        let mut lab = Lab::new();
        lab.receive("adoption_key");
        lab.receive("adoption_config");
        // The state file becomes unwritable (its directory is now a file).
        let bad = lab.dir.path().join("file");
        std::fs::write(&bad, b"x").unwrap();
        lab.agent.store = StateStore::new(bad.join("state.json"));
        assert_eq!(lab.receive("port5_disabled"), 0);
    }

    #[tokio::test]
    async fn host_ip_from_url() {
        assert_eq!(
            resolve_host_ip("http://192.0.2.1:8080/inform")
                .await
                .as_deref(),
            Some("192.0.2.1")
        );
        assert_eq!(
            resolve_host_ip("http://[2001:db8::1]:8080/inform")
                .await
                .as_deref(),
            Some("2001:db8::1")
        );
        assert!(resolve_host_ip("http://localhost/inform").await.is_some());
        assert_eq!(resolve_host_ip("not a url").await, None);
    }
}
