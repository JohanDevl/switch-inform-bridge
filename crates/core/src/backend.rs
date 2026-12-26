//! The driver interface every switch family implements.
//!
//! A backend *describes* the hardware (port count, media, maximum speed per
//! port) and *reads* its live state. The only write operation a backend may
//! implement today is [`SwitchBackend::set_port_enabled`]. It is off unless the
//! configuration enables it (`[control]`) and the backend was built with an
//! explicit list of ports; every other write defaults to
//! [`BackendError::Unsupported`] and nothing in the bridge calls it.

use std::time::SystemTime;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::mac::Mac;

/// Physical medium of a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortMedia {
    /// RJ45 copper.
    Copper,
    /// SFP / SFP+ cage.
    Sfp,
}

/// Static description of one port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortSpec {
    /// 1-based index as printed on the switch.
    pub index: u16,
    pub media: PortMedia,
    /// Highest negotiable speed in Mbit/s.
    pub max_speed_mbps: u32,
}

/// Static description of the managed switch, provided by the backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareInfo {
    pub vendor: String,
    /// Model as configured/expected (e.g. "GS810EMX").
    pub model: String,
    pub ports: Vec<PortSpec>,
    pub poe: bool,
}

impl HardwareInfo {
    pub fn port_count(&self) -> usize {
        self.ports.len()
    }
    pub fn max_speed_mbps(&self) -> u32 {
        self.ports
            .iter()
            .map(|p| p.max_speed_mbps)
            .max()
            .unwrap_or(0)
    }
}

/// Live state of one port.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortState {
    pub index: u16,
    pub up: bool,
    /// Negotiated speed in Mbit/s (0 when down).
    pub speed_mbps: u32,
    pub full_duplex: bool,
    /// Administrative state reported to the controller. Drivers that do not
    /// read it report `true`.
    pub enabled: bool,
    /// Administrative state actually read from the device. `None` when the
    /// driver does not read it (always the case without port control) or
    /// cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_read: Option<bool>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_crc_errors: u64,
    /// Port description configured on the switch, if any.
    pub description: Option<String>,
}

/// One forwarding-table entry, if the backend can read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacEntry {
    pub mac: Mac,
    pub port: u16,
    pub vlan: u16,
}

/// A complete read of the switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchSnapshot {
    pub taken_at: SystemTime,
    /// Model string read from the device itself (login page title), if any.
    pub model_read: Option<String>,
    /// Firmware read from the device, if available without extra pages.
    pub firmware_read: Option<String>,
    pub ports: Vec<PortState>,
    /// Empty when the backend cannot read the forwarding table.
    pub mac_table: Vec<MacEntry>,
    /// Device uptime in seconds, if the backend can read it.
    pub uptime_s: Option<u64>,
}

/// Write capabilities of a backend instance. Only `port_enable` can be true
/// in this release, and only when the backend was built with port control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteCapabilities {
    pub port_enable: bool,
    pub port_vlan: bool,
    pub port_name: bool,
    pub reboot: bool,
}

/// What a [`SwitchBackend::set_port_enabled`] session led to, once it logged in
/// and got far enough to know. Only the read-back counts: the device's own
/// "success" reply is never taken as a confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The write was sent and the read-back shows the requested state.
    Confirmed,
    /// The port already was in the requested state: nothing was sent.
    AlreadySet,
    /// The write was sent but the read-back shows the old state.
    NotApplied,
    /// The write was sent and the read-back shows neither the old state nor
    /// the requested one (e.g. a forced speed). Never tried again.
    Unexpected(String),
    /// The write was sent and its effect is unknown (no usable read-back).
    /// The next regular read tells.
    Uncertain(String),
}

/// Result of one write session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReport {
    pub outcome: WriteOutcome,
    /// Ports as last seen during the session: link and administrative state
    /// only, counters are not read and left at 0. Empty when unknown.
    pub observed: Vec<PortState>,
}

/// Errors of a session. For `set_port_enabled`, an error always means that
/// **no write was sent** (otherwise: [`WriteOutcome::Uncertain`]).
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("switch unreachable: {0}")]
    Unreachable(String),
    #[error("login refused (wrong password or another web session is open)")]
    LoginRefused,
    #[error("request blocked by the safety guard: {0}")]
    Guard(String),
    #[error("unexpected page content: {0}")]
    Parse(String),
    #[error("deadline exceeded")]
    Deadline,
    #[error("operation not supported by this backend")]
    Unsupported,
    /// The write cannot be made safely; trying again would not help.
    #[error("write refused: {0}")]
    Refused(String),
}

/// Driver for one switch family.
///
/// Implementations must guarantee, inside [`SwitchBackend::read`]:
/// * at most one session with the device at a time;
/// * the session is closed (logout) before `read` returns, on every path;
/// * bounded duration (per-request timeout and global deadline).
///
/// The same rules apply to [`SwitchBackend::set_port_enabled`], which must also
/// send at most one write per session and never send it twice.
///
/// The bridge calls both only from its single poll task, never per inform and
/// never concurrently.
#[async_trait]
pub trait SwitchBackend: Send + Sync {
    /// Static hardware description (no I/O).
    fn hardware(&self) -> HardwareInfo;

    /// Read the live state (one complete session: login, read pages, logout).
    async fn read(&self) -> Result<SwitchSnapshot, BackendError>;

    /// Write capabilities. Defaults to none.
    fn write_capabilities(&self) -> WriteCapabilities {
        WriteCapabilities::default()
    }

    /// Enable or disable one port, in one complete session: login, check the
    /// current state, at most one write, read back, logout.
    async fn set_port_enabled(
        &self,
        _port: u16,
        _enabled: bool,
    ) -> Result<WriteReport, BackendError> {
        Err(BackendError::Unsupported)
    }

    /// Placeholder: set native/tagged VLANs. Not implemented by any backend.
    async fn set_port_vlans(
        &self,
        _port: u16,
        _native: u16,
        _tagged: &[u16],
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }
}
