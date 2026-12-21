//! The driver interface every switch family implements.
//!
//! A backend *describes* the hardware (port count, media, maximum speed per
//! port) and *reads* its live state. Write operations exist on the trait only
//! so the shape of a future "step 2" is fixed: they all default to
//! [`BackendError::Unsupported`], no backend implements them and nothing in the
//! bridge calls them. There is no configuration switch to enable writes; adding
//! one is part of the step 2 design and review.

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
    /// Administrative state if known.
    pub enabled: bool,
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

/// Write capabilities a backend may advertise (all false in this release).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteCapabilities {
    pub port_enable: bool,
    pub port_vlan: bool,
    pub port_name: bool,
    pub reboot: bool,
}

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
}

/// Driver for one switch family.
///
/// Implementations must guarantee, inside [`SwitchBackend::read`]:
/// * at most one session with the device at a time;
/// * the session is closed (logout) before `read` returns, on every path;
/// * bounded duration (per-request timeout and global deadline).
///
/// The bridge calls `read` only from its single poll task, never per inform.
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

    /// Step 2 placeholder: enable/disable a port. Not implemented by any backend.
    async fn set_port_enabled(&self, _port: u16, _enabled: bool) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }

    /// Step 2 placeholder: set native/tagged VLANs. Not implemented by any backend.
    async fn set_port_vlans(
        &self,
        _port: u16,
        _native: u16,
        _tagged: &[u16],
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }
}
