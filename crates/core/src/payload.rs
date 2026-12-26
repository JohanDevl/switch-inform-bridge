//! Build the JSON status a UniFi switch sends in each inform.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::backend::{HardwareInfo, MacEntry, PortMedia};
use crate::mac::Mac;
use crate::models::UnifiModel;
use crate::poller::Cached;
use crate::state::AdoptionState;

/// Identity the bridge presents to the controller.
#[derive(Debug, Clone)]
pub struct DeviceIdentity {
    pub mac: Mac,
    /// IP reported to the controller (informational).
    pub ip: String,
    pub hostname: String,
    pub model: &'static UnifiModel,
    /// Firmware version string reported to the controller.
    pub firmware: String,
    pub inform_url: String,
    /// IP of the controller host in `inform_url` (the controller rejects host names here).
    pub inform_ip: String,
    /// 1-based uplink port.
    pub uplink_port: u16,
    /// Device on the other end of the uplink cable, if configured. Reported
    /// as an LLDP neighbour so the controller can draw the link to it.
    pub uplink_neighbor: Option<UplinkNeighbor>,
    /// Clients declared in the configuration as plugged into a given port.
    /// Reported in `mac_table` only while that port has link.
    pub static_clients: Vec<StaticClient>,
}

/// A client the configuration declares behind a port, for backends that
/// cannot read a forwarding table. Declarative: the switch never confirms it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticClient {
    pub mac: Mac,
    /// 1-based port the client is plugged into (never the uplink port).
    pub port: u16,
}

/// VLAN reported for declared clients: the default (untagged) VLAN.
pub const STATIC_CLIENT_VLAN: u16 = 1;

/// Upstream neighbour of the uplink port, as a UniFi switch would learn it
/// through LLDP. Non-UniFi switches handled by a backend usually cannot report
/// LLDP, so this comes from the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UplinkNeighbor {
    /// MAC of the upstream device as the controller knows it (LLDP chassis ID).
    pub chassis_mac: Mac,
    /// 1-based port number on the upstream device.
    pub port: u16,
    /// LLDP port ID. UniFi devices send the MAC address of the upstream port
    /// (e.g. the gateway's `port_table[].mac`); `Port N` when none is
    /// configured. Network 10.6 does not take the remote port number from it
    /// (see `effective_mac_table`).
    pub port_id: String,
}

impl UplinkNeighbor {
    pub fn new(chassis_mac: Mac, port: u16, port_id: Option<String>) -> Self {
        let port_id = port_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Port {port}"));
        Self {
            chassis_mac,
            port,
            port_id,
        }
    }
}

