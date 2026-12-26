//! Backend for NETGEAR Smart Managed Plus **EMx** switches: read-only, unless
//! it is given ports to control.
//!
//! A read is one short web session: `GET /` (login page, `rand`), one
//! `POST /homepage.html` (login), `GET port_settings.html`,
//! `GET interface_stats.html`, then `GET logout.html`, always (unless the
//! switch itself closed the session). See `src/session.rs` for the safety
//! rules. The session and transport modules
//! are private: callers only get [`NetgearPlusBackend`], so no request can be
//! built outside the guarded session.
//!
//! **Port control** (opt-in, GS810EMX only) adds one operation: enabling or
//! disabling a port of an explicit list, in a session of its own: login page,
//! login, `GET port_settings.html`, at most one `POST port_settings.html`,
//! `GET port_settings.html` again (the only accepted confirmation), logout.
//! The form was documented on a GS110EMX by `python-netgear-switch-library`
//! (Apache-2.0, no code reused); a real GS810EMX accepts it too.
//!
//! Tested hardware: GS810EMX firmware 1.7.1.3 (reads, and one unused port
//! disabled then enabled). GS110EMX and XS512EM share the web UI according to
//! `py-netgear-plus` but are **untested**.

pub mod crypt;
pub mod parse;
// Private: requests can only be built by `Session`, behind its guard.
mod session;
mod transport;

use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use futures::FutureExt;
use switch_inform_core::{
    BackendError, HardwareInfo, PortMedia, PortSpec, PortState, SecretString, SwitchBackend,
    SwitchSnapshot, WriteCapabilities, WriteOutcome, WriteReport,
};
use tracing::{error, info, warn};

use parse::PortStatusRow;
pub use session::{Limits, LogoutReport, RequestLog, SessionReport};
use session::{PortWrite, Session};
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
    /// Models whose ports may be controlled.
    pub fn port_control(&self) -> bool {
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
    /// Port control. `None`: read-only, no session can send the port form.
    control: Option<Control>,
}

struct Control {
    allowed: BTreeSet<u16>,
    /// Set when a write changed something it should not have: no more writes
    /// until the bridge is restarted.
    locked: AtomicBool,
    /// Last write sent, until a read of the page shows what it did.
    unverified: Mutex<Option<SentWrite>>,
    /// The port a write left in neither its old nor the requested state. Its
    /// administrative state is then given as unknown, so that a forced speed
    /// never passes for the "enabled" that was asked for.
    odd_port: Mutex<Option<u16>>,
    /// Per allowed port, why it cannot be written now (`None`: it can). Kept
    /// to log each change once.
    readiness: Mutex<BTreeMap<u16, Option<String>>>,
}

/// A write, and the settings of every port just before it.
struct SentWrite {
    port: u16,
    enabled: bool,
    before: Vec<PortStatusRow>,
}

impl Control {
    /// Compare the page with what it was before the last write, if that was
    /// not done yet. Locks port control on any effect the write should not
    /// have had.
    fn verify_last_write(&self, now: &[PortStatusRow]) {
        let Some(w) = self.unverified.lock().ok().and_then(|mut w| w.take()) else {
            return;
        };
        let changes = unexpected_changes(&w, now);
        if changes.is_empty() {
            return;
        }
        self.locked.store(true, Ordering::SeqCst);
        let odd = now
            .iter()
            .zip(&w.before)
            .any(|(a, b)| a.port == w.port && !w.expects(b, a));
        if let (true, Ok(mut p)) = (odd, self.odd_port.lock()) {
            *p = Some(w.port);
        }
        error!(
            port = w.port,
            ?changes,
            "settings changed that this write should not have touched: port control is \
             LOCKED until the bridge is restarted; check these ports in the switch's web UI"
        );
    }

    fn is_locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    fn is_odd(&self, port: u16) -> bool {
        self.odd_port.lock().is_ok_and(|p| *p == Some(port))
    }
}

impl SentWrite {
    /// The written port may only be in its old state or in the requested one.
    fn expects(&self, before: &PortStatusRow, after: &PortStatusRow) -> bool {
        after.settings.is_set_to(self.enabled) || same_speed_setting(before, after)
    }
}

fn same_speed_setting(a: &PortStatusRow, b: &PortStatusRow) -> bool {
    let (a, b) = (&a.settings, &b.settings);
    a.physical_mode == b.physical_mode && a.physical_mode_text == b.physical_mode_text
}

fn locked() -> BackendError {
    BackendError::Refused(
        "port control is locked since a write had an unexpected effect; restart the bridge \
         once the switch's settings are checked"
            .into(),
    )
}

const USER_AGENT_READ_ONLY: &str = "Mozilla/5.0 (switch-inform-bridge; read-only)";
const USER_AGENT_CONTROL: &str = "Mozilla/5.0 (switch-inform-bridge)";

