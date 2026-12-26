//! Port control: enabling/disabling a switch port from the controller.
//!
//! Opt-in and limited to an explicit list of ports. Three parts:
//!
//! * [`parse_port_status`] reads the wanted state of each port in the
//!   `system_cfg` text of a `setparam`;
//! * [`update_desired`] compares it with the last wanted states (persisted in
//!   the adoption state) and keeps **transitions** only. The controller sends
//!   its whole configuration at adoption and for any setting: the first one is
//!   a baseline, and a state that did not change is never an order;
//! * [`PortControl`] holds the pending orders between the inform agent, which
//!   submits them, and the poll task, the only one that talks to the switch.
//!
//! An order is written at most twice, never in a loop, and only a read of the
//! switch confirms it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{watch, Notify};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::backend::{BackendError, PortState, WriteOutcome};

/// Quiet time after the last change of a port before it is written, so that
/// quick toggles end up as one write (or none): the last state wins.
pub const SETTLE: Duration = Duration::from_secs(5);
/// Minimum time between two write sessions, all ports included.
pub const WRITE_GAP: Duration = Duration::from_secs(30);
/// Write sessions per order: the first one and a single retry.
pub const MAX_ATTEMPTS: u8 = 2;
/// An order that could not be carried out within this time is abandoned: a
/// port must not go down long after the click that asked for it.
pub const ORDER_TTL: Duration = Duration::from_secs(600);

/// Wanted state (`true` = enabled) of the ports described by a `system_cfg`.
///
/// Format sent by UniFi Network 10.6 to a switch, for each port:
///
/// ```text
/// switch.port.5.name=Port 5
/// switch.port.5.status=disabled      <- only when the port is disabled
/// switch.port.5.opmode=switch
/// ```
///
/// An enabled port has **no** `status` line. Its absence therefore means
/// "enabled", but only if the rest of the port's block is there (`opmode`,
/// written after `status`): a port the text does not describe, or describes
/// with an unknown or contradictory `status`, is left out of the result.
/// Nothing but `status=disabled` ever means "disabled".
pub fn parse_port_status(system_cfg: &str) -> BTreeMap<u16, bool> {
    #[derive(Default)]
    struct Block {
        opmode: bool,
        status: Option<bool>,
        invalid: bool,
    }
    let mut blocks: BTreeMap<u16, Block> = BTreeMap::new();
    for line in system_cfg.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some((port, field)) = key
            .trim()
            .strip_prefix("switch.port.")
            .and_then(|r| r.split_once('.'))
        else {
            continue;
        };
        let Some(port) = port.parse::<u16>().ok().filter(|p| *p > 0) else {
            continue;
        };
        let block = blocks.entry(port).or_default();
        match field {
            "opmode" => block.opmode = true,
            "status" => {
                let status = match value.trim() {
                    "disabled" => Some(false),
                    "enabled" => Some(true),
                    _ => None,
                };
                block.invalid |= status.is_none()
                    || block
                        .status
                        .is_some_and(|previous| Some(previous) != status);
                block.status = status;
            }
            _ => {}
        }
    }
    blocks
        .into_iter()
        .filter(|(_, b)| !b.invalid)
        .filter_map(|(port, b)| match b.status {
            Some(s) => Some((port, s)),
            None if b.opmode => Some((port, true)),
            None => None,
        })
        .collect()
}

/// Result of [`update_desired`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DesiredUpdate {
    /// Ports whose wanted state changed (`true` = enable).
    pub changes: Vec<(u16, bool)>,
    /// The map changed and must be persisted.
    pub modified: bool,
}

/// Record the wanted states and return the transitions. A port seen for the
/// first time only gets its baseline; a port missing from `wanted` keeps its
/// last wanted state.
pub fn update_desired(
    desired: &mut Option<BTreeMap<u16, bool>>,
    wanted: &BTreeMap<u16, bool>,
) -> DesiredUpdate {
    let mut update = DesiredUpdate::default();
    if wanted.is_empty() {
        // E.g. the first setparam of an adoption: no port configuration yet.
        return update;
    }
    let map = desired.get_or_insert_with(BTreeMap::new);
    for (&port, &enabled) in wanted {
        match map.insert(port, enabled) {
            None => update.modified = true,
            Some(previous) if previous != enabled => {
                update.modified = true;
                update.changes.push((port, enabled));
            }
            Some(_) => {}
        }
    }
    update
}

/// A pending order.
#[derive(Debug, Clone, Copy)]
struct Order {
    enabled: bool,
    received: Instant,
    attempts: u8,
    /// Distinguishes this order from a later one for the same port.
    id: u64,
}

