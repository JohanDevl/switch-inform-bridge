//! Build the JSON status a UniFi switch sends in each inform.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::backend::{HardwareInfo, PortMedia};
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
            json!({
                "port_idx": idx,
                "name": name,
                "media": media,
                "up": up,
                "enable": p.map(|p| p.enabled).unwrap_or(true),
                "speed": if up { p.map(|p| p.speed_mbps).unwrap_or(0) } else { 0 },
                "full_duplex": p.is_some_and(|p| p.full_duplex),
                "autoneg": true,
                "is_uplink": idx == id.uplink_port,
                "rx_bytes": p.map(|p| p.rx_bytes).unwrap_or(0),
                "tx_bytes": p.map(|p| p.tx_bytes).unwrap_or(0),
                "rx_bytes-r": rate.rx_bps.round() as u64,
                "tx_bytes-r": rate.tx_bps.round() as u64,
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
            })
        })
        .collect();

    let uplink = port_table
        .iter()
        .find(|p| p["port_idx"] == id.uplink_port)
        .cloned();
    let mac_table: Vec<Value> = cached
        .map(|c| {
            c.snapshot
                .mac_table
                .iter()
                .map(|m| json!({"mac": m.mac.to_string(), "port_idx": m.port, "vlan": m.vlan, "age": 0, "static": false, "uptime": 0}))
                .collect()
        })
        .unwrap_or_default();

    json!({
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
        "lldp_table": [],
        "num_port": hw.port_count(),
        "ethernet_table": [{"mac": id.mac.to_string(), "name": "eth0", "num_port": hw.port_count()}],
        // Management interface; the controller combines `uplink` (a selector
        // string for switches) with `port_table[].is_uplink`.
        "if_table": [{
            "name": "eth0",
            "mac": id.mac.to_string(),
            "ip": id.ip,
            "netmask": "255.255.255.0",
            "up": uplink.as_ref().is_some_and(|u| u["up"] == true),
            "speed": uplink.as_ref().map(|u| u["speed"].clone()).unwrap_or(json!(0)),
            "full_duplex": true,
            "rx_bytes": uplink.as_ref().map(|u| u["rx_bytes"].clone()).unwrap_or(json!(0)),
            "tx_bytes": uplink.as_ref().map(|u| u["tx_bytes"].clone()).unwrap_or(json!(0)),
        }],
        "system-stats": {"cpu": "0", "mem": "0", "uptime": uptime.to_string()},
        "sys_stats": {"loadavg_1": "0.00", "loadavg_5": "0.00", "loadavg_15": "0.00", "mem_total": 0, "mem_used": 0, "uptime": uptime},
        "uplink": "eth0",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{PortSpec, PortState, SwitchSnapshot};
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
        }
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
