//! Inform loop: periodically POST the cached status to the controller and
//! process its replies.
//!
//! The agent never talks to the switch. It only reads the [`SnapshotCache`].
//! It only ever talks to the configured inform URL: URLs suggested by the
//! controller are logged and ignored. It sends no discovery broadcast.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::backend::HardwareInfo;
use crate::codec;
use crate::payload::{self, DeviceIdentity};
use crate::poller::SnapshotCache;
use crate::response;
use crate::secret::AuthKey;
use crate::state::{AdoptionState, StateStore};

pub const DEFAULT_INFORM_INTERVAL: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const ERROR_BACKOFF: Duration = Duration::from_secs(30);
/// Delay before the immediate re-inform that follows a command
/// (`setparam`, `upgrade`, `reboot`, `cmd`...). Long enough that a controller
/// repeating a command cannot turn the loop into a fast ping-pong.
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
            let delay = match self.inform_once(&client, &id, &state).await {
                Ok(reply) => {
                    let out = response::handle(&reply, &mut state);
                    if out.kind != last_kind {
                        info!(kind = %out.kind, adopted = state.adopted, "controller reply");
                        last_kind = out.kind.clone();
                    } else {
                        debug!(kind = %out.kind, "controller reply");
                    }
                    if out.state_changed {
                        // Remember which MAC the key belongs to (see
                        // `AdoptionState::issued_for_other_mac`).
                        state.mac = state.adopted.then_some(id.mac);
                        if let Err(e) = self.store.save(&state) {
                            error!(
                                error = %e,
                                "cannot persist adoption state: the device will not \
                                 reconnect after a restart"
                            );
                        }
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
                    // Re-resolve the controller address next time (it may have moved).
                    if self.identity.inform_ip.is_empty() {
                        id.inform_ip.clear();
                    }
                    ERROR_BACKOFF
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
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