/// A write the poll task must make now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Write {
    pub port: u16,
    pub enabled: bool,
    id: u64,
}

/// What the poll task must do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Write(Write),
    /// Nothing before this instant (`None`: before the next read or order).
    Wait(Option<Instant>),
}

#[derive(Default)]
struct Inner {
    orders: BTreeMap<u16, Order>,
    desired: BTreeMap<u16, bool>,
    /// Differences already reported, to log each one once.
    drift: BTreeMap<u16, bool>,
    last_id: u64,
    last_write: Option<Instant>,
    /// The state in the cache cannot be trusted until the next good read.
    await_read: bool,
}

/// Orders shared by the inform agent and the poll task.
pub struct PortControl {
    allowed: BTreeSet<u16>,
    inner: Mutex<Inner>,
    notify: Notify,
    /// Number of write sessions finished, whatever their result.
    write_sessions: watch::Sender<u64>,
}

fn verb(enabled: bool) -> &'static str {
    if enabled {
        "enable"
    } else {
        "disable"
    }
}

fn admin_of(ports: &[PortState], port: u16) -> Option<bool> {
    ports
        .iter()
        .find(|p| p.index == port)
        .and_then(|p| p.admin_read)
}

impl PortControl {
    pub fn new(allowed: impl IntoIterator<Item = u16>) -> Self {
        Self {
            allowed: allowed.into_iter().collect(),
            inner: Mutex::new(Inner::default()),
            notify: Notify::new(),
            write_sessions: watch::Sender::new(0),
        }
    }