impl NetgearPlusBackend {
    /// Read-only backend for a real switch over HTTP at `host` (bare IP or
    /// name).
    pub fn http(
        model: EmxModel,
        password: SecretString,
        host: &str,
        limits: Limits,
    ) -> Result<Self, BackendError> {
        let t = HttpTransport::new(host, USER_AGENT_READ_ONLY)
            .map_err(|e| BackendError::Unreachable(format!("cannot build HTTP client: {e}")))?;
        Ok(Self::new(model, password, Arc::new(t), limits))
    }

    /// Same as [`NetgearPlusBackend::http`], also able to enable and disable
    /// the `allowed` ports, and only them.
    pub fn http_with_port_control(
        model: EmxModel,
        password: SecretString,
        host: &str,
        limits: Limits,
        allowed: BTreeSet<u16>,
    ) -> Result<Self, BackendError> {
        let t = HttpTransport::new(host, USER_AGENT_CONTROL)
            .map_err(|e| BackendError::Unreachable(format!("cannot build HTTP client: {e}")))?;
        Self::new(model, password, Arc::new(t), limits).with_port_control(allowed)
    }

    pub(crate) fn with_port_control(
        mut self,
        allowed: BTreeSet<u16>,
    ) -> Result<Self, BackendError> {
        if !self.model.port_control() {
            return Err(BackendError::Unsupported);
        }
        self.control = Some(Control {
            allowed,
            locked: AtomicBool::new(false),
            unverified: Mutex::new(None),
            odd_port: Mutex::new(None),
            readiness: Mutex::new(BTreeMap::new()),
        });
        Ok(self)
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
            control: None,
        }
    }

    /// Requests, logout result and duration of the last read (no secrets).
    pub fn last_report(&self) -> Option<SessionReport> {
        self.last_report.lock().ok().and_then(|r| r.clone())
    }

    /// Login page, model check, login. Returns the model the page announces.
    async fn log_in(&self, s: &mut Session) -> Result<Option<String>, BackendError> {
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
        Ok(model_read)
    }

    async fn port_rows(&self, s: &mut Session) -> Result<Vec<PortStatusRow>, BackendError> {
        let html = s.port_settings().await?;
        parse::port_settings(&html, self.model.port_count())
            .map_err(|e| BackendError::Parse(e.to_string()))
    }

    /// Link and administrative state of a row; counters at 0.
    fn port_state(&self, row: &PortStatusRow) -> PortState {
        // Without port control the administrative state is not reported, as
        // in the read-only versions.
        let admin_read = self
            .control
            .as_ref()
            .filter(|c| !c.is_odd(row.port))
            .and_then(|_| row.settings.enabled());
        PortState {
            index: row.port,
            up: row.up,
            speed_mbps: row.speed_mbps,
            full_duplex: row.full_duplex,
            enabled: admin_read.unwrap_or(true),
            admin_read,
            rx_bytes: 0,
            tx_bytes: 0,
            rx_crc_errors: 0,
            description: row.description.clone(),
        }
    }

    /// Log, once per change, whether each allowed port could be written with
    /// its current settings. Sends nothing.
    fn log_readiness(&self, rows: &[PortStatusRow]) {
        let Some(c) = &self.control else { return };
        let Ok(mut known) = c.readiness.lock() else {
            return;
        };
        for row in rows.iter().filter(|r| c.allowed.contains(&r.port)) {
            let blocker = PortWrite::from_settings(row.port, true, &row.settings).err();
            if known.get(&row.port) == Some(&blocker) {
                continue;
            }
            match &blocker {
                None => info!(
                    port = row.port,
                    enabled = ?row.settings.enabled(),
                    label = ?row.settings.label,
                    "port control: this port can be controlled"
                ),
                Some(reason) => {
                    warn!(port = row.port, %reason, "port control: this port CANNOT be controlled")
                }
            }
            known.insert(row.port, blocker);
        }
    }

    async fn read_pages(&self, s: &mut Session) -> Result<SwitchSnapshot, BackendError> {
        let model_read = self.log_in(s).await?;
        let status = self.port_rows(s).await?;
        if let Some(c) = &self.control {
            c.verify_last_write(&status);
        }
        self.log_readiness(&status);
        let ports = self.model.port_count();
        let stats_html = s.interface_stats().await?;
        let stats = parse::interface_stats(&stats_html, ports)
            .map_err(|e| BackendError::Parse(e.to_string()))?;
        let ports = status
            .iter()
            .zip(stats.iter())
            .map(|(st, c)| PortState {
                rx_bytes: c.rx_bytes,
                tx_bytes: c.tx_bytes,
                rx_crc_errors: c.crc_errors,
                ..self.port_state(st)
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

    /// Requests of a write session, logout excluded. An error means "nothing
    /// written" only while [`Session::write_sent`] is false.
    async fn write_pages(
        &self,
        control: &Control,
        s: &mut Session,
        port: u16,
        enabled: bool,
    ) -> Result<WriteReport, BackendError> {
        if self.log_in(s).await?.is_none() {
            return Err(BackendError::Refused(
                "the login page does not announce a model".into(),
            ));
        }
        let before = self.port_rows(s).await?;
        control.verify_last_write(&before);
        if control.is_locked() {
            return Err(locked());
        }
        let row = find_row(&before, port)?;
        let write = PortWrite::from_settings(port, enabled, &row.settings)
            .map_err(BackendError::Refused)?;
        if row.settings.enabled() == Some(enabled) {
            return Ok(WriteReport {
                outcome: WriteOutcome::AlreadySet,
                observed: before.iter().map(|r| self.port_state(r)).collect(),
            });
        }
        info!(port, enabled, "writing the port setting");
        // Kept until the page is read again, by this session or a later one.
        if let Ok(mut w) = control.unverified.lock() {
            *w = Some(SentWrite {
                port,
                enabled,
                before: before.clone(),
            });
        }
        let reply = s.write_port(&write).await;
        if !s.write_sent() {
            // Refused by the session's guard: there is nothing to verify.
            if let Ok(mut w) = control.unverified.lock() {
                *w = None;
            }
        }
        let reply = reply?;
        // The GS110EMX is documented to answer `SUCCESS`; the GS810EMX sends
        // its port page. Neither proves anything: the read-back decides.
        if reply.trim() != "SUCCESS" && !parse::is_port_settings_page(&reply) {
            warn!(
                port,
                bytes = reply.len(),
                reply = ?s.excerpt(&reply),
                "unexpected reply to the port write"
            );
        }
        let after = self.port_rows(s).await?;
        control.verify_last_write(&after);
        let now = find_row(&after, port)?;
        let outcome = if now.settings.is_set_to(enabled) {
            WriteOutcome::Confirmed
        } else if same_speed_setting(find_row(&before, port)?, now) {
            WriteOutcome::NotApplied
        } else {
            WriteOutcome::Unexpected(format!(
                "PHYSICAL_MODE {:?}, text {:?}",
                now.settings.physical_mode, now.settings.physical_mode_text
            ))
        };
        Ok(WriteReport {
            outcome,
            observed: after.iter().map(|r| self.port_state(r)).collect(),
        })
    }

    /// Log out, log and keep the report of a session.
    async fn close(&self, s: Session) {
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
    }
}

fn find_row(rows: &[PortStatusRow], port: u16) -> Result<&PortStatusRow, BackendError> {
    rows.iter()
        .find(|r| r.port == port)
        .ok_or_else(|| BackendError::Refused(format!("port {port} is not on the switch's page")))
}

/// Settings that changed since the write, apart from the written port going
/// to the requested state. Link state and speed are not settings.
fn unexpected_changes(w: &SentWrite, after: &[PortStatusRow]) -> Vec<String> {
    let mut out = Vec::new();
    for (before, after) in w.before.iter().zip(after) {
        let speed_ok = if before.port == w.port {
            w.expects(before, after)
        } else {
            before.settings.physical_mode == after.settings.physical_mode
        };
        let (b, a, n) = (&before.settings, &after.settings, before.port);
        if !speed_ok {
            out.push(format!(
                "port {n} speed setting: {:?} ({:?}) -> {:?} ({:?})",
                b.physical_mode_text, b.physical_mode, a.physical_mode_text, a.physical_mode
            ));
        }
        if b.flow_control != a.flow_control {
            out.push(format!(
                "port {n} flow control: {:?} -> {:?}",
                b.flow_control, a.flow_control
            ));
        }
        if (&b.label, &b.label_doubt) != (&a.label, &a.label_doubt) {
            out.push(format!(
                "port {n} label: {:?} -> {:?}",
                b.label_doubt.as_ref().unwrap_or(&b.label),
                a.label_doubt.as_ref().unwrap_or(&a.label)
            ));
        }
        if b.number_cell != a.number_cell {
            out.push(format!(
                "port {n} number cell: {:?} -> {:?}",
                b.number_cell, a.number_cell
            ));
        }
    }
    out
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
        self.close(s).await;
        match res {
            Ok(r) => r,
            Err(_) => Err(BackendError::Parse("parser panicked".into())),
        }
    }

    fn write_capabilities(&self) -> WriteCapabilities {
        WriteCapabilities {
            port_enable: self.control.is_some(),
            ..Default::default()
        }
    }

    async fn set_port_enabled(
        &self,
        port: u16,
        enabled: bool,
    ) -> Result<WriteReport, BackendError> {
        let Some(control) = &self.control else {
            return Err(BackendError::Unsupported);
        };
        if !control.allowed.contains(&port) {
            return Err(BackendError::Refused(format!(
                "port {port} is not in the list of allowed ports"
            )));
        }
        if control.is_locked() {
            return Err(locked());
        }
        let Ok(_guard) = self.busy.try_lock() else {
            return Err(BackendError::Guard(
                "a session is already in progress".into(),
            ));
        };
        let mut s = Session::for_port_write(
            self.transport.clone(),
            self.limits.for_port_write(),
            port,
            enabled,
        );
        let res = AssertUnwindSafe(self.write_pages(control, &mut s, port, enabled))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(BackendError::Parse("parser panicked".into())));
        let sent = s.write_sent();
        self.close(s).await;
        match res {
            Err(e) if sent => Ok(WriteReport {
                outcome: WriteOutcome::Uncertain(e.to_string()),
                observed: Vec::new(),
            }),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests;
