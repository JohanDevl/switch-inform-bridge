//! Read-only backend for NETGEAR Smart Managed Plus **EMx** switches.
//!
//! A read is one short web session: `GET /` (login page, `rand`), one
//! `POST /homepage.html` (login), `GET port_settings.html`,
//! `GET interface_stats.html`, then `GET logout.html`, always. See
//! `src/session.rs` for the safety rules. The session and transport modules
//! are private: callers only get [`NetgearPlusBackend`], so no request can be
//! built outside the guarded session. This crate contains no code able to
//! change a setting on the switch.
//!
//! Tested hardware: GS810EMX firmware 1.7.1.3. GS110EMX and XS512EM share the
//! web UI according to `py-netgear-plus` but are **untested**.

pub mod crypt;
pub mod parse;
// Private: requests can only be built by `Session`, behind its guard.
mod session;
mod transport;

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use futures::FutureExt;
use switch_inform_core::{
    BackendError, HardwareInfo, PortMedia, PortSpec, PortState, SecretString, SwitchBackend,
    SwitchSnapshot,
};
use tracing::{info, warn};

use session::Session;
pub use session::{Limits, LogoutReport, RequestLog, SessionReport};
use transport::{FixtureTransport, HttpTransport, Transport};

/// Supported models of the EMx family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmxModel {
    /// Nighthawk SX10: ports 1-2 10G multi-gig RJ45, ports 3-10 1G. Tested.
    Gs810emx,
    /// Ports 1-8 1G, ports 9-10 10G multi-gig RJ45. Untested.
    Gs110emx,
    /// 12 x 10G RJ45 (11-12 combo SFP+). Untested.
    Xs512em,
}

impl EmxModel {
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "GS810EMX" => Some(Self::Gs810emx),
            "GS110EMX" => Some(Self::Gs110emx),
            "XS512EM" => Some(Self::Xs512em),
            _ => None,
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::Gs810emx => "GS810EMX",
            Self::Gs110emx => "GS110EMX",
            Self::Xs512em => "XS512EM",
        }
    }
    pub fn tested(&self) -> bool {
        matches!(self, Self::Gs810emx)
    }
    pub fn hardware(&self) -> HardwareInfo {
        let speeds: Vec<u32> = match self {
            Self::Gs810emx => (1..=10)
                .map(|i| if i <= 2 { 10_000 } else { 1_000 })
                .collect(),
            Self::Gs110emx => (1..=10)
                .map(|i| if i >= 9 { 10_000 } else { 1_000 })
                .collect(),
            Self::Xs512em => vec![10_000; 12],
        };
        HardwareInfo {
            vendor: "NETGEAR".into(),
            model: self.name().into(),
            poe: false,
            ports: speeds
                .into_iter()
                .enumerate()
                .map(|(i, s)| PortSpec {
                    index: i as u16 + 1,
                    media: PortMedia::Copper,
                    max_speed_mbps: s,
                })
                .collect(),
        }
    }
    pub fn port_count(&self) -> u16 {
        self.hardware().ports.len() as u16
    }
}

pub struct NetgearPlusBackend {
    model: EmxModel,
    password: SecretString,
    transport: Arc<dyn Transport>,
    limits: Limits,
    /// Process-wide single session: a read that finds it busy is refused.
    busy: tokio::sync::Mutex<()>,
    last_report: Mutex<Option<SessionReport>>,
}

impl NetgearPlusBackend {
    /// Backend reading a real switch over HTTP at `host` (bare IP or name).
    pub fn http(
        model: EmxModel,
        password: SecretString,
        host: &str,
        limits: Limits,
    ) -> Result<Self, BackendError> {
        let t = HttpTransport::new(host)
            .map_err(|e| BackendError::Unreachable(format!("cannot build HTTP client: {e}")))?;
        Ok(Self::new(model, password, Arc::new(t), limits))
    }

    /// Lab backend serving the anonymised pages of `dir`; no switch is contacted.
    pub fn fixtures(model: EmxModel, dir: impl Into<std::path::PathBuf>, limits: Limits) -> Self {
        Self::new(
            model,
            SecretString::new("fixture".into()),
            Arc::new(FixtureTransport::new(dir)),
            limits,
        )
    }

    pub(crate) fn new(
        model: EmxModel,
        password: SecretString,
        transport: Arc<dyn Transport>,
        limits: Limits,
    ) -> Self {
        Self {
            model,
            password,
            transport,
            limits,
            busy: tokio::sync::Mutex::new(()),
            last_report: Mutex::new(None),
        }
    }

    /// Requests, logout result and duration of the last read (no secrets).
    pub fn last_report(&self) -> Option<SessionReport> {
        self.last_report.lock().ok().and_then(|r| r.clone())
    }

    async fn read_pages(&self, s: &mut Session) -> Result<SwitchSnapshot, BackendError> {
        let (rand, model_read) = s.login_page().await?;
        if let Some(m) = &model_read {
            if !m.eq_ignore_ascii_case(self.model.name()) {
                // Stop before logging in: this is not the switch we were told about.
                return Err(BackendError::Guard(format!(
                    "login page announces {m}, configured model is {}",
                    self.model.name()
                )));
            }
        }
        s.login(&self.password, &rand).await?;
        let ports = self.model.port_count();
        let status_html = s.port_settings().await?;
        let status = parse::port_settings(&status_html, ports)
            .map_err(|e| BackendError::Parse(e.to_string()))?;
        let stats_html = s.interface_stats().await?;
        let stats = parse::interface_stats(&stats_html, ports)
            .map_err(|e| BackendError::Parse(e.to_string()))?;
        let ports = status
            .iter()
            .zip(stats.iter())
            .map(|(st, c)| PortState {
                index: st.port,
                up: st.up,
                speed_mbps: st.speed_mbps,
                full_duplex: st.full_duplex,
                enabled: true,
                rx_bytes: c.rx_bytes,
                tx_bytes: c.tx_bytes,
                rx_crc_errors: c.crc_errors,
                description: st.description.clone(),
            })
            .collect();
        Ok(SwitchSnapshot {
            taken_at: SystemTime::now(),
            model_read,
            firmware_read: None,
            ports,
            mac_table: Vec::new(),
            uptime_s: None,
        })
    }
}

#[async_trait]
impl SwitchBackend for NetgearPlusBackend {
    fn hardware(&self) -> HardwareInfo {
        self.model.hardware()
    }

    async fn read(&self) -> Result<SwitchSnapshot, BackendError> {
        let Ok(_guard) = self.busy.try_lock() else {
            return Err(BackendError::Guard(
                "a session is already in progress".into(),
            ));
        };
        let mut s = Session::new(self.transport.clone(), self.limits);
        // Catch panics so that the logout below always runs.
        let res = AssertUnwindSafe(self.read_pages(&mut s))
            .catch_unwind()
            .await;
        let report = s.finish().await;
        if report.logout.attempted && !report.logout.redirected_to_login {
            warn!(logout = ?report.logout, "logout not confirmed by the switch");
        } else {
            info!(
                elapsed_ms = report.elapsed_ms,
                posts = report.posts,
                logout = report.logout.attempted,
                "switch session closed"
            );
        }
        if let Ok(mut r) = self.last_report.lock() {
            *r = Some(report);
        }
        match res {
            Ok(r) => r,
            Err(_) => Err(BackendError::Parse("parser panicked".into())),
        }
    }
}

#[cfg(test)]
mod tests;