    pub fn allowed(&self) -> &BTreeSet<u16> {
        &self.allowed
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // No code panics while holding the lock; the data stays consistent.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Last wanted states, only used to report differences with the switch.
    pub fn set_desired(&self, desired: &BTreeMap<u16, bool>) {
        self.lock().desired = desired.clone();
    }

    /// The device was forgotten or adopted again: nothing pending survives.
    pub fn reset(&self) {
        let mut g = self.lock();
        for (port, o) in std::mem::take(&mut g.orders) {
            warn!(
                port,
                order = verb(o.enabled),
                "order dropped: new adoption state"
            );
        }
        g.desired.clear();
        g.drift.clear();
    }

    /// Queue the transitions sent by the controller. Ports that are not
    /// allowed are refused here (and once more by the driver).
    pub fn submit(&self, changes: &[(u16, bool)]) {
        let now = Instant::now();
        let mut g = self.lock();
        for &(port, enabled) in changes {
            if !self.allowed.contains(&port) {
                warn!(
                    port,
                    order = verb(enabled),
                    "order REFUSED: this port is not in control.allowed_ports, the switch is not touched"
                );
                continue;
            }
            g.last_id += 1;
            let id = g.last_id;
            let replaced = g.orders.insert(
                port,
                Order {
                    enabled,
                    received: now,
                    attempts: 0,
                    id,
                },
            );
            info!(
                port,
                order = verb(enabled),
                replaces_pending = replaced.is_some(),
                "order received from the controller"
            );
        }
        drop(g);
        self.notify.notify_one();
    }

    /// Resolves when an order was submitted since the last call.
    pub async fn submitted(&self) {
        self.notify.notified().await;
    }

    /// Changes each time a write session ends, confirmed or not: at most once
    /// per [`WRITE_GAP`].
    pub fn write_sessions(&self) -> watch::Receiver<u64> {
        self.write_sessions.subscribe()
    }

    pub fn pending(&self) -> usize {
        self.lock().orders.len()
    }

    /// Decide what to do at `now`. `read_ok` tells if the last read of the
    /// switch succeeded, `ports` is the last known state.
    pub fn next(&self, now: Instant, read_ok: bool, ports: &[PortState]) -> Next {
        let mut g = self.lock();
        g.orders.retain(|port, o| {
            let expired = now.saturating_duration_since(o.received) >= ORDER_TTL;
            if expired {
                error!(
                    port,
                    order = verb(o.enabled),
                    attempts = o.attempts,
                    "order ABANDONED: it could not be carried out in time; toggle the port again in the controller"
                );
            }
            !expired
        });
        // Never decide, and never open a write session, on a state that is
        // not known: wait for the next good read.
        if !read_ok || g.await_read {
            return Next::Wait(None);
        }
        let settled = |o: &Order| o.received + SETTLE <= now;
        g.orders.retain(|port, o| {
            if !settled(o) {
                return true;
            }
            if admin_of(ports, *port) == Some(o.enabled) {
                info!(
                    port,
                    order = verb(o.enabled),
                    attempts = o.attempts,
                    "order done: the switch reports the requested state"
                );
                return false;
            }
            if o.attempts >= MAX_ATTEMPTS {
                error!(
                    port,
                    order = verb(o.enabled),
                    attempts = o.attempts,
                    "order FAILED: the switch still reports the old state; giving up, the controller keeps showing the real one"
                );
                return false;
            }
            true
        });
        let Some((&port, order)) = g
            .orders
            .iter()
            .filter(|(_, o)| settled(o))
            .min_by_key(|(_, o)| o.id)
        else {
            return Next::Wait(g.orders.values().map(|o| o.received + SETTLE).min());
        };
        match g.last_write.map(|t| t + WRITE_GAP) {
            Some(t) if t > now => Next::Wait(Some(t)),
            _ => Next::Write(Write {
                port,
                enabled: order.enabled,
                id: order.id,
            }),
        }
    }

    /// Record the result of a write session. Returns true when it settled the
    /// order; otherwise the next good read decides.
    pub fn finish(&self, w: Write, result: &Result<WriteOutcome, BackendError>) -> bool {
        let order = verb(w.enabled);
        let port = w.port;
        let mut g = self.lock();
        g.last_write = Some(Instant::now());
        let done = match result {
            Ok(WriteOutcome::Confirmed) => {
                info!(port, order, "port written and confirmed by a read-back");
                true
            }
            Ok(WriteOutcome::AlreadySet) => {
                info!(
                    port,
                    order, "port already in the requested state: nothing written"
                );
                true
            }
            Err(BackendError::Refused(reason)) => {
                error!(port, order, %reason, "order REFUSED: nothing written, no retry");
                true
            }
            Ok(WriteOutcome::Unexpected(state)) => {
                error!(port, order, %state, "order FAILED: the write left the port in an unexpected state; no retry");
                true
            }
            Ok(WriteOutcome::NotApplied) => {
                warn!(
                    port,
                    order, "write accepted by the switch but NOT applied (read-back)"
                );
                false
            }
            Ok(WriteOutcome::Uncertain(reason)) => {
                warn!(port, order, %reason, "write sent, result unknown: the next read will tell");
                false
            }
            Err(e) => {
                warn!(port, order, error = %e, "write session failed before anything was written");
                false
            }
        };
        // The order may have been replaced while the session was running: the
        // new one is judged on its own, on a known state.
        g.await_read = !done;
        if g.orders.get(&port).is_some_and(|o| o.id == w.id) {
            if done {
                g.orders.remove(&port);
            } else if let Some(o) = g.orders.get_mut(&port) {
                o.attempts += 1;
            }
        }
        drop(g);
        self.write_sessions.send_modify(|n| *n += 1);
        done
    }

    /// A regular read succeeded: its state is known again. Differences between
    /// the controller and the switch are reported once, never corrected.
    pub fn on_read(&self, ports: &[PortState]) {
        let mut g = self.lock();
        g.await_read = false;
        for &port in &self.allowed {
            let (Some(actual), Some(&wanted)) = (admin_of(ports, port), g.desired.get(&port))
            else {
                continue;
            };
            if actual == wanted {
                g.drift.remove(&port);
            } else if !g.orders.contains_key(&port) && g.drift.insert(port, actual) != Some(actual)
            {
                warn!(
                    port,
                    switch_enabled = actual,
                    controller_enabled = wanted,
                    "the controller's setting differs from the switch; left as is, toggle the port in the controller to apply it"
                );
            }
        }
    }

    /// Orders left when the bridge stops: they are not kept.
    pub fn log_unfinished(&self) {
        for (port, o) in &self.lock().orders {
            warn!(
                port,
                order = verb(o.enabled),
                "stopping with a pending order: it is dropped, toggle the port again to apply it"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from UniFi Network 10.6 (identifiers replaced).
    fn captured(name: &str) -> String {
        let p = format!(
            "{}/tests/fixtures/setparam/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
        v["system_cfg"].as_str().unwrap_or_default().to_string()
    }

    fn ports(states: &[(u16, bool)]) -> Vec<PortState> {
        states
            .iter()
            .map(|&(index, enabled)| PortState {
                index,
                enabled,
                admin_read: Some(enabled),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn captured_configurations_are_understood() {
        let all_on: BTreeMap<u16, bool> = (1..=10).map(|p| (p, true)).collect();
        assert_eq!(parse_port_status(&captured("adoption_config")), all_on);
        let mut off5 = all_on.clone();
        off5.insert(5, false);
        assert_eq!(parse_port_status(&captured("port5_disabled")), off5);
        assert_eq!(parse_port_status(&captured("port5_enabled")), all_on);
        assert_eq!(parse_port_status(&captured("port6_fixed_speed")), all_on);
        assert!(parse_port_status(&captured("adoption_key")).is_empty());
    }

    #[test]
    fn a_missing_or_unreadable_key_never_means_disabled() {
        for cfg in [
            "",
            "switch.port.5.name=Port 5\n", // cut before `status` could appear
            "switch.port.5.status=\nswitch.port.5.opmode=switch\n",
            "switch.port.5.status=disable\nswitch.port.5.opmode=switch\n",
            "switch.port.5.status=0\n",
            "switch.port.5.status=enabled\nswitch.port.5.status=disabled\nswitch.port.5.opmode=switch\n",
            "switch.port.0.status=disabled\n",
            "switch.port.x.status=disabled\n",
            "switch.port.5.poe.status=disabled\n",
            "switch.port.5.status\n",
            "switch.port.5.enabled=disabled\n",
        ] {
            assert!(parse_port_status(cfg).is_empty(), "{cfg:?}");
        }
        assert_eq!(
            parse_port_status("switch.port.5.status=enabled\n"),
            [(5, true)].into()
        );
    }

    #[test]
    fn the_first_configuration_is_a_baseline_then_only_transitions_count() {
        let mut desired = None;
        // Adoption: a key without configuration, then the configuration, with
        // a port already disabled in the controller.
        let none = parse_port_status(&captured("adoption_key"));
        assert_eq!(
            update_desired(&mut desired, &none),
            DesiredUpdate::default()
        );
        assert_eq!(desired, None);
        let off = parse_port_status(&captured("port5_disabled"));
        let u = update_desired(&mut desired, &off);
        assert!(u.modified && u.changes.is_empty());
        // Same configuration again (another setting changed, resend...).
        assert_eq!(update_desired(&mut desired, &off), DesiredUpdate::default());
        // Real transitions.
        let on = parse_port_status(&captured("port5_enabled"));
        assert_eq!(update_desired(&mut desired, &on).changes, [(5, true)]);
        let other = parse_port_status(&captured("port6_fixed_speed"));
        assert_eq!(
            update_desired(&mut desired, &other),
            DesiredUpdate::default()
        );
        assert_eq!(update_desired(&mut desired, &off).changes, [(5, false)]);
        // A port missing from a message keeps its last state; a port seen for
        // the first time gets a baseline.
        let u = update_desired(&mut desired, &[(11, false)].into());
        assert!(u.modified && u.changes.is_empty());
        assert!(!desired.as_ref().unwrap()[&5]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_outside_the_list_is_refused() {
        let c = PortControl::new([5]);
        c.submit(&[(1, false), (3, false), (6, false)]);
        assert_eq!(c.pending(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn quick_toggles_are_grouped_and_the_last_state_wins() {
        let c = PortControl::new([5]);
        let on = ports(&[(5, true)]);
        c.submit(&[(5, false)]);
        let t0 = Instant::now();
        assert_eq!(c.next(t0, true, &on), Next::Wait(Some(t0 + SETTLE)));
        tokio::time::advance(Duration::from_secs(3)).await;
        c.submit(&[(5, true)]);
        tokio::time::advance(Duration::from_secs(3)).await;
        // Settling restarts with the last change.
        assert!(matches!(
            c.next(Instant::now(), true, &on),
            Next::Wait(Some(_))
        ));
        tokio::time::advance(SETTLE).await;
        // Back to the state of the switch: nothing to write.
        assert_eq!(c.next(Instant::now(), true, &on), Next::Wait(None));
        assert_eq!(c.pending(), 0);
    }

    fn expect_write(c: &PortControl, state: &[PortState]) -> Write {
        match c.next(Instant::now(), true, state) {
            Next::Write(w) => w,
            other => panic!("expected a write, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn writes_are_spaced_and_made_one_port_at_a_time() {
        let c = PortControl::new([5, 6]);
        let on = ports(&[(5, true), (6, true)]);
        c.submit(&[(6, false), (5, false)]);
        tokio::time::advance(SETTLE).await;
        let w = expect_write(&c, &on);
        assert_eq!((w.port, w.enabled), (6, false), "oldest order first");
        assert!(c.finish(w, &Ok(WriteOutcome::Confirmed)));
        let now = Instant::now();
        let state = ports(&[(5, true), (6, false)]);
        assert_eq!(c.next(now, true, &state), Next::Wait(Some(now + WRITE_GAP)));
        tokio::time::advance(WRITE_GAP).await;
        assert_eq!(expect_write(&c, &state).port, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn one_retry_after_a_read_then_the_order_is_dropped() {
        for failure in [
            Ok(WriteOutcome::NotApplied),
            Ok(WriteOutcome::Uncertain("timeout".into())),
            Err(BackendError::LoginRefused),
        ] {
            let c = PortControl::new([5]);
            let on = ports(&[(5, true)]);
            c.submit(&[(5, false)]);
            tokio::time::advance(SETTLE).await;
            for attempt in 1..=MAX_ATTEMPTS {
                let w = expect_write(&c, &on);
                assert!(!c.finish(w, &failure));
                tokio::time::advance(WRITE_GAP * 2).await;
                // Nothing before a good read, however long it takes.
                assert_eq!(c.next(Instant::now(), true, &on), Next::Wait(None));
                assert_eq!(c.next(Instant::now(), false, &on), Next::Wait(None));
                assert_eq!(c.pending(), 1, "attempt {attempt}");
                c.on_read(&on);
            }
            assert_eq!(c.next(Instant::now(), true, &on), Next::Wait(None));
            assert_eq!(c.pending(), 0, "given up after {MAX_ATTEMPTS} attempts");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_uncertain_write_can_be_confirmed_by_the_next_read() {
        let c = PortControl::new([5]);
        c.submit(&[(5, false)]);
        tokio::time::advance(SETTLE).await;
        let w = expect_write(&c, &ports(&[(5, true)]));
        c.finish(w, &Ok(WriteOutcome::Uncertain("timeout".into())));
        let off = ports(&[(5, false)]);
        c.on_read(&off);
        tokio::time::advance(WRITE_GAP).await;
        assert_eq!(c.next(Instant::now(), true, &off), Next::Wait(None));
        assert_eq!(c.pending(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_order_after_an_uncertain_write_waits_for_a_read() {
        // "disable" may or may not have been applied when "enable" arrives.
        // The cache still says "enabled": trusting it would drop the order and
        // could leave the port down.
        let c = PortControl::new([5]);
        let stale = ports(&[(5, true)]);
        c.submit(&[(5, false)]);
        tokio::time::advance(SETTLE).await;
        let w = expect_write(&c, &stale);
        c.submit(&[(5, true)]); // while the session is running
        c.finish(w, &Ok(WriteOutcome::Uncertain("timeout".into())));
        tokio::time::advance(WRITE_GAP).await;
        assert_eq!(c.next(Instant::now(), true, &stale), Next::Wait(None));
        assert_eq!(c.pending(), 1);
        let off = ports(&[(5, false)]);
        c.on_read(&off);
        let w = expect_write(&c, &off);
        assert_eq!((w.port, w.enabled), (5, true));
        // Its own attempts: the earlier order's failure is not counted.
        c.finish(w, &Ok(WriteOutcome::NotApplied));
        c.on_read(&off);
        tokio::time::advance(WRITE_GAP).await;
        expect_write(&c, &off);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_or_an_unexpected_state_is_final() {
        for result in [
            Err(BackendError::Refused("forced speed".into())),
            Ok(WriteOutcome::Unexpected("100M Full".into())),
        ] {
            let c = PortControl::new([5]);
            c.submit(&[(5, false)]);
            tokio::time::advance(SETTLE).await;
            let w = expect_write(&c, &ports(&[(5, true)]));
            assert!(c.finish(w, &result));
            assert_eq!(c.pending(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_write_while_reads_fail_and_old_orders_expire() {
        let c = PortControl::new([5]);
        let on = ports(&[(5, true)]);
        c.submit(&[(5, false)]);
        tokio::time::advance(ORDER_TTL - Duration::from_secs(1)).await;
        assert_eq!(c.next(Instant::now(), false, &on), Next::Wait(None));
        assert_eq!(c.pending(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        // The switch answers again, too late: the port is left alone.
        assert_eq!(c.next(Instant::now(), true, &on), Next::Wait(None));
        assert_eq!(c.pending(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_adoption_drops_pending_orders() {
        let c = PortControl::new([5]);
        c.submit(&[(5, false)]);
        c.reset();
        tokio::time::advance(SETTLE).await;
        assert_eq!(
            c.next(Instant::now(), true, &ports(&[(5, true)])),
            Next::Wait(None)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_difference_with_the_controller_is_never_corrected() {
        let c = PortControl::new([5]);
        c.set_desired(&[(5, false)].into());
        let on = ports(&[(5, true)]);
        c.on_read(&on);
        c.on_read(&on);
        assert_eq!(c.pending(), 0);
        assert_eq!(c.next(Instant::now(), true, &on), Next::Wait(None));
    }
}
