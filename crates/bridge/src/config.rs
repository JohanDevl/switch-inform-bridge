//! TOML configuration.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use switch_inform_core::payload::UplinkNeighbor;
use switch_inform_core::{Mac, SecretString};

/// Environment variable holding the switch password (alternative to `password_file`).
pub const PASSWORD_ENV: &str = "SIB_SWITCH_PASSWORD";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub switch: SwitchCfg,
    #[serde(default)]
    pub poll: PollCfg,
    pub inform: InformCfg,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchCfg {
    /// Backend driver. Only `netgear-plus` exists today.
    pub driver: String,
    /// Model handled by the driver (e.g. `GS810EMX`).
    pub model: String,
    /// Address of the switch web UI (IP or host name, plain HTTP).
    #[serde(default)]
    pub host: String,
    /// File containing the web UI password (first line). If absent, the
    /// password is read from the `SIB_SWITCH_PASSWORD` environment variable.
    pub password_file: Option<PathBuf>,
    /// Lab mode: serve pages from this directory instead of contacting a switch.
    pub fixtures_dir: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollCfg {
    /// Seconds between two reads of the switch (minimum 60).
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
    /// Upper bound of the back-off after failures.
    #[serde(default = "default_backoff")]
    pub max_backoff_secs: u64,
    /// After this many read intervals without a successful read, informs are
    /// paused (the controller shows the device offline) instead of reporting
    /// a frozen state. Minimum 2.
    #[serde(default = "default_stale_after")]
    pub stale_after_intervals: u32,
}

fn default_interval() -> u64 {
    60
}
fn default_backoff() -> u64 {
    900
}
fn default_stale_after() -> u32 {
    switch_inform_core::poller::DEFAULT_STALE_AFTER_INTERVALS
}

impl Default for PollCfg {
    fn default() -> Self {
        Self {
            interval_secs: default_interval(),
            max_backoff_secs: default_backoff(),
            stale_after_intervals: default_stale_after(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InformCfg {
    /// Controller inform URL, e.g. `http://192.0.2.1:8080/inform`.
    pub url: String,
    /// MAC address presented to the controller. Use a locally administered one.
    pub mac: Mac,
    /// IP reported to the controller (informational).
    pub ip: String,
    #[serde(default = "default_hostname")]
    pub hostname: String,
    /// UniFi model code to impersonate, or `auto` (chosen from the port layout).
    #[serde(default = "default_auto")]
    pub unifi_model: String,
    /// Firmware version reported to the controller.
    #[serde(default = "default_firmware")]
    pub firmware: String,
    /// Uplink port (1-based).
    #[serde(default = "default_uplink")]
    pub uplink_port: u16,
    /// Adoption state file (holds the device key, created 0600).
    pub state_file: PathBuf,
    /// Device on the other end of the uplink cable (optional), reported to
    /// the controller as an LLDP neighbour of `uplink_port`.
    pub uplink_neighbor: Option<UplinkNeighborCfg>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkNeighborCfg {
    /// MAC of the upstream device, as shown for it in the controller.
    pub chassis_mac: Mac,
    /// 1-based port number of the upstream device the switch is plugged into.
    pub port: u16,
    /// LLDP port ID to report. Defaults to `Port <port>`, what UniFi devices send.
    pub port_id: Option<String>,
}

fn default_hostname() -> String {
    "switch-inform-bridge".into()
}
fn default_auto() -> String {
    "auto".into()
}
/// The controller flags a device as upgradable whenever its version differs
/// from the latest release it knows for the model (even a higher one). This is
/// the latest USW release known to Network 10.6 (Dec. 2026); upgrade requests
/// are ignored anyway, a mismatch only shows an "update available" badge.
pub const DEFAULT_FIRMWARE: &str = "7.6.11.17272";
fn default_firmware() -> String {
    DEFAULT_FIRMWARE.into()
}
fn default_uplink() -> u16 {
    1
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.switch.fixtures_dir.is_none() && self.switch.host.trim().is_empty() {
            bail!("switch.host is required (or switch.fixtures_dir for lab mode)");
        }
        if self.switch.host.contains('/') || self.switch.host.contains('@') {
            bail!("switch.host must be a bare IP or host name");
        }
        if !(self.inform.url.starts_with("http://") || self.inform.url.starts_with("https://")) {
            bail!("inform.url must be an http(s) URL");
        }
        if self.poll.interval_secs < 60 {
            bail!("poll.interval_secs must be >= 60 (the switch web UI is fragile)");
        }
        if self.poll.stale_after_intervals < 2 {
            bail!("poll.stale_after_intervals must be >= 2");
        }
        if self.inform.uplink_port == 0 {
            bail!("inform.uplink_port is 1-based");
        }
        if let Some(n) = &self.inform.uplink_neighbor {
            if n.port == 0 {
                bail!("inform.uplink_neighbor.port is 1-based");
            }
            if n.chassis_mac == self.inform.mac {
                bail!("inform.uplink_neighbor.chassis_mac is the bridge's own MAC (inform.mac)");
            }
            if n.chassis_mac == Mac::default() {
                bail!("inform.uplink_neighbor.chassis_mac must not be 00:00:00:00:00:00");
            }
        }
        Ok(())
    }

    /// The configured uplink neighbour, in the form the payload builder uses.
    pub fn uplink_neighbor(&self) -> Option<UplinkNeighbor> {
        self.inform
            .uplink_neighbor
            .as_ref()
            .map(|n| UplinkNeighbor::new(n.chassis_mac, n.port, n.port_id.clone()))
    }

    pub fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.poll.interval_secs)
    }
    pub fn max_backoff(&self) -> Duration {
        Duration::from_secs(self.poll.max_backoff_secs)
    }

    /// Read the password from `password_file` or the environment. Never logged.
    pub fn password(&self) -> Result<SecretString> {
        let pw = match &self.switch.password_file {
            Some(p) => {
                let text = std::fs::read_to_string(p)
                    .with_context(|| format!("reading password file {}", p.display()))?;
                SecretString::new(text.lines().next().unwrap_or("").to_string())
            }
            None => SecretString::new(std::env::var(PASSWORD_ENV).unwrap_or_default()),
        };
        if pw.is_empty() {
            bail!("no switch password: set switch.password_file or {PASSWORD_ENV}");
        }
        Ok(pw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../config.example.toml");

    #[test]
    fn example_config_is_valid_and_uses_documentation_values() {
        let cfg: Config = toml::from_str(EXAMPLE).unwrap();
        cfg.validate().unwrap();
        assert!(cfg.switch.host.starts_with("192.0.2."));
        assert!(cfg.inform.mac.is_locally_administered());
        assert_eq!(cfg.poll.interval_secs, 60);
    }

    /// The example with its commented `[inform.uplink_neighbor]` block enabled.
    fn example_with_neighbor() -> String {
        EXAMPLE
            .lines()
            .map(|l| match l.strip_prefix("# ") {
                Some(rest)
                    if rest.starts_with("[inform.uplink_neighbor]")
                        || rest.starts_with("chassis_mac")
                        || rest.starts_with("port") =>
                {
                    rest
                }
                _ => l,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn no_uplink_neighbor_by_default() {
        let cfg: Config = toml::from_str(EXAMPLE).unwrap();
        assert!(cfg.inform.uplink_neighbor.is_none());
        assert!(cfg.uplink_neighbor().is_none());
    }

    #[test]
    fn example_uplink_neighbor_block_is_valid_and_documentation_only() {
        let cfg: Config = toml::from_str(&example_with_neighbor()).unwrap();
        cfg.validate().unwrap();
        let n = cfg.uplink_neighbor().expect("block enabled");
        // RFC 7042 documentation MAC range.
        assert!(n.chassis_mac.to_string().starts_with("00:00:5e:00:53:"));
        assert_eq!(n.port, 5);
        assert_eq!(n.port_id, "Port 5");
    }

    #[test]
    fn uplink_neighbor_port_id_defaults_to_port_n() {
        let text = format!(
            "{EXAMPLE}\n[inform.uplink_neighbor]\nchassis_mac = \"00:00:5e:00:53:fe\"\nport = 3\n"
        );
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.uplink_neighbor().unwrap().port_id, "Port 3");
    }

    #[test]
    fn invalid_uplink_neighbors_are_rejected() {
        for (block, why) in [
            ("chassis_mac = \"00:00:5e:00:53:fe\"\nport = 0", "port 0"),
            ("chassis_mac = \"02:00:00:00:00:01\"\nport = 5", "own MAC"),
            ("chassis_mac = \"00:00:00:00:00:00\"\nport = 5", "zero MAC"),
        ] {
            let text = format!("{EXAMPLE}\n[inform.uplink_neighbor]\n{block}\n");
            let cfg: Config = toml::from_str(&text).unwrap();
            assert!(cfg.validate().is_err(), "{why} accepted");
        }
        let text = format!(
            "{EXAMPLE}\n[inform.uplink_neighbor]\nchassis_mac = \"00:00:5e:00:53:fe\"\nport = 5\nname = \"x\"\n"
        );
        assert!(
            toml::from_str::<Config>(&text).is_err(),
            "unknown keys are refused"
        );
        let text =
            format!("{EXAMPLE}\n[inform.uplink_neighbor]\nchassis_mac = \"nope\"\nport = 5\n");
        assert!(toml::from_str::<Config>(&text).is_err());
    }

    #[test]
    fn the_switch_own_mac_is_accepted() {
        // "Real MAC" mode: a universally administered address is valid.
        let text = EXAMPLE.replace("mac = \"02:00:00:00:00:01\"", "mac = \"00:00:5e:00:53:01\"");
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.validate().unwrap();
        assert!(!cfg.inform.mac.is_locally_administered());
    }

    #[test]
    fn fast_polling_is_rejected() {
        let text = EXAMPLE.replace("interval_secs = 60", "interval_secs = 10");
        let cfg: Config = toml::from_str(&text).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn password_from_file_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pw");
        std::fs::write(&p, "s3cret\nignored\n").unwrap();
        let mut cfg: Config = toml::from_str(EXAMPLE).unwrap();
        cfg.switch.password_file = Some(p);
        assert_eq!(cfg.password().unwrap().expose(), "s3cret");
    }
}
