//! TOML configuration.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use switch_inform_core::payload::{StaticClient, UplinkNeighbor};
use switch_inform_core::{HardwareInfo, Mac, SecretString};

/// Environment variable holding the switch password (alternative to `password_file`).
pub const PASSWORD_ENV: &str = "SIB_SWITCH_PASSWORD";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub switch: SwitchCfg,
    #[serde(default)]
    pub poll: PollCfg,
    pub inform: InformCfg,
    #[serde(default)]
    pub control: ControlCfg,
}

/// Port control: applying "enable/disable port" from the controller. Off by
/// default; without it the bridge is read-only.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlCfg {
    #[serde(default)]
    pub enabled: bool,
    /// Ports (1-based) the controller may enable and disable. Never the uplink
    /// port, and never the port of the host the bridge runs on.
    #[serde(default)]
    pub allowed_ports: Vec<u16>,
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
    /// Uplink port (1-based), 1 if absent. Required by port control. Use
    /// [`InformCfg::uplink_port`].
    pub uplink_port: Option<u16>,
    /// Adoption state file (holds the device key, created 0600).
    pub state_file: PathBuf,
    /// Device on the other end of the uplink cable (optional), reported to
    /// the controller as an LLDP neighbour of `uplink_port`.
    pub uplink_neighbor: Option<UplinkNeighborCfg>,
    /// Clients known to be plugged into a given port (optional). The switch
    /// cannot read its MAC table: this list is declarative, see README.
    #[serde(default)]
    pub static_clients: Vec<StaticClientCfg>,
}