/// Build a full status payload from the cache. `uptime_s` is the bridge's
/// uptime unless the backend reports the switch's own uptime.
pub fn build(
    id: &DeviceIdentity,
    hw: &HardwareInfo,
    state: &AdoptionState,
    cached: Option<&Cached>,
    bridge_uptime_s: u64,
) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let uptime = cached
        .and_then(|c| c.snapshot.uptime_s)
        .unwrap_or(bridge_uptime_s)
        .max(1);
    let now_mono = Instant::now();
    let macs = effective_mac_table(id, cached);
    let macs = macs.as_slice();
    let port_table: Vec<Value> = hw
        .ports
        .iter()
        .map(|spec| {
            let idx = spec.index;
            let live = cached.and_then(|c| c.snapshot.ports.iter().position(|p| p.index == idx));
            let p = live.and_then(|i| cached.map(|c| &c.snapshot.ports[i]));
            let rate = live
                .and_then(|i| cached.and_then(|c| c.rates.get(i)).copied())
                .unwrap_or_default();
            let up = p.is_some_and(|p| p.up);
            // Ramped between reads: see `Cached::counters_at`.
            let (rx_bytes, tx_bytes) = live
                .and_then(|i| cached.map(|c| c.counters_at(i, now_mono)))
                .unwrap_or((0, 0));
            let media = match spec.media {
                PortMedia::Copper if spec.max_speed_mbps > 1000 => "XGE",
                PortMedia::Copper => "GE",
                PortMedia::Sfp if spec.max_speed_mbps > 1000 => "SFP+",
                PortMedia::Sfp => "SFP",
            };
            let name = p
                .and_then(|p| p.description.clone())
                .filter(|d| !d.trim().is_empty())
                .unwrap_or_else(|| format!("Port {idx}"));
            // UniFi switches report the clients learnt on a port inside the
            // port row; the controller attaches a client to the deepest
            // device that sees it on a non-uplink port.
            let port_macs: Vec<Value> = macs
                .iter()
                .filter(|m| m.port == idx)
                .map(|m| mac_entry_json(m, uptime))
                .collect();
            // Rates come from the last two reads and stay constant until the
            // next one (see `poller::compute_rates`).
            let (rx_r, tx_r) = if up {
                (rate.rx_bps.round() as u64, rate.tx_bps.round() as u64)
            } else {
                (0, 0)
            };
            let mut row = json!({
                "port_idx": idx,
                "name": name,
                "media": media,
                "up": up,
                "enable": p.map(|p| p.enabled).unwrap_or(true),
                "speed": if up { p.map(|p| p.speed_mbps).unwrap_or(0) } else { 0 },
                "full_duplex": p.is_some_and(|p| p.full_duplex),
                "autoneg": true,
                "is_uplink": idx == id.uplink_port,
                "rx_bytes": rx_bytes,
                "tx_bytes": tx_bytes,
                "rx_bytes-r": rx_r,
                "tx_bytes-r": tx_r,
                "bytes-r": rx_r + tx_r,
                "rx_errors": p.map(|p| p.rx_crc_errors).unwrap_or(0),
                "tx_errors": 0,
                "rx_packets": 0, "tx_packets": 0,
                "rx_dropped": 0, "tx_dropped": 0,
                "rx_broadcast": 0, "tx_broadcast": 0,
                "rx_multicast": 0, "tx_multicast": 0,
                "port_poe": false,
                "poe_caps": 0,
                "flowctrl_rx": false,
                "flowctrl_tx": false,
                "stp_state": if up { "forwarding" } else { "disabled" },
                "op_mode": "switch",
                "masked": false,
                "aggregated_by": false,
                "mac_table_count": port_macs.len(),
                "mac_table": port_macs,
            });
            if idx == id.uplink_port {
                // Bit/s on the selected uplink row: read by Network 10.5+ for
                // the live rate of the device's uplink (unifi-stubd notes).
                row["rx_rate"] = json!(rx_r * 8);
                row["tx_rate"] = json!(tx_r * 8);
            }
            row
        })
        .collect();

    let uplink = port_table
        .iter()
        .find(|p| p["port_idx"] == id.uplink_port)
        .cloned();
    let mac_table: Vec<Value> = macs.iter().map(|m| mac_entry_json(m, uptime)).collect();
    let uplink_up = uplink.as_ref().is_some_and(|u| u["up"] == true);
    let up_field = |k: &str| uplink.as_ref().and_then(|u| u[k].as_u64()).unwrap_or(0);
    let (up_rx, up_tx) = (up_field("rx_bytes"), up_field("tx_bytes"));
    let (up_rx_r, up_tx_r) = (up_field("rx_bytes-r"), up_field("tx_bytes-r"));
    // Like a real LLDP neighbour, the configured one is only reported while
    // the uplink port has link.
    let neighbor = id.uplink_neighbor.as_ref().filter(|_| uplink_up);
    let lldp_table: Vec<Value> = neighbor
        .map(|n| {
            vec![json!({
                "chassis_id": n.chassis_mac.to_string(),
                "is_wired": true,
                "local_port_idx": id.uplink_port,
                "local_port_name": uplink.as_ref().map(|u| u["name"].clone()).unwrap_or(json!("")),
                "port_id": n.port_id,
            })]
        })
        .unwrap_or_default();

    let mut status = json!({
        "mac": id.mac.to_string(),
        "ip": id.ip,
        "netmask": "255.255.255.0",
        "hostname": id.hostname,
        "model": id.model.code,
        "model_display": id.model.display,
        "display_name": id.hostname,
        "serial": id.mac.compact().to_uppercase(),
        "version": id.firmware,
        "required_version": "4.0.0",
        "board_rev": 1,
        "architecture": "bridge",
        "kernel_version": "0",
        "bootrom_version": "unknown",
        "inform_url": id.inform_url,
        "inform_ip": id.inform_ip,
        "default": !state.adopted,
        "discovery_response": false,
        "isolated": false,
        "locating": false,
        "selfrun_beacon": false,
        "state": if state.adopted { 2 } else { 1 },
        "cfgversion": if state.cfgversion.is_empty() { "?".to_string() } else { state.cfgversion.clone() },
        "time": now,
        "uptime": uptime,
        "has_fan": false,
        "has_temperature": false,
        "overheating": false,
        "power_source_ctrl_enabled": false,
        "jumboframe_enabled": false,
        "flowctrl_enabled": false,
        "stp_version": "rstp",
        "stp_priority": "32768",
        "total_max_power": 0,
        "port_table": port_table,
        "mac_table": mac_table,
        "lldp_table": lldp_table,
        "num_port": hw.port_count(),
        "ethernet_table": [{"mac": id.mac.to_string(), "name": "eth0", "num_port": hw.port_count()}],
        // Management interface; the controller combines `uplink` (a selector
        // string for switches) with `port_table[].is_uplink`.
        "if_table": [{
            "name": "eth0",
            "mac": id.mac.to_string(),
            "ip": id.ip,
            "netmask": "255.255.255.0",
            "up": uplink_up,
            "speed": uplink.as_ref().map(|u| u["speed"].clone()).unwrap_or(json!(0)),
            "full_duplex": true,
            "num_port": hw.port_count(),
            // Counters and rates of the physical uplink, in its direction.
            // Network 10.5+ reads the live uplink rate from this row.
            "rx_bytes": up_rx,
            "tx_bytes": up_tx,
            "rx_bytes-r": up_rx_r,
            "tx_bytes-r": up_tx_r,
            "bytes-r": up_rx_r + up_tx_r,
            "rx_rate": up_rx_r * 8,
            "tx_rate": up_tx_r * 8,
        }],
        // Device-level traffic summary, seen from the clients: what the
        // uplink receives is the device's download (root `tx`), and the
        // other way round (unifi-stubd protocol notes).
        "bytes": up_rx + up_tx,
        "rx_bytes": up_tx,
        "tx_bytes": up_rx,
        "bytes-r": up_rx_r + up_tx_r,
        "rx_bytes-r": up_tx_r,
        "tx_bytes-r": up_rx_r,
        "rx_rate": up_tx_r * 8,
        "tx_rate": up_rx_r * 8,
        "system-stats": {"cpu": "0", "mem": "0", "uptime": uptime.to_string()},
        "sys_stats": {"loadavg_1": "0.00", "loadavg_5": "0.00", "loadavg_15": "0.00", "mem_total": 0, "mem_used": 0, "uptime": uptime},
        "uplink": "eth0",
    });
    if let Some(n) = neighbor {
        // Last known upstream device, the shape real switches send next to
        // their LLDP table.
        status["last_uplink"] = json!({
            "port_idx": id.uplink_port,
            "uplink_mac": n.chassis_mac.to_string(),
            "uplink_remote_port": n.port,
            "type": "wire",
        });
    }
    status
}

