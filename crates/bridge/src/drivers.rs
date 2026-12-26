//! Driver registry: the only place that knows the concrete backends.
//! Adding a driver = a new crate implementing `SwitchBackend` + one arm here.

use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use switch_inform_core::{HardwareInfo, SwitchBackend};
use switch_inform_netgear_plus::{EmxModel, Limits, NetgearPlusBackend};
use tracing::warn;

use crate::config::Config;

pub struct Driver {
    pub backend: Arc<dyn SwitchBackend>,
    /// Report of the last session (requests, logout), as JSON.
    pub report: Box<dyn Fn() -> serde_json::Value + Send + Sync>,
}

fn netgear_model(cfg: &Config) -> Result<EmxModel> {
    EmxModel::from_name(&cfg.switch.model).ok_or_else(|| {
        anyhow!(
            "netgear-plus: unsupported model {:?} (GS810EMX, GS110EMX, XS512EM)",
            cfg.switch.model
        )
    })
}

/// Static hardware description, without any I/O or secret.
pub fn hardware(cfg: &Config) -> Result<HardwareInfo> {
    match cfg.switch.driver.as_str() {
        "netgear-plus" => Ok(netgear_model(cfg)?.hardware()),
        other => bail!("unknown switch.driver {other:?} (available: netgear-plus)"),
    }
}

/// Whether the configured model supports port control. No I/O.
pub fn supports_port_control(cfg: &Config) -> Result<bool> {
    match cfg.switch.driver.as_str() {
        "netgear-plus" => Ok(netgear_model(cfg)?.port_control()),
        other => bail!("unknown switch.driver {other:?} (available: netgear-plus)"),
    }
}

pub fn build(cfg: &Config) -> Result<Driver> {
    match cfg.switch.driver.as_str() {
        "netgear-plus" => {
            let model = netgear_model(cfg)?;
            if !model.tested() {
                warn!(
                    model = model.name(),
                    "this model is UNTESTED with this bridge"
                );
            }
            let backend = Arc::new(match (&cfg.switch.fixtures_dir, cfg.controlled_ports()) {
                (Some(dir), _) => {
                    warn!(dir = %dir.display(), "LAB MODE: serving fixture pages, no switch is contacted");
                    NetgearPlusBackend::fixtures(model, dir, Limits::default())
                }
                (None, Some(allowed)) => NetgearPlusBackend::http_with_port_control(
                    model,
                    cfg.password()?,
                    &cfg.switch.host,
                    Limits::default(),
                    allowed,
                )
                .map_err(|e| anyhow!("{e}"))?,
                (None, None) => NetgearPlusBackend::http(
                    model,
                    cfg.password()?,
                    &cfg.switch.host,
                    Limits::default(),
                )
                .map_err(|e| anyhow!("{e}"))?,
            });
            let b2 = backend.clone();
            Ok(Driver {
                backend,
                report: Box::new(move || {
                    serde_json::to_value(b2.last_report()).unwrap_or_default()
                }),
            })
        }
        other => bail!("unknown switch.driver {other:?} (available: netgear-plus)"),
    }
}