impl InformCfg {
    pub fn uplink_port(&self) -> u16 {
        self.uplink_port.unwrap_or(1)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticClientCfg {
    /// MAC of the client.
    pub mac: Mac,
    /// 1-based switch port the client is plugged into (not the uplink port).
    pub port: u16,
    /// Free text for the reader of the configuration; never sent.
    pub name: Option<String>,
}

impl StaticClientCfg {
    fn label(&self) -> String {
        match self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            Some(n) => format!("{} ({n})", self.mac),
            None => self.mac.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkNeighborCfg {
    /// MAC of the upstream device, as shown for it in the controller.
    pub chassis_mac: Mac,
    /// 1-based port number of the upstream device the switch is plugged into.
    pub port: u16,
    /// MAC address of that port on the upstream device (a UniFi gateway
    /// lists it in its `port_table[].mac`). Sent as the LLDP port ID, the way
    /// UniFi devices report their upstream port. Exclusive with `port_id`.
    pub port_mac: Option<Mac>,
    /// Free-form LLDP port ID to report instead. Defaults to `Port <port>`.
    pub port_id: Option<String>,
}

impl UplinkNeighborCfg {
    /// LLDP port ID to report: `port_mac`, else `port_id`, else (later)
    /// `Port <port>`.
    fn reported_port_id(&self) -> Option<String> {
        self.port_mac
            .map(|m| m.to_string())
            .or_else(|| self.port_id.clone())
    }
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
        if self.inform.uplink_port() == 0 {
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
            if n.chassis_mac.is_multicast() {
                bail!("inform.uplink_neighbor.chassis_mac must be a unicast MAC (not multicast/broadcast)");
            }
            if let Some(m) = n.port_mac {
                if n.port_id.is_some() {
                    bail!("inform.uplink_neighbor: set port_mac or port_id, not both");
                }
                if m == Mac::default() || m.is_multicast() {
                    bail!("inform.uplink_neighbor.port_mac must be a unicast MAC");
                }
                if m == self.inform.mac {
                    bail!("inform.uplink_neighbor.port_mac is the bridge's own MAC (inform.mac)");
                }
            }
        }
        self.validate_control()?;
        let mut seen = std::collections::HashSet::new();
        for c in &self.inform.static_clients {
            let who = c.label();
            if c.mac == Mac::default() || c.mac.is_multicast() {
                bail!("inform.static_clients: {who} is not a unicast MAC");
            }
            if c.mac == self.inform.mac {
                bail!("inform.static_clients: {who} is the bridge's own MAC (inform.mac)");
            }
            if self
                .inform
                .uplink_neighbor
                .as_ref()
                .is_some_and(|n| n.chassis_mac == c.mac)
            {
                bail!("inform.static_clients: {who} is the uplink neighbour (upstream device)");
            }
            if c.port == 0 {
                bail!("inform.static_clients: {who}: port is 1-based");
            }
            if c.port == self.inform.uplink_port() {
                bail!(
                    "inform.static_clients: {who} is on uplink_port {}: clients upstream \
                     of the switch must not be declared behind it",
                    c.port
                );
            }
            if !seen.insert(c.mac) {
                bail!("inform.static_clients: {who} is declared more than once");
            }
        }
        Ok(())
    }

    /// The list is checked even when control is off, so that switching it on
    /// later cannot reveal a dangerous entry.
    fn validate_control(&self) -> Result<()> {
        let c = &self.control;
        for (i, port) in c.allowed_ports.iter().enumerate() {
            if *port == 0 {
                bail!("control.allowed_ports: ports are 1-based");
            }
            if *port == self.inform.uplink_port() {
                bail!(
                    "control.allowed_ports contains port {port}, the uplink port \
                     (inform.uplink_port): disabling it would cut the switch off from the \
                     controller, with no way back from there"
                );
            }
            if c.allowed_ports[..i].contains(port) {
                bail!("control.allowed_ports: port {port} is listed more than once");
            }
        }
        if c.enabled && self.inform.uplink_port.is_none() {
            bail!(
                "control.enabled needs inform.uplink_port to be set explicitly: it is the \
                 port cabled to the gateway or upstream switch, which the bridge must \
                 never disable, so it is not guessed"
            );
        }
        if c.enabled && c.allowed_ports.is_empty() {
            bail!("control.enabled needs at least one port in control.allowed_ports");
        }
        if c.enabled && self.switch.fixtures_dir.is_some() {
            bail!("control.enabled cannot be used with switch.fixtures_dir: captured pages cannot be written");
        }
        Ok(())
    }

    /// Checks that need the switch's port layout (no I/O): every declared
    /// client and controlled port must exist on the switch.
    pub fn validate_hardware(&self, hw: &HardwareInfo) -> Result<()> {
        for port in &self.control.allowed_ports {
            if !hw.ports.iter().any(|p| p.index == *port) {
                bail!(
                    "control.allowed_ports: port {port} does not exist on this switch ({} ports)",
                    hw.port_count()
                );
            }
        }
        for c in &self.inform.static_clients {
            if !hw.ports.iter().any(|p| p.index == c.port) {
                bail!(
                    "inform.static_clients: {}: port {} does not exist on this switch ({} ports)",
                    c.label(),
                    c.port,
                    hw.port_count()
                );
            }
        }
        Ok(())
    }

    /// Ports the controller may enable and disable; `None` when control is off.
    pub fn controlled_ports(&self) -> Option<BTreeSet<u16>> {
        self.control
            .enabled
            .then(|| self.control.allowed_ports.iter().copied().collect())
    }

    /// The declared clients, in the form the payload builder uses.
    pub fn static_clients(&self) -> Vec<StaticClient> {
        self.inform
            .static_clients
            .iter()
            .map(|c| StaticClient {
                mac: c.mac,
                port: c.port,
            })
            .collect()
    }

    /// The configured uplink neighbour, in the form the payload builder uses.
    pub fn uplink_neighbor(&self) -> Option<UplinkNeighbor> {
        self.inform
            .uplink_neighbor
            .as_ref()
            .map(|n| UplinkNeighbor::new(n.chassis_mac, n.port, n.reported_port_id()))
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

    /// The example with the commented block starting at `header` enabled: from
    /// that line to the next blank line, commented TOML lines (`key = ...`,
    /// `[table]`) are uncommented; prose comments stay.
    fn example_with_block(header: &str) -> String {
        let mut on = false;
        EXAMPLE
            .lines()
            .map(|l| {
                if l.strip_prefix("# ").is_some_and(|r| r.starts_with(header)) {
                    on = true;
                } else if l.trim().is_empty() {
                    on = false;
                }
                match l.strip_prefix("# ") {
                    Some(rest) if on && is_toml_line(rest) => rest,
                    _ => l,
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn is_toml_line(s: &str) -> bool {
        s.starts_with('[')
            || s.split_once(" =").is_some_and(|(k, _)| {
                !k.is_empty() && k.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            })
    }

    fn example_with_neighbor() -> String {
        example_with_block("[inform.uplink_neighbor]")
    }

    fn with_clients(blocks: &[&str]) -> String {
        let mut t = EXAMPLE.to_string();
        for b in blocks {
            t.push_str("\n[[inform.static_clients]]\n");
            t.push_str(b);
            t.push('\n');
        }
        t
    }

    fn hw10() -> HardwareInfo {
        use switch_inform_core::{PortMedia, PortSpec};
        HardwareInfo {
            vendor: "t".into(),
            model: "t".into(),
            poe: false,
            ports: (1..=10)
                .map(|index| PortSpec {
                    index,
                    media: PortMedia::Copper,
                    max_speed_mbps: 1000,
                })
                .collect(),
        }
    }

    fn with_control(lines: &str) -> Config {
        toml::from_str(&format!("{EXAMPLE}\n[control]\n{lines}\n")).unwrap()
    }

    #[test]
    fn port_control_is_off_by_default() {
        let cfg: Config = toml::from_str(EXAMPLE).unwrap();
        assert!(!cfg.control.enabled && cfg.control.allowed_ports.is_empty());
        assert_eq!(cfg.controlled_ports(), None);
        // A list alone enables nothing.
        let cfg = with_control("allowed_ports = [5, 6]");
        cfg.validate().unwrap();
        assert_eq!(cfg.controlled_ports(), None);
    }

    #[test]
    fn example_control_block_is_valid() {
        let cfg: Config = toml::from_str(&example_with_block("[control]")).unwrap();
        cfg.validate().unwrap();
        cfg.validate_hardware(&hw10()).unwrap();
        assert_eq!(cfg.controlled_ports(), Some([7, 8].into()));
    }

    #[test]
    fn the_uplink_port_can_never_be_controlled() {
        for lines in [
            "enabled = true\nallowed_ports = [5, 1]",
            "enabled = false\nallowed_ports = [1]",
        ] {
            let err = with_control(lines).validate().unwrap_err().to_string();
            assert!(err.contains("the uplink port"), "{err}");
        }
        // Whatever the uplink port is.
        let text = EXAMPLE.replace("uplink_port = 1", "uplink_port = 9");
        let text = format!("{text}\n[control]\nenabled = true\nallowed_ports = [9]\n");
        let cfg: Config = toml::from_str(&text).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn port_control_needs_an_explicit_uplink_port() {
        let parse = |text: &str, control: &str| -> Config {
            toml::from_str(&format!("{text}\n[control]\n{control}\n")).unwrap()
        };
        let implicit: Vec<&str> = EXAMPLE
            .lines()
            .filter(|l| !l.starts_with("uplink_port"))
            .collect();
        let implicit = implicit.join("\n");
        assert_ne!(implicit.lines().count(), EXAMPLE.lines().count());
        let on = "enabled = true\nallowed_ports = [5]";
        let err = parse(&implicit, on).validate().unwrap_err().to_string();
        assert!(err.contains("inform.uplink_port"), "{err}");
        assert!(err.contains("explicitly"), "{err}");
        parse(EXAMPLE, on).validate().unwrap();
        // Without port control the key stays optional, 1 by default.
        let cfg: Config = toml::from_str(&implicit).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.inform.uplink_port(), 1);
        parse(&implicit, "allowed_ports = [5]").validate().unwrap();
        assert!(parse(&implicit, "allowed_ports = [1]").validate().is_err());
    }

    #[test]
    fn invalid_control_sections_are_rejected() {
        for (lines, why) in [
            ("enabled = true", "no port"),
            ("enabled = true\nallowed_ports = []", "empty list"),
            ("enabled = true\nallowed_ports = [0]", "port 0"),
            ("enabled = true\nallowed_ports = [5, 5]", "duplicate"),
        ] {
            assert!(with_control(lines).validate().is_err(), "{why} accepted");
        }
        let cfg = with_control("enabled = true\nallowed_ports = [11]");
        cfg.validate().unwrap();
        let err = cfg.validate_hardware(&hw10()).unwrap_err().to_string();
        assert!(err.contains("port 11 does not exist"), "{err}");
        let mut cfg = with_control("enabled = true\nallowed_ports = [5]");
        cfg.switch.fixtures_dir = Some("/fixtures".into());
        assert!(cfg.validate().is_err(), "fixtures cannot be written");
        for lines in [
            "vlans = true",
            "allowed_ports = [\"5\"]",
            "allowed_ports = \"all\"",
        ] {
            let text = format!("{EXAMPLE}\n[control]\n{lines}\n");
            assert!(toml::from_str::<Config>(&text).is_err(), "{lines} parsed");
        }
    }

    #[test]
    fn no_static_clients_by_default() {
        let cfg: Config = toml::from_str(EXAMPLE).unwrap();
        assert!(cfg.inform.static_clients.is_empty());
        assert!(cfg.static_clients().is_empty());
        cfg.validate_hardware(&hw10()).unwrap();
    }

    #[test]
    fn example_static_clients_block_is_valid_and_documentation_only() {
        let text = example_with_block("[[inform.static_clients]]");
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.validate().unwrap();
        cfg.validate_hardware(&hw10()).unwrap();
        assert!(
            cfg.inform.uplink_neighbor.is_none(),
            "only that block enabled"
        );
        let c = cfg.static_clients();
        assert_eq!(c.len(), 2);
        assert_eq!((c[0].port, c[1].port), (3, 4));
        assert_eq!(cfg.inform.static_clients[0].name.as_deref(), Some("nas"));
        // RFC 7042 documentation MAC range only.
        assert!(c
            .iter()
            .all(|c| c.mac.to_string().starts_with("00:00:5e:00:53:")));
        // Both optional blocks together are valid too.
        let both = example_with_neighbor();
        let both = both.replace(
            "# [[inform.static_clients]]\n# mac = \"00:00:5e:00:53:21\"",
            "[[inform.static_clients]]\nmac = \"00:00:5e:00:53:21\"",
        );
        let both = both.replacen("# port = 3 ", "port = 3 ", 1);
        let cfg: Config = toml::from_str(&both).unwrap();
        cfg.validate().unwrap();
        assert!(cfg.inform.uplink_neighbor.is_some());
        assert_eq!(cfg.static_clients().len(), 1);
    }

    #[test]
    fn valid_static_clients_several_on_one_port() {
        let text = with_clients(&[
            "mac = \"00:00:5e:00:53:21\"\nport = 3",
            "mac = \"00-00-5E-00-53-22\"\nport = 3\nname = \"vm\"",
            "mac = \"02:00:00:00:20:01\"\nport = 10",
        ]);
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.validate().unwrap();
        cfg.validate_hardware(&hw10()).unwrap();
        let c = cfg.static_clients();
        assert_eq!(c[1].mac.to_string(), "00:00:5e:00:53:22");
        assert_eq!(c[2].port, 10);
    }

    #[test]
    fn invalid_static_clients_are_rejected() {
        let neighbor =
            "\n[inform.uplink_neighbor]\nchassis_mac = \"00:00:5e:00:53:fe\"\nport = 5\n";
        for (blocks, extra, why) in [
            (vec!["mac = \"00:00:5e:00:53:21\"\nport = 0"], "", "port 0"),
            (
                vec!["mac = \"00:00:5e:00:53:21\"\nport = 1"],
                "",
                "uplink port",
            ),
            (
                vec!["mac = \"00:00:00:00:00:00\"\nport = 3"],
                "",
                "zero MAC",
            ),
            (
                vec!["mac = \"ff:ff:ff:ff:ff:ff\"\nport = 3"],
                "",
                "broadcast",
            ),
            (
                vec!["mac = \"01:00:5e:00:00:01\"\nport = 3"],
                "",
                "multicast",
            ),
            (vec!["mac = \"02:00:00:00:00:01\"\nport = 3"], "", "own MAC"),
            (
                vec!["mac = \"00:00:5e:00:53:fe\"\nport = 3"],
                neighbor,
                "uplink neighbour",
            ),
            (
                vec![
                    "mac = \"00:00:5e:00:53:21\"\nport = 3",
                    "mac = \"00:00:5E:00:53:21\"\nport = 4",
                ],
                "",
                "duplicate MAC",
            ),
        ] {
            let text = format!("{}{extra}", with_clients(&blocks));
            let cfg: Config = toml::from_str(&text).unwrap();
            assert!(cfg.validate().is_err(), "{why} accepted");
        }
        // Port beyond the switch's layout: refused by the hardware check.
        let cfg: Config =
            toml::from_str(&with_clients(&["mac = \"00:00:5e:00:53:21\"\nport = 11"])).unwrap();
        cfg.validate().unwrap();
        let err = cfg.validate_hardware(&hw10()).unwrap_err().to_string();
        assert!(err.contains("port 11 does not exist"), "{err}");
        // Malformed MAC, missing port, unknown key: refused by the parser.
        for block in [
            "mac = \"00:00:5e:00:53\"\nport = 3",
            "mac = \"nope\"\nport = 3",
            "mac = \"00:00:5e:00:53:21\"",
            "mac = \"00:00:5e:00:53:21\"\nport = 3\nvlan = 2",
        ] {
            assert!(
                toml::from_str::<Config>(&with_clients(&[block])).is_err(),
                "{block:?} parsed"
            );
        }
    }

    #[test]
    fn the_name_appears_in_errors_only() {
        let cfg: Config = toml::from_str(&with_clients(&[
            "mac = \"00:00:5e:00:53:21\"\nport = 1\nname = \"nas\"",
        ]))
        .unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("00:00:5e:00:53:21 (nas)"), "{err}");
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
        // port_mac, sent as the LLDP port ID; documentation range too.
        assert_eq!(n.port_id, "00:00:5e:00:53:05");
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

    fn neighbor(lines: &str) -> String {
        format!("{EXAMPLE}\n[inform.uplink_neighbor]\nchassis_mac = \"00:00:5e:00:53:fe\"\nport = 5\n{lines}\n")
    }

    #[test]
    fn uplink_neighbor_port_mac_is_sent_as_port_id() {
        // Any accepted spelling, reported in the controller's lower-case form.
        let cfg: Config = toml::from_str(&neighbor("port_mac = \"00-00-5E-00-53-05\"")).unwrap();
        cfg.validate().unwrap();
        let n = cfg.uplink_neighbor().unwrap();
        assert_eq!(n.port_id, "00:00:5e:00:53:05");
        assert_eq!(n.port, 5);
        // Existing configurations keep working: free-form port_id.
        let cfg: Config = toml::from_str(&neighbor("port_id = \"eth4\"")).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.uplink_neighbor().unwrap().port_id, "eth4");
    }

    #[test]
    fn invalid_uplink_neighbor_port_macs_are_rejected() {
        for (lines, why) in [
            (
                "port_mac = \"00:00:5e:00:53:05\"\nport_id = \"Port 5\"",
                "both port_mac and port_id",
            ),
            ("port_mac = \"00:00:00:00:00:00\"", "zero MAC"),
            ("port_mac = \"ff:ff:ff:ff:ff:ff\"", "broadcast MAC"),
            ("port_mac = \"01:00:5e:00:00:01\"", "multicast MAC"),
            ("port_mac = \"02:00:00:00:00:01\"", "own MAC"),
        ] {
            let cfg: Config = toml::from_str(&neighbor(lines)).unwrap();
            assert!(cfg.validate().is_err(), "{why} accepted");
        }
        assert!(
            toml::from_str::<Config>(&neighbor("port_mac = \"Port 5\"")).is_err(),
            "port_mac must parse as a MAC"
        );
    }

    #[test]
    fn invalid_uplink_neighbors_are_rejected() {
        for (block, why) in [
            ("chassis_mac = \"00:00:5e:00:53:fe\"\nport = 0", "port 0"),
            ("chassis_mac = \"02:00:00:00:00:01\"\nport = 5", "own MAC"),
            ("chassis_mac = \"00:00:00:00:00:00\"\nport = 5", "zero MAC"),
            (
                "chassis_mac = \"ff:ff:ff:ff:ff:ff\"\nport = 5",
                "broadcast MAC",
            ),
            (
                "chassis_mac = \"01:80:c2:00:00:0e\"\nport = 5",
                "multicast MAC",
            ),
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
