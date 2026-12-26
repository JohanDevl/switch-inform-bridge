//! `switch-inform-bridge`: make a non-UniFi switch appear in a UniFi Network
//! controller. Read-only, unless port control is enabled.

mod config;
mod drivers;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use switch_inform_core::agent::Agent;
use switch_inform_core::control::PortControl;
use switch_inform_core::models::{self, UnifiModel};
use switch_inform_core::payload::DeviceIdentity;
use switch_inform_core::poller::{self, PollPolicy, SnapshotCache};
use switch_inform_core::state::StateStore;
use switch_inform_core::{HardwareInfo, Mac};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::Config;

#[derive(Parser)]
#[command(
    version,
    about = "Show a non-UniFi switch in a UniFi Network controller (read-only by default)."
)]
struct Cli {
    /// Path to the TOML configuration.
    #[arg(short, long, default_value = "/config/config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the bridge (default).
    Run,
    /// Validate the configuration and print the impersonated model. No network I/O.
    Check,
    /// Perform exactly one read of the switch and print it as JSON (no secrets).
    ReadOnce,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,reqwest=warn,hyper=warn".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    // Port-layout checks (static clients on existing ports); no I/O.
    cfg.validate_hardware(&drivers::hardware(&cfg)?)?;
    if cfg.control.enabled && !drivers::supports_port_control(&cfg)? {
        bail!(
            "control.enabled: port control is not available for {}",
            cfg.switch.model
        );
    }
    match cli.cmd.unwrap_or(Cmd::Run) {
        Cmd::Check => check(&cfg),
        Cmd::ReadOnce => read_once(&cfg).await,
        Cmd::Run => run(cfg).await,
    }
}

fn pick_model(cfg: &Config, hw: &HardwareInfo) -> Result<&'static UnifiModel> {
    let m = if cfg.inform.unifi_model.eq_ignore_ascii_case("auto") {
        models::select(hw).ok_or_else(|| {
            anyhow!(
                "no known UniFi model with {} ports; set inform.unifi_model explicitly",
                hw.port_count()
            )
        })?
    } else {
        models::by_code(&cfg.inform.unifi_model)
            .ok_or_else(|| anyhow!("unknown inform.unifi_model {:?}", cfg.inform.unifi_model))?
    };
    if m.port_count() != hw.port_count() {
        warn!(
            model = m.code,
            unifi_ports = m.port_count(),
            switch_ports = hw.port_count(),
            "port count mismatch"
        );
    }
    Ok(m)
}

fn check(cfg: &Config) -> Result<()> {
    let hw = drivers::hardware(cfg)?;
    let m = pick_model(cfg, &hw)?;
    println!(
        "driver={} model={} ports={} -> UniFi {} ({})",
        cfg.switch.driver,
        hw.model,
        hw.port_count(),
        m.code,
        m.display
    );
    for p in &hw.ports {
        println!(
            "  port {:>2}: {:?} {} Mbit/s",
            p.index, p.media, p.max_speed_mbps
        );
    }
    for c in &cfg.inform.static_clients {
        println!(
            "  static client {} on port {}{}",
            c.mac,
            c.port,
            c.name
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        );
    }
    match cfg.controlled_ports() {
        Some(ports) => println!("  port control: ENABLED for ports {ports:?}"),
        None => println!("  port control: off (read-only)"),
    }
    Ok(())
}

/// Await `task` to completion even if `signal` fires first: a switch session
/// in progress must end with its logout, never be killed half-way.
async fn complete_despite_signal<T, S>(mut task: tokio::task::JoinHandle<T>, signal: S) -> Result<T>
where
    S: std::future::Future<Output = std::io::Result<()>>,
{
    tokio::select! {
        r = &mut task => return r.context("read task failed"),
        s = signal => {
            s.context("installing signal handlers")?;
            warn!("interrupt received: finishing the switch session (logout) before exiting");
        }
    }
    task.await.context("read task failed")
}

