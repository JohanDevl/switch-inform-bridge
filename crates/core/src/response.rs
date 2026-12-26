//! Handling of controller replies (`noop`, `setparam`, `cmd`, `upgrade`, ...).
//!
//! Configuration pushed by the controller is **logged and acknowledged** (we
//! echo the `cfgversion` so the controller considers the device provisioned)
//! but not applied to the switch, with one opt-in exception: with port control
//! ([`handle_with_control`]), a *change* of the enabled/disabled state of an
//! allowed port is returned as an order (see [`crate::control`]). Firmware
//! upgrades, reboots and other commands are always ignored. Values are never
//! logged, only key names: `mgmt_cfg` carries the authkey.

use std::time::Duration;

use serde_json::Value;
use tracing::{info, warn};

use crate::codec::Cipher;
use crate::control;
use crate::secret::AuthKey;
use crate::state::AdoptionState;

/// What the agent must do after a reply.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    /// New inform interval requested by the controller.
    pub interval: Option<Duration>,
    /// The adoption state changed and must be persisted.
    pub state_changed: bool,
    /// Inform again right away (the controller expects an answer to a command).
    pub inform_now: bool,
    /// Kind of message, for logs/metrics.
    pub kind: String,
    /// Ports whose wanted state changed in this message (`true` = enable).
    /// Always empty without port control. Not filtered by the allowed ports.
    pub port_changes: Vec<(u16, bool)>,
}

/// Bounds for the controller-requested interval.
const MIN_INFORM: Duration = Duration::from_secs(5);
const MAX_INFORM: Duration = Duration::from_secs(300);

/// Handle a reply without port control: nothing is ever returned to apply.
pub fn handle(reply: &Value, state: &mut AdoptionState) -> Outcome {
    handle_with_control(reply, state, false)
}

/// Handle a reply. With `port_control`, the port states of a `setparam` are
/// compared with the last ones received and the differences returned in
/// [`Outcome::port_changes`].
pub fn handle_with_control(
    reply: &Value,
    state: &mut AdoptionState,
    port_control: bool,
) -> Outcome {
    let kind = reply
        .get("_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut out = Outcome {
        kind: kind.clone(),
        ..Outcome::default()
    };
    match kind.as_str() {
        "noop" => {
            out.interval = reply.get("interval").and_then(as_u64).map(clamp_interval);
        }
        "setparam" => handle_setparam(reply, state, &mut out, port_control),
        "upgrade" => {
            let version = reply.get("version").and_then(Value::as_str).unwrap_or("?");
            warn!(
                target_version = version,
                "firmware upgrade request IGNORED (bridge is not a UniFi device)"
            );
            out.inform_now = true;
        }
        "reboot" => {
            warn!("reboot request IGNORED (the bridge never reboots the switch)");
            out.inform_now = true;
        }
        "setdefault" => {
            warn!("controller asked for factory reset (device forgotten): back to default key, not adopted");
            *state = AdoptionState::default();
            out.state_changed = true;
            out.inform_now = true;
        }
        "cmd" => {
            let cmd = reply.get("cmd").and_then(Value::as_str).unwrap_or("?");
            info!(cmd, "controller command acknowledged, not executed");
            out.inform_now = true;
        }
        "" => warn!("controller reply without _type"),
        other => info!(kind = other, keys = ?keys(reply), "unhandled controller message ignored"),
    }
    out
}

fn handle_setparam(
    reply: &Value,
    state: &mut AdoptionState,
    out: &mut Outcome,
    port_control: bool,
) {
    let obj_keys = keys(reply);
    if let Some(mgmt) = reply.get("mgmt_cfg").and_then(Value::as_str) {
        apply_mgmt_cfg(mgmt, state, out);
    }
    if let Some(v) = reply.get("cfgversion").and_then(Value::as_str) {
        if state.cfgversion != v {
            state.cfgversion = v.to_string();
            out.state_changed = true;
        }
    }
    let system_cfg = reply.get("system_cfg").and_then(Value::as_str);
    if let Some(cfg) = system_cfg.filter(|_| port_control) {
        // After `mgmt_cfg`: a new device key has already cleared the baseline.
        let wanted = control::parse_port_status(cfg);
        let had_baseline = state.port_desired.is_some();
        let update = control::update_desired(&mut state.port_desired, &wanted);
        out.state_changed |= update.modified;
        out.port_changes = update.changes;
        if !had_baseline && state.port_desired.is_some() {
            info!(
                ports = wanted.len(),
                "first port configuration received: baseline only, nothing is written to the switch"
            );
        }
    }
    // Everything else (VLANs, port names, speeds...) is what a real device
    // would apply. We only record that it arrived.
    let ignored: Vec<&str> = obj_keys
        .iter()
        .copied()
        .filter(|k| {
            !matches!(
                *k,
                "_type" | "mgmt_cfg" | "cfgversion" | "server_time_in_utc"
            )
        })
        .collect();
    let system_cfg_lines = system_cfg.map(|s| s.lines().count()).unwrap_or(0);
    if port_control {
        info!(
            system_cfg_lines,
            cfgversion = %state.cfgversion,
            port_changes = ?out.port_changes,
            "setparam received: acknowledged; only enabling/disabling an allowed port is applied"
        );
    } else {
        info!(
            ignored_keys = ?ignored,
            system_cfg_lines,
            cfgversion = %state.cfgversion,
            "setparam received: acknowledged, NOT applied to the switch (read-only)"
        );
    }
    out.inform_now = true;
}