/// Forwarding table to report: what the backend read, plus
/// * the uplink neighbour, on the uplink port, while that port is up;
/// * each declared client whose port was up at the last successful read;
///
/// skipping any address the backend already reported. Before any read,
/// nothing is reported.
///
/// A switch learns its upstream device's MAC on its uplink port, and Network
/// 10.6 relies on that entry for the uplink's remote port: it finds the
/// upstream device in the uplink port's `mac_table`, then takes
/// `uplink_remote_port` from that device's own `downlink_table` (the port
/// where the upstream device sees this switch). UniFi switches can also get
/// it from the upstream device's LLDP table, which a switch sending no LLDP
/// never reaches.
fn effective_mac_table(id: &DeviceIdentity, cached: Option<&Cached>) -> Vec<MacEntry> {
    let Some(c) = cached else {
        return Vec::new();
    };
    let mut out = c.snapshot.mac_table.clone();
    let port_up = |idx: u16| c.snapshot.ports.iter().any(|p| p.index == idx && p.up);
    if let Some(n) = &id.uplink_neighbor {
        if port_up(id.uplink_port) && !out.iter().any(|m| m.mac == n.chassis_mac) {
            out.push(MacEntry {
                mac: n.chassis_mac,
                port: id.uplink_port,
                vlan: STATIC_CLIENT_VLAN,
            });
        }
    }
    for s in &id.static_clients {
        if s.port == id.uplink_port || !port_up(s.port) || out.iter().any(|m| m.mac == s.mac) {
            continue;
        }
        out.push(MacEntry {
            mac: s.mac,
            port: s.port,
            vlan: STATIC_CLIENT_VLAN,
        });
    }
    out
}

