//! `switch-inform-bridge`: make a non-UniFi switch appear in a UniFi Network
//! controller, read-only.

mod config;
mod drivers;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use switch_inform_core::agent::Agent;
use switch_inform_core::models::{self, UnifiModel};
use switch_inform_core::payload::DeviceIdentity;
use switch_inform_core::poller::{self, PollPolicy, SnapshotCache};
use switch_inform_core::state::StateStore;
use switch_inform_core::HardwareInfo;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::Config;

#[derive(Parser)]
#[command(
    version,
    about = "Show a non-UniFi switch in a UniFi Network controller (read-only)."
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

async fn run(cfg: Config) -> Result<()> {
    let store = StateStore::new(cfg.inform.state_file.clone());
    check_state_writable(&store)?;
    let d = drivers::build(&cfg)?;
    let hw = d.backend.hardware();
    let model = pick_model(&cfg, &hw)?;
    info!(
        driver = %cfg.switch.driver,
        switch_model = %hw.model,
        unifi_model = model.code,
        poll_interval_s = cfg.poll.interval_secs,
        lab_fixtures = cfg.switch.fixtures_dir.is_some(),
        "starting (read-only: controller configuration is never applied)"
    );
    let cache = SnapshotCache::new();
    let (tx, rx) = watch::channel(false);
    let policy = PollPolicy::new(cfg.poll_interval(), cfg.max_backoff());
    let poll = tokio::spawn(poller::run(
        d.backend.clone(),
        cache.clone(),
        policy,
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
            uplink_port: cfg.inform.uplink_port,
        },
        hardware: hw,
        cache,
        store,
        started: Instant::now(),
        stale_after: policy.stale_after(cfg.poll.stale_after_intervals),
    });
    let inform = tokio::spawn(agent.run(rx));

    shutdown_signal()
        .await
        .context("installing signal handlers")?;
    info!("shutdown requested: waiting for any switch session to finish (logout)");
    let _ = tx.send(true);
    // The poller finishes the read in progress (bounded by the backend deadline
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
}