/// Parse the `key=value` lines of `mgmt_cfg`. Only adoption-related keys are
/// kept; the authkey is never logged.
fn apply_mgmt_cfg(text: &str, state: &mut AdoptionState, out: &mut Outcome) {
    let mut seen = Vec::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        seen.push(k.to_string());
        match k {
            "authkey" => match AuthKey::from_hex(v) {
                Some(key) => {
                    if key != state.authkey {
                        state.authkey = key;
                        // New key = new adoption: what the controller asked
                        // for before says nothing about its new configuration.
                        state.port_desired = None;
                        out.state_changed = true;
                    }
                    if !state.adopted {
                        state.adopted = true;
                        out.state_changed = true;
                        info!("adopted: controller delivered a device key");
                    }
                }
                None => warn!("mgmt_cfg authkey has an invalid format, ignored"),
            },
            "use_aes_gcm" => {
                let c = if matches!(v, "true" | "1" | "yes") {
                    Cipher::Gcm
                } else {
                    Cipher::Cbc
                };
                if c != state.cipher {
                    state.cipher = c;
                    out.state_changed = true;
                }
            }
            "cfgversion" if state.cfgversion != v => {
                state.cfgversion = v.to_string();
                out.state_changed = true;
            }
            _ => {}
        }
    }
    info!(keys = ?seen, "mgmt_cfg received (values not logged)");
}

fn keys(v: &Value) -> Vec<&str> {
    v.as_object()
        .map(|o| o.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

fn as_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn clamp_interval(secs: u64) -> Duration {
    Duration::from_secs(secs).clamp(MIN_INFORM, MAX_INFORM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn noop_sets_clamped_interval() {
        let mut st = AdoptionState::default();
        assert_eq!(
            handle(&json!({"_type":"noop","interval":10}), &mut st).interval,
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            handle(&json!({"_type":"noop","interval":"1"}), &mut st).interval,
            Some(MIN_INFORM)
        );
        assert_eq!(
            handle(&json!({"_type":"noop","interval":100000}), &mut st).interval,
            Some(MAX_INFORM)
        );
    }

    #[test]
    fn setparam_adopts_and_switches_to_gcm_without_applying_anything() {
        let mut st = AdoptionState::default();
        let reply = json!({
            "_type": "setparam",
            "mgmt_cfg": "capability=notif\nselfrun_guest_mode=pass\ncfgversion=0123456789abcdef\nled_enabled=true\nauthkey=00112233445566778899aabbccddeeff\nuse_aes_gcm=true\nreport_crash=true\n",
            "system_cfg": "switch.port.1.name=Port 1\nswitch.port.1.status=disabled\nswitch.port.1.opmode=switch\n",
            "server_time_in_utc": "1797850000000"
        });
        let out = handle(&reply, &mut st);
        assert!(out.state_changed && out.inform_now);
        assert!(st.adopted);
        assert_eq!(st.cipher, Cipher::Gcm);
        assert_eq!(st.cfgversion, "0123456789abcdef");
        assert_eq!(st.authkey.to_hex(), "00112233445566778899aabbccddeeff");
        // Without port control, port states are not even remembered.
        assert_eq!(st.port_desired, None);
        assert!(out.port_changes.is_empty());
    }

    #[test]
    fn repeated_setparam_is_not_a_state_change() {
        let mut st = AdoptionState::default();
        let reply = json!({"_type":"setparam","mgmt_cfg":"authkey=00112233445566778899aabbccddeeff\ncfgversion=1\n"});
        assert!(handle(&reply, &mut st).state_changed);
        assert!(!handle(&reply, &mut st).state_changed);
    }

    #[test]
    fn upgrade_and_reboot_are_ignored() {
        let mut st = AdoptionState {
            adopted: true,
            ..AdoptionState::default()
        };
        for r in [
            json!({"_type":"upgrade","url":"http://x/fw.bin","version":"7.0.0"}),
            json!({"_type":"reboot"}),
        ] {
            let out = handle(&r, &mut st);
            assert!(!out.state_changed);
            assert!(st.adopted);
        }
    }

    #[test]
    fn setdefault_resets_to_factory_key() {
        let mut st = AdoptionState {
            authkey: AuthKey::from_hex("00112233445566778899aabbccddeeff").unwrap(),
            cipher: Cipher::Gcm,
            cfgversion: "x".into(),
            adopted: true,
            mac: Some("02:00:00:00:00:01".parse().unwrap()),
            port_desired: Some([(5, false)].into()),
        };
        let out = handle_with_control(&json!({"_type":"setdefault"}), &mut st, true);
        assert_eq!(st.port_desired, None);
        assert!(out.port_changes.is_empty());
        assert!(out.state_changed);
        assert!(!st.adopted && st.authkey.is_default() && st.cipher == Cipher::Cbc);
        assert_eq!(
            st.mac, None,
            "a forgotten device may be adopted under any MAC"
        );
    }
}