/// One learnt address. The switch reports no per-entry age or uptime, so the
/// device uptime stands in: entries with a missing or tiny `uptime` are known
/// to confuse the controller (unifi-stubd protocol notes).
fn mac_entry_json(m: &MacEntry, uptime: u64) -> Value {
    json!({
        "mac": m.mac.to_string(),
        "port_idx": m.port,
        "vlan": m.vlan,
        "age": 0,
        "static": false,
        "uptime": uptime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{MacEntry, PortSpec, PortState, SwitchSnapshot};
    use crate::models;
    use crate::poller::PortRates;
    use std::time::{Duration, Instant};

    fn hw() -> HardwareInfo {
        HardwareInfo {
            vendor: "t".into(),
            model: "t".into(),
            poe: false,
            ports: (1..=10)
                .map(|i| PortSpec {
                    index: i,
                    media: PortMedia::Copper,
                    max_speed_mbps: if i <= 2 { 10_000 } else { 1_000 },
                })
                .collect(),
        }
    }

    fn id() -> DeviceIdentity {
        DeviceIdentity {
            mac: "02:00:00:00:00:01".parse().unwrap(),
            ip: "192.0.2.10".into(),
            hostname: "sw".into(),
            model: models::by_code("USLP8P").unwrap(),
            firmware: "1.0.0".into(),
            inform_url: "http://192.0.2.1:8080/inform".into(),
            inform_ip: "192.0.2.1".into(),
            uplink_port: 1,
            uplink_neighbor: None,
            static_clients: vec![],
        }
    }

    fn sc(mac: &str, port: u16) -> StaticClient {
        StaticClient {
            mac: mac.parse().unwrap(),
            port,
        }
    }

    fn with_static_clients() -> DeviceIdentity {
        DeviceIdentity {
            static_clients: vec![
                sc("02:00:00:00:20:01", 3),
                sc("02:00:00:00:20:02", 3),
                sc("02:00:00:00:20:03", 4),
            ],
            ..id()
        }
    }

    fn port_macs(v: &Value, idx: usize) -> Vec<String> {
        v["port_table"][idx]["mac_table"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["mac"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn static_clients_are_reported_only_while_their_port_is_up() {
        let ident = with_static_clients();
        // Port 3 up, port 4 down.
        let c = cached(vec![port(1, true), port(3, true), port(4, false)], vec![]);
        let v = build(&ident, &hw(), &adopted(), Some(&c), 100);
        assert_eq!(port_macs(&v, 2), ["02:00:00:00:20:01", "02:00:00:00:20:02"]);
        assert_eq!(v["port_table"][2]["mac_table_count"], 2);
        assert!(port_macs(&v, 3).is_empty(), "port 4 is down");
        assert_eq!(v["port_table"][3]["mac_table_count"], 0);
        let root: Vec<&str> = v["mac_table"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["mac"].as_str().unwrap())
            .collect();
        assert_eq!(root, ["02:00:00:00:20:01", "02:00:00:00:20:02"]);

        // Port 3 goes down, port 4 comes up: the table follows the last read.
        let c = cached(vec![port(1, true), port(3, false), port(4, true)], vec![]);
        let v = build(&ident, &hw(), &adopted(), Some(&c), 100);
        assert!(port_macs(&v, 2).is_empty());
        assert_eq!(port_macs(&v, 3), ["02:00:00:00:20:03"]);
        assert_eq!(v["mac_table"].as_array().unwrap().len(), 1);

        // A port missing from the read counts as down.
        let c = cached(vec![port(1, true)], vec![]);
        let v = build(&ident, &hw(), &adopted(), Some(&c), 100);
        assert_eq!(v["mac_table"], json!([]));
    }

    #[test]
    fn no_static_client_before_the_first_successful_read() {
        let v = build(&with_static_clients(), &hw(), &adopted(), None, 5);
        assert_eq!(v["mac_table"], json!([]));
        assert!(v["port_table"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["mac_table"] == json!([]) && p["mac_table_count"] == 0));
    }

    #[test]
    fn static_client_entries_have_the_learnt_entry_shape() {
        // Same keys and types as a UniFi switch's learnt entry (unifi-stubd
        // `mac_table` rows), in the port row and at the root.
        let ident = DeviceIdentity {
            static_clients: vec![sc("02:00:00:00:20:01", 3)],
            ..id()
        };
        let c = cached(vec![port(1, true), port(3, true)], vec![]);
        let v = build(&ident, &hw(), &adopted(), Some(&c), 4242);
        let expected = json!({
            "mac": "02:00:00:00:20:01",
            "port_idx": 3,
            "vlan": 1,
            "age": 0,
            "static": false,
            "uptime": 4242,
        });
        assert_eq!(v["port_table"][2]["mac_table"], json!([expected.clone()]));
        assert_eq!(v["mac_table"], json!([expected]));
        assert_eq!(v["port_table"][2]["port_idx"], 3);
        assert_eq!(v["port_table"][2]["is_uplink"], false);
    }

    #[test]
    fn static_clients_never_duplicate_a_read_entry_nor_land_on_the_uplink() {
        let ident = DeviceIdentity {
            static_clients: vec![
                // Already read by the backend (on another port): the read wins.
                sc("02:00:00:00:20:01", 3),
                // On the uplink port: refused by the configuration, ignored here too.
                sc("02:00:00:00:20:09", 1),
            ],
            ..id()
        };
        let read = MacEntry {
            mac: "02:00:00:00:20:01".parse().unwrap(),
            port: 2,
            vlan: 10,
        };
        let c = cached(
            vec![port(1, true), port(2, true), port(3, true)],
            vec![read],
        );
        let v = build(&ident, &hw(), &adopted(), Some(&c), 100);
        assert_eq!(v["mac_table"].as_array().unwrap().len(), 1);
        assert_eq!(v["mac_table"][0]["port_idx"], 2);
        assert_eq!(v["mac_table"][0]["vlan"], 10);
        assert!(port_macs(&v, 0).is_empty());
        assert!(port_macs(&v, 2).is_empty());
    }

    fn port(index: u16, up: bool) -> PortState {
        PortState {
            index,
            up,
            speed_mbps: if up { 1000 } else { 0 },
            full_duplex: up,
            enabled: true,
            ..Default::default()
        }
    }

    fn cached(ports: Vec<PortState>, mac_table: Vec<MacEntry>) -> Cached {
        let rates = vec![PortRates::default(); ports.len()];
        Cached {
            snapshot: SwitchSnapshot {
                taken_at: SystemTime::now(),
                model_read: None,
                firmware_read: None,
                ports,
                mac_table,
                uptime_s: None,
            },
            rates,
            read_at: Instant::now(),
            read_took: Duration::from_secs(1),
            ramp_from: vec![],
            offsets: vec![],
            ramp_span: Duration::ZERO,
        }
    }

    fn adopted() -> AdoptionState {
        AdoptionState {
            adopted: true,
            ..Default::default()
        }
    }

    fn with_neighbor() -> DeviceIdentity {
        DeviceIdentity {
            uplink_port: 2,
            uplink_neighbor: Some(UplinkNeighbor::new(
                "02:00:00:00:00:fe".parse().unwrap(),
                5,
                None,
            )),
            ..id()
        }
    }

    #[test]
    fn no_neighbor_configured_means_empty_lldp_table_and_no_last_uplink() {
        let c = cached(vec![port(1, true), port(2, true)], vec![]);
        let v = build(&id(), &hw(), &adopted(), Some(&c), 10);
        assert_eq!(v["lldp_table"], json!([]));
        assert!(v.get("last_uplink").is_none());
    }

    #[test]
    fn uplink_neighbor_is_reported_as_lldp_on_the_uplink_port() {
        let mut p2 = port(2, true);
        p2.description = Some("to-gateway".into());
        let c = cached(vec![port(1, true), p2], vec![]);
        let v = build(&with_neighbor(), &hw(), &adopted(), Some(&c), 10);
        assert_eq!(
            v["lldp_table"],
            json!([{
                "chassis_id": "02:00:00:00:00:fe",
                "is_wired": true,
                "local_port_idx": 2,
                "local_port_name": "to-gateway",
                "port_id": "Port 5",
            }])
        );
        assert_eq!(
            v["last_uplink"],
            json!({"port_idx": 2, "uplink_mac": "02:00:00:00:00:fe", "uplink_remote_port": 5, "type": "wire"})
        );
        // The uplink flag follows the configured uplink port.
        assert_eq!(v["port_table"][1]["is_uplink"], true);
        assert_eq!(v["port_table"][0]["is_uplink"], false);
    }

    #[test]
    fn neighbor_port_id_can_be_overridden() {
        let mut ident = with_neighbor();
        ident.uplink_neighbor = Some(UplinkNeighbor::new(
            "02:00:00:00:00:fe".parse().unwrap(),
            5,
            Some("  eth4 ".into()),
        ));
        let c = cached(vec![port(2, true)], vec![]);
        let v = build(&ident, &hw(), &adopted(), Some(&c), 10);
        assert_eq!(v["lldp_table"][0]["port_id"], "eth4");
        assert_eq!(v["last_uplink"]["uplink_remote_port"], 5);
        let blank = UplinkNeighbor::new("02:00:00:00:00:fe".parse().unwrap(), 7, Some(" ".into()));
        assert_eq!(blank.port_id, "Port 7");
    }

    #[test]
    fn no_lldp_neighbor_while_the_uplink_port_is_down_or_unread() {
        let c = cached(vec![port(1, true), port(2, false)], vec![]);
        let v = build(&with_neighbor(), &hw(), &adopted(), Some(&c), 10);
        assert_eq!(v["lldp_table"], json!([]));
        assert!(v.get("last_uplink").is_none());
        let v = build(&with_neighbor(), &hw(), &AdoptionState::default(), None, 0);
        assert_eq!(v["lldp_table"], json!([]));
    }

    fn macs_of(rows: &Value) -> Vec<(String, u64)> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["mac"].as_str().unwrap().to_string(),
                    m["port_idx"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn uplink_neighbor_is_learnt_on_the_uplink_port_while_it_is_up() {
        // with_neighbor(): uplink port 2, neighbour 02:00:00:00:00:fe.
        let c = cached(vec![port(1, true), port(2, true)], vec![]);
        let v = build(&with_neighbor(), &hw(), &adopted(), Some(&c), 77);
        let entry = json!({
            "mac": "02:00:00:00:00:fe",
            "port_idx": 2,
            "vlan": 1,
            "age": 0,
            "static": false,
            "uptime": 77,
        });
        assert_eq!(v["port_table"][1]["mac_table"], json!([entry.clone()]));
        assert_eq!(v["port_table"][1]["mac_table_count"], 1);
        assert_eq!(v["mac_table"], json!([entry]));
        assert_eq!(v["port_table"][0]["mac_table"], json!([]));

        // Uplink port down (or not read yet): no neighbour, like a real switch.
        let c = cached(vec![port(1, true), port(2, false)], vec![]);
        let v = build(&with_neighbor(), &hw(), &adopted(), Some(&c), 77);
        assert_eq!(v["mac_table"], json!([]));
        let v = build(&with_neighbor(), &hw(), &AdoptionState::default(), None, 0);
        assert_eq!(v["mac_table"], json!([]));

        // Without a configured neighbour, the uplink port reports nothing.
        let c = cached(vec![port(1, true), port(2, true)], vec![]);
        let v = build(&id(), &hw(), &adopted(), Some(&c), 77);
        assert_eq!(v["mac_table"], json!([]));
    }

    #[test]
    fn uplink_neighbor_already_read_by_the_backend_is_not_duplicated() {
        let read = MacEntry {
            mac: "02:00:00:00:00:fe".parse().unwrap(),
            port: 2,
            vlan: 10,
        };
        let ident = DeviceIdentity {
            static_clients: vec![sc("02:00:00:00:20:01", 3)],
            ..with_neighbor()
        };
        let c = cached(
            vec![port(1, true), port(2, true), port(3, true)],
            vec![read],
        );
        let v = build(&ident, &hw(), &adopted(), Some(&c), 10);
        assert_eq!(
            macs_of(&v["mac_table"]),
            [
                ("02:00:00:00:00:fe".to_string(), 2),
                ("02:00:00:00:20:01".to_string(), 3)
            ]
        );
        assert_eq!(v["mac_table"][0]["vlan"], 10, "the read entry wins");
    }

    #[test]
    fn neighbor_port_mac_is_reported_as_lldp_port_id() {
        let mut ident = with_neighbor();
        ident.uplink_neighbor = Some(UplinkNeighbor::new(
            "02:00:00:00:00:fe".parse().unwrap(),
            5,
            Some("02:00:00:00:00:f5".into()),
        ));
        let c = cached(vec![port(2, true)], vec![]);
        let v = build(&ident, &hw(), &adopted(), Some(&c), 10);
        assert_eq!(v["lldp_table"][0]["port_id"], "02:00:00:00:00:f5");
        assert_eq!(v["lldp_table"][0]["chassis_id"], "02:00:00:00:00:fe");
        assert_eq!(v["lldp_table"][0]["local_port_idx"], 2);
        assert_eq!(v["last_uplink"]["uplink_remote_port"], 5);
    }

    #[test]
    fn uplink_counters_are_the_smoothed_counters_of_the_uplink_port() {
        // Mid-ramp: the uplink port was read at 1_000/2_000 then 61_000/122_000
        // bytes, 10 s apart, and the read was 5 s ago (short, so that the
        // subtraction below cannot underflow on a freshly booted host whose
        // monotonic clock starts at zero). The ramped counters are
        // about halfway; the uplink interface and the device summary must
        // carry exactly the port row's values, never the raw read (which would
        // bring the spike back).
        let mut p2 = port(2, true);
        p2.rx_bytes = 61_000;
        p2.tx_bytes = 122_000;
        let mut c = cached(vec![port(1, true), p2], vec![]);
        c.ramp_from = vec![[None, None], [Some(1_000), Some(2_000)]];
        c.ramp_span = Duration::from_secs(10);
        c.read_at = Instant::now() - Duration::from_secs(5);
        let v = build(&with_neighbor(), &hw(), &adopted(), Some(&c), 10);
        let row = &v["port_table"][1];
        assert_eq!(row["is_uplink"], true);
        let (rx, tx) = (
            row["rx_bytes"].as_u64().unwrap(),
            row["tx_bytes"].as_u64().unwrap(),
        );
        assert!((30_000..61_000).contains(&rx), "ramped rx {rx}");
        assert!((60_000..122_000).contains(&tx), "ramped tx {tx}");
        let ifr = &v["if_table"][0];
        assert_eq!(ifr["name"], v["uplink"]);
        assert_eq!(ifr["rx_bytes"], rx);
        assert_eq!(ifr["tx_bytes"], tx);
        // Device summary, seen from the clients.
        assert_eq!(v["tx_bytes"], rx);
        assert_eq!(v["rx_bytes"], tx);
        assert_eq!(v["bytes"], rx + tx);
    }

    #[test]
    fn mac_table_entries_land_in_their_port_row() {
        let e = |mac: &str, port: u16| MacEntry {
            mac: mac.parse().unwrap(),
            port,
            vlan: 1,
        };
        let c = cached(
            vec![port(1, true), port(2, true), port(3, true)],
            vec![
                e("02:00:00:00:10:01", 2),
                e("02:00:00:00:10:02", 3),
                e("02:00:00:00:10:03", 3),
            ],
        );
        let v = build(&id(), &hw(), &adopted(), Some(&c), 100);
        let pt = v["port_table"].as_array().unwrap();
        assert_eq!(pt[0]["mac_table"], json!([]));
        assert_eq!(pt[0]["mac_table_count"], 0);
        assert_eq!(pt[1]["mac_table_count"], 1);
        assert_eq!(
            pt[1]["mac_table"],
            json!([{"mac": "02:00:00:00:10:01", "port_idx": 2, "vlan": 1, "age": 0, "static": false, "uptime": 100}])
        );
        let p3: Vec<&str> = pt[2]["mac_table"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["mac"].as_str().unwrap())
            .collect();
        assert_eq!(p3, ["02:00:00:00:10:02", "02:00:00:00:10:03"]);
        assert_eq!(v["mac_table"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn rates_are_reported_on_ports_uplink_interface_and_root() {
        let mut p2 = port(2, true);
        p2.rx_bytes = 5_000;
        p2.tx_bytes = 7_000;
        let mut c = cached(vec![port(1, true), p2, port(3, false)], vec![]);
        c.rates = vec![
            PortRates {
                rx_bps: 10.4,
                tx_bps: 20.0,
            },
            PortRates {
                rx_bps: 1_000.0,
                tx_bps: 250.0,
            },
            // A port down at the last read reports no rate.
            PortRates {
                rx_bps: 99.0,
                tx_bps: 99.0,
            },
        ];
        let v = build(&with_neighbor(), &hw(), &adopted(), Some(&c), 10);
        let pt = &v["port_table"];
        assert_eq!(pt[0]["rx_bytes-r"], 10);
        assert_eq!(pt[0]["bytes-r"], 30);
        assert!(
            pt[0].get("rx_rate").is_none(),
            "bit/s only on the uplink row"
        );
        assert_eq!(pt[1]["rx_rate"], 8_000);
        assert_eq!(pt[1]["tx_rate"], 2_000);
        assert_eq!(pt[2]["rx_bytes-r"], 0);
        assert_eq!(pt[2]["bytes-r"], 0);
        let ifr = &v["if_table"][0];
        assert_eq!(ifr["rx_bytes"], 5_000);
        assert_eq!(ifr["tx_bytes"], 7_000);
        assert_eq!(ifr["rx_bytes-r"], 1_000);
        assert_eq!(ifr["tx_bytes-r"], 250);
        assert_eq!(ifr["bytes-r"], 1_250);
        assert_eq!(ifr["rx_rate"], 8_000);
        assert_eq!(ifr["tx_rate"], 2_000);
        // Root summary: uplink RX is the device's download (root TX).
        assert_eq!(v["tx_bytes"], 5_000);
        assert_eq!(v["rx_bytes"], 7_000);
        assert_eq!(v["bytes"], 12_000);
        assert_eq!(v["tx_bytes-r"], 1_000);
        assert_eq!(v["rx_bytes-r"], 250);
        assert_eq!(v["bytes-r"], 1_250);
        assert_eq!(v["tx_rate"], 8_000);
        assert_eq!(v["rx_rate"], 2_000);
    }

    #[test]
    fn empty_backend_mac_table_gives_empty_tables_everywhere() {
        let c = cached(vec![port(1, true)], vec![]);
        let v = build(&id(), &hw(), &adopted(), Some(&c), 10);
        assert_eq!(v["mac_table"], json!([]));
        assert!(v["port_table"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["mac_table"] == json!([]) && p["mac_table_count"] == 0));
    }

    #[test]
    fn ten_ports_from_cache() {
        let snap = SwitchSnapshot {
            taken_at: SystemTime::now(),
            model_read: None,
            firmware_read: None,
            ports: vec![
                PortState {
                    index: 1,
                    up: true,
                    speed_mbps: 10_000,
                    full_duplex: true,
                    enabled: true,
                    admin_read: None,
                    rx_bytes: 5,
                    tx_bytes: 6,
                    rx_crc_errors: 1,
                    description: None,
                },
                PortState {
                    index: 3,
                    up: false,
                    speed_mbps: 1000,
                    enabled: true,
                    description: Some("nas".into()),
                    ..Default::default()
                },
            ],
            mac_table: vec![],
            uptime_s: None,
        };
        let cached = Cached {
            snapshot: snap,
            rates: vec![
                PortRates {
                    rx_bps: 10.4,
                    tx_bps: 0.0,
                },
                PortRates::default(),
            ],
            read_at: Instant::now(),
            read_took: Duration::from_secs(3),
            ramp_from: vec![],
            offsets: vec![],
            ramp_span: Duration::ZERO,
        };
        let st = AdoptionState {
            adopted: true,
            cfgversion: "abc".into(),
            ..Default::default()
        };
        let v = build(&id(), &hw(), &st, Some(&cached), 42);
        let pt = v["port_table"].as_array().unwrap();
        assert_eq!(pt.len(), 10);
        assert_eq!(pt[0]["speed"], 10_000);
        assert_eq!(pt[0]["media"], "XGE");
        assert_eq!(pt[0]["rx_bytes-r"], 10);
        assert_eq!(pt[0]["rx_errors"], 1);
        assert_eq!(pt[0]["is_uplink"], true);
        assert_eq!(pt[2]["name"], "nas");
        assert_eq!(pt[2]["speed"], 0, "a down port reports speed 0");
        assert_eq!(
            pt[9]["up"], false,
            "ports missing from the snapshot are down"
        );
        assert_eq!(v["model"], "USLP8P");
        assert_eq!(v["default"], false);
        assert_eq!(v["cfgversion"], "abc");
        assert_eq!(v["uptime"], 42);
        assert_eq!(v["uplink"], "eth0");
        assert_eq!(v["if_table"][0]["up"], true);
        assert_eq!(v["num_port"], 10);
    }

    #[test]
    fn a_disabled_port_is_reported_as_disabled() {
        let off = PortState {
            enabled: false,
            admin_read: Some(false),
            ..port(3, false)
        };
        let c = cached(vec![port(1, true), port(2, false), off], vec![]);
        let v = build(&id(), &hw(), &adopted(), Some(&c), 1);
        let enable = |i: usize| v["port_table"][i]["enable"].clone();
        assert_eq!(enable(0), true);
        assert_eq!(enable(1), true, "down is not disabled");
        assert_eq!(enable(2), false);
        assert_eq!(enable(3), true, "not read: nothing says it is disabled");
    }

    #[test]
    fn before_first_read_all_ports_down_and_unadopted() {
        let v = build(&id(), &hw(), &AdoptionState::default(), None, 0);
        assert_eq!(v["default"], true);
        assert_eq!(v["uptime"], 1);
        assert!(v["port_table"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["up"] == false));
    }
}