async fn read_once(cfg: &Config) -> Result<()> {
    let d = drivers::build(cfg)?;
    let t0 = Instant::now();
    let backend = d.backend.clone();
    // The read runs in its own task; SIGINT/SIGTERM only stop the process
    // after the session has logged out (bounded by the backend deadline).
    let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = interrupted.clone();
    let signal = async move {
        shutdown_signal().await?;
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    };
    let res =
        complete_despite_signal(tokio::spawn(async move { backend.read().await }), signal).await?;
    let report = (d.report)();
    let out = serde_json::json!({
        "ok": res.is_ok(),
        "error": res.as_ref().err().map(|e| e.to_string()),
        "elapsed_ms": t0.elapsed().as_millis() as u64,
        "session": report,
        "snapshot": res.ok(),
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    if interrupted.load(std::sync::atomic::Ordering::SeqCst) {
        bail!("interrupted (the switch session was closed first)");
    }
    Ok(())
}

/// Refuse to start if the adoption state cannot be persisted: otherwise the
/// device key received at adoption would be lost at the next restart and the
/// device could not reconnect until forgotten in the controller.
fn check_state_writable(store: &StateStore) -> Result<()> {
    store.check_writable().with_context(|| {
        format!(
            "the directory of inform.state_file ({}) is not writable. In Docker the \
             bridge runs as uid 65532: for a bind mount, run `chown 65532:65532` on \
             the host directory",
            store.path().display()
        )
    })
}

/// Refuse to start with a device key adopted under another MAC: the
/// controller would see an unknown device sending undecipherable informs.
fn check_state_mac(store: &StateStore, mac: Mac) -> Result<()> {
    // An unreadable file is handled (and logged) by the agent itself.
    let Ok(state) = store.load() else {
        return Ok(());
    };
    if let Some(old) = state.issued_for_other_mac(mac) {
        bail!(
            "{} was adopted with MAC {old}, but inform.mac is now {mac}. After changing \
             inform.mac, delete this file, then forget the old device in the controller \
             and adopt the new one",
            store.path().display()
        );
    }
    Ok(())
}

async fn run(cfg: Config) -> Result<()> {
    let store = StateStore::new(cfg.inform.state_file.clone());
    check_state_writable(&store)?;
    check_state_mac(&store, cfg.inform.mac)?;
    if !cfg.inform.mac.is_locally_administered() {
        info!(
            mac = %cfg.inform.mac,
            "inform.mac is a universally administered address: it must be the switch's own MAC"
        );
    }
    let d = drivers::build(&cfg)?;
    let hw = d.backend.hardware();
    let model = pick_model(&cfg, &hw)?;
    info!(
        driver = %cfg.switch.driver,
        switch_model = %hw.model,
        unifi_model = model.code,
        poll_interval_s = cfg.poll.interval_secs,
        lab_fixtures = cfg.switch.fixtures_dir.is_some(),
        "starting ({})",
        if cfg.control.enabled {
            "port control enabled: only enabling/disabling the allowed ports is applied"
        } else {
            "read-only: controller configuration is never applied"
        }
    );
    let control = cfg
        .controlled_ports()
        .map(|ports| Arc::new(PortControl::new(ports)));
    if let Some(c) = &control {
        warn!(
            allowed_ports = ?c.allowed(),
            "PORT CONTROL ENABLED: the controller can disable these ports of the switch; \
             the port of the host running this bridge must not be one of them"
        );
    }
    if !cfg.inform.static_clients.is_empty() {
        info!(
            count = cfg.inform.static_clients.len(),
            "static clients configured: reported behind their port while it is up, \
             never read from the switch (keep the list in sync when cables move)"
        );
    }
    let cache = SnapshotCache::new();
    let (tx, rx) = watch::channel(false);
    let policy = PollPolicy::new(cfg.poll_interval(), cfg.max_backoff());
    let poll = tokio::spawn(poller::run_with_control(
        d.backend.clone(),
        cache.clone(),
        policy,
        control.clone(),
        rx.clone(),
    ));
    let agent = Arc::new(Agent {
        identity: DeviceIdentity {
            mac: cfg.inform.mac,
            ip: cfg.inform.ip.clone(),
            hostname: cfg.inform.hostname.clone(),
            model,
            firmware: cfg.inform.firmware.clone(),
            inform_url: cfg.inform.url.clone(),
            inform_ip: String::new(),
            uplink_port: cfg.inform.uplink_port(),
            uplink_neighbor: cfg.uplink_neighbor(),
            static_clients: cfg.static_clients(),
        },
        hardware: hw,
        cache,
        store,
        started: Instant::now(),
        stale_after: policy.stale_after(cfg.poll.stale_after_intervals),
        control,
    });
    let inform = tokio::spawn(agent.run(rx));

    shutdown_signal()
        .await
        .context("installing signal handlers")?;
    info!("shutdown requested: waiting for any switch session to finish (logout)");
    let _ = tx.send(true);
    // The poller finishes the session in progress (bounded by the backend deadline
    // plus logout) before exiting.
    if tokio::time::timeout(Duration::from_secs(30), poll)
        .await
        .is_err()
    {
        warn!("poller did not stop within 30 s");
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), inform).await;
    info!("stopped");
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => r,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn interrupt_waits_for_the_read_to_finish() {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d2 = done.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await; // session + logout
            d2.store(true, std::sync::atomic::Ordering::SeqCst);
            42
        });
        // The signal fires immediately.
        let v = complete_despite_signal(task, async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(v, 42);
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn without_interrupt_the_result_is_returned() {
        let task = tokio::spawn(async { 7 });
        let v = complete_despite_signal(task, std::future::pending())
            .await
            .unwrap();
        assert_eq!(v, 7);
    }

    #[test]
    fn unwritable_state_directory_stops_the_bridge_with_a_hint() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let err = check_state_writable(&StateStore::new(file.join("state.json"))).unwrap_err();
        assert!(format!("{err:#}").contains("chown 65532:65532"));
        check_state_writable(&StateStore::new(dir.path().join("data/state.json"))).unwrap();
    }

    #[test]
    fn a_state_adopted_under_another_mac_stops_the_bridge() {
        use switch_inform_core::state::AdoptionState;
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state.json"));
        let old: Mac = "02:00:00:00:00:01".parse().unwrap();
        let new: Mac = "00:00:5e:00:53:01".parse().unwrap();
        // No file yet: fine.
        check_state_mac(&store, new).unwrap();
        store
            .save(&AdoptionState {
                adopted: true,
                mac: Some(old),
                ..Default::default()
            })
            .unwrap();
        check_state_mac(&store, old).unwrap();
        let err = check_state_mac(&store, new).unwrap_err().to_string();
        assert!(err.contains("02:00:00:00:00:01"), "{err}");
        assert!(err.contains("delete this file"), "{err}");
    }
}
