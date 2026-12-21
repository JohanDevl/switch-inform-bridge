//! Inform loop: periodically POST the cached status to the controller and
//! process its replies.
//!
//! The agent never talks to the switch. It only reads the [`SnapshotCache`].
//! It only ever talks to the configured inform URL: URLs suggested by the
//! controller are logged and ignored. It sends no discovery broadcast.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::{debug, info, warn};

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

pub struct Agent {
    pub identity: DeviceIdentity,
    pub hardware: HardwareInfo,
    pub cache: SnapshotCache,
    pub store: StateStore,
    pub started: Instant,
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
        loop {
            if *shutdown.borrow() {
                break;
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
                        if let Err(e) = self.store.save(&state) {
                            warn!(error = %e, "cannot persist adoption state");
                        }
                    }
                    if let Some(i) = out.interval {
                        interval = i;
                    }
                    if out.inform_now {
                        Duration::from_millis(500)
                    } else {
                        interval
                    }
                }
                Err(e) => {
                    warn!(error = %e, "inform failed");
                    last_kind.clear();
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
