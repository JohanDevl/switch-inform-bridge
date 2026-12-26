//! Session-level tests: allow-list, logout on every path, single session.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use switch_inform_core::{BackendError, SecretString, SwitchBackend};

use super::*;
use crate::session::{
    PATH_INTERFACE_STATS, PATH_LOGIN, PATH_LOGIN_PAGE, PATH_LOGOUT, PATH_PORT_SETTINGS,
};
use crate::transport::{Method, Request, Response, TransportError};

const FX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/gs810emx");

#[derive(Clone, Copy)]
enum Fault {
    Status(u16),
    Timeout,
    Panic,
    Slow(Duration),
    Body(&'static str),
}

/// Serves the fixtures, with optional per-path faults, and records every request.
struct Scripted {
    fixtures: FixtureTransport,
    faults: HashMap<&'static str, Fault>,
    log: Mutex<Vec<(Method, &'static str, bool)>>,
    in_flight: AtomicU32,
    max_in_flight: AtomicU32,
}

impl Scripted {
    fn new(faults: &[(&'static str, Fault)]) -> Arc<Self> {
        Arc::new(Self {
            fixtures: FixtureTransport::new(FX),
            faults: faults.iter().copied().collect(),
            log: Mutex::new(Vec::new()),
            in_flight: AtomicU32::new(0),
            max_in_flight: AtomicU32::new(0),
        })
    }
    fn paths(&self) -> Vec<&'static str> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p, _)| *p)
            .collect()
    }
    fn tokens_after_logout(&self) -> usize {
        let log = self.log.lock().unwrap();
        let Some(pos) = log.iter().position(|(_, p, _)| *p == PATH_LOGOUT) else {
            return 0;
        };
        log[pos + 1..].iter().filter(|(_, _, tok)| *tok).count()
    }
}

#[async_trait]
impl Transport for Scripted {
    async fn send(&self, req: &Request) -> Result<Response, TransportError> {
        let has_token = req.cookie.is_some();
        self.log
            .lock()
            .unwrap()
            .push((req.method.clone(), req.path, has_token));
        let n = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(n, Ordering::SeqCst);
        let res = async {
            match self.faults.get(req.path) {
                Some(Fault::Status(s)) => Ok(Response {
                    status: *s,
                    body: String::new(),
                }),
                Some(Fault::Timeout) => Err(TransportError::Timeout),
                Some(Fault::Panic) => panic!("injected panic"),
                Some(Fault::Slow(d)) => {
                    tokio::time::sleep(*d).await;
                    self.fixtures.send(req).await
                }
                Some(Fault::Body(b)) => Ok(Response {
                    status: 200,
                    body: (*b).to_string(),
                }),
                None => self.fixtures.send(req).await,
            }
        }
        .await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        res
    }
}

fn backend(t: Arc<Scripted>) -> NetgearPlusBackend {
    NetgearPlusBackend::new(
        EmxModel::Gs810emx,
        SecretString::new("fixture".into()),
        t,
        Limits::default(),
    )
}

const FULL: [&str; 5] = [
    PATH_LOGIN_PAGE,
    PATH_LOGIN,
    PATH_PORT_SETTINGS,
    PATH_INTERFACE_STATS,
    PATH_LOGOUT,
];

#[tokio::test]
async fn happy_path_reads_ten_ports_and_logs_out() {
    let t = Scripted::new(&[]);
    let b = backend(t.clone());
    let snap = b.read().await.unwrap();
    assert_eq!(snap.ports.len(), 10);
    assert_eq!(snap.ports[0].speed_mbps, 10_000);
    assert_eq!(snap.ports[0].rx_bytes, 912_345_678_901);
    assert_eq!(snap.model_read.as_deref(), Some("GS810EMX"));
    assert_eq!(t.paths(), FULL);
    let r = b.last_report().unwrap();
    assert_eq!(r.posts, 1);
    assert!(r.logout.attempted && r.logout.redirected_to_login);
    // Exactly one POST, and it is the login.
    let posts: Vec<_> = t
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _, _)| *m == Method::Post)
        .map(|(_, p, _)| *p)
        .collect();
    assert_eq!(posts, [PATH_LOGIN]);
}

#[tokio::test]
async fn logout_after_http_error() {
    let t = Scripted::new(&[(PATH_PORT_SETTINGS, Fault::Status(500))]);
    let b = backend(t.clone());
    assert!(b.read().await.is_err());
    assert_eq!(
        t.paths(),
        [PATH_LOGIN_PAGE, PATH_LOGIN, PATH_PORT_SETTINGS, PATH_LOGOUT]
    );
}

#[tokio::test]
async fn logout_after_timeout() {
    let t = Scripted::new(&[(PATH_INTERFACE_STATS, Fault::Timeout)]);
    let b = backend(t.clone());
    assert!(matches!(b.read().await, Err(BackendError::Unreachable(_))));
    assert_eq!(t.paths().last(), Some(&PATH_LOGOUT));
}

#[tokio::test]
async fn logout_after_parse_error() {
    let t = Scripted::new(&[(
        PATH_INTERFACE_STATS,
        Fault::Body("<html><table><tr><td>1</td></tr></table></html>"),
    )]);
    let b = backend(t.clone());
    assert!(matches!(b.read().await, Err(BackendError::Parse(_))));
    assert_eq!(t.paths(), FULL);
}

#[tokio::test]
async fn no_logout_once_the_switch_closed_the_session() {
    // The login page instead of a data page, in its two forms: the token is
    // dead, and a logout would replay it.
    for page in [
        "<html><input id='rand' value='1'></html>",
        "<html><head><title>Redirect to Login</title></head></html>",
    ] {
        for (path, sent) in [(PATH_PORT_SETTINGS, 3), (PATH_INTERFACE_STATS, 4)] {
            for control in [false, true] {
                let t = Scripted::new(&[(path, Fault::Body(page))]);
                let b = if control {
                    controlled(t.clone())
                } else {
                    backend(t.clone())
                };
                assert!(matches!(b.read().await, Err(BackendError::Parse(_))));
                assert_eq!(t.paths(), FULL[..sent]);
                assert!(!b.last_report().unwrap().logout.attempted);
            }
        }
    }
}

#[tokio::test]
async fn logout_after_panic() {
    let t = Scripted::new(&[(PATH_INTERFACE_STATS, Fault::Panic)]);
    let b = backend(t.clone());
    assert!(b.read().await.is_err());
    assert_eq!(t.paths(), FULL);
    assert!(b.last_report().unwrap().logout.attempted);
}

#[tokio::test(start_paused = true)]
async fn deadline_stops_reading_but_not_the_logout() {
    // Each data page takes 3 s: login (0 s) + port_settings (3 s) + stats (3 s) = 6 s,
    // then a 3rd slow page would exceed 8 s. Make port_settings slow enough to cross it.
    let t = Scripted::new(&[(PATH_PORT_SETTINGS, Fault::Slow(Duration::from_millis(3900)))]);
    let limits = Limits {
        request_timeout: Duration::from_secs(4),
        deadline: Duration::from_secs(3),
    };
    let b = NetgearPlusBackend::new(
        EmxModel::Gs810emx,
        SecretString::new("x".into()),
        t.clone(),
        limits,
    );
    assert!(matches!(b.read().await, Err(BackendError::Deadline)));
    // interface_stats was refused by the guard (never sent), logout was sent.
    assert_eq!(
        t.paths(),
        [PATH_LOGIN_PAGE, PATH_LOGIN, PATH_PORT_SETTINGS, PATH_LOGOUT]
    );
}

#[tokio::test]
async fn refused_login_means_no_reads_and_nothing_to_log_out() {
    let t = Scripted::new(&[(
        PATH_LOGIN,
        Fault::Body("<html><input id='rand' value='1'></html>"),
    )]);
    let b = backend(t.clone());
    assert!(matches!(b.read().await, Err(BackendError::LoginRefused)));
    assert_eq!(t.paths(), [PATH_LOGIN_PAGE, PATH_LOGIN]);
}

#[tokio::test]
async fn wrong_model_stops_before_login() {
    let t = Scripted::new(&[]);
    let b = NetgearPlusBackend::new(
        EmxModel::Gs110emx,
        SecretString::new("x".into()),
        t.clone(),
        Limits::default(),
    );
    assert!(matches!(b.read().await, Err(BackendError::Guard(_))));
    assert_eq!(t.paths(), [PATH_LOGIN_PAGE]);
}

#[tokio::test(start_paused = true)]
async fn concurrent_reads_never_open_two_sessions() {
    let t = Scripted::new(&[(PATH_PORT_SETTINGS, Fault::Slow(Duration::from_secs(1)))]);
    let b = Arc::new(backend(t.clone()));
    let (r1, r2) = tokio::join!(b.read(), b.read());
    assert!(r1.is_ok() != r2.is_ok(), "exactly one read must be refused");
    assert_eq!(t.max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(t.paths(), FULL);
}

#[tokio::test(start_paused = true)]
async fn cancelled_read_still_logs_out_and_never_replays() {
    let t = Scripted::new(&[(PATH_INTERFACE_STATS, Fault::Slow(Duration::from_secs(3)))]);
    let b = backend(t.clone());
    // Cancel the read while it waits for interface_stats.
    let _ = tokio::time::timeout(Duration::from_secs(1), b.read()).await;
    // Let the logout spawned by Drop run.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let paths = t.paths();
    assert_eq!(paths.last(), Some(&PATH_LOGOUT));
    assert_eq!(paths.iter().filter(|p| **p == PATH_LOGOUT).count(), 1);
    assert_eq!(t.tokens_after_logout(), 0);
}

#[test]
fn allow_list_is_exactly_five_entries_with_one_post() {
    assert_eq!(session::ALLOWED.len(), 5);
    let posts: Vec<_> = session::ALLOWED
        .iter()
        .filter(|(m, _)| *m == Method::Post)
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1, PATH_LOGIN);
}

#[test]
fn models() {
    assert_eq!(EmxModel::from_name("gs810emx"), Some(EmxModel::Gs810emx));
    let hw = EmxModel::Gs810emx.hardware();
    assert_eq!(hw.ports.len(), 10);
    assert_eq!(hw.ports[0].max_speed_mbps, 10_000);
    assert_eq!(hw.ports[2].max_speed_mbps, 1_000);
    assert_eq!(
        switch_inform_core::models::select(&hw).unwrap().code,
        "USLP8P"
    );
    assert!(EmxModel::Gs810emx.tested() && !EmxModel::Gs110emx.tested());
}

fn controlled(t: Arc<Scripted>) -> NetgearPlusBackend {
    backend(t).with_port_control([5].into()).unwrap()
}

#[tokio::test]
async fn port_control_does_not_change_the_read_session() {
    let t = Scripted::new(&[]);
    let b = controlled(t.clone());
    let snap = b.read().await.unwrap();
    assert_eq!(t.paths(), FULL);
    assert_eq!(b.last_report().unwrap().posts, 1);
    assert!(snap.ports.iter().all(|p| p.admin_read == Some(true)));
}

#[tokio::test]
async fn a_write_session_stops_before_the_login_on_another_model() {
    let t = Scripted::new(&[(
        PATH_LOGIN_PAGE,
        Fault::Body("<title>NETGEAR GS110EMX</title><input id='rand' value='1'>"),
    )]);
    let b = controlled(t.clone());
    assert!(matches!(
        b.set_port_enabled(5, false).await,
        Err(BackendError::Guard(_))
    ));
    assert_eq!(t.paths(), [PATH_LOGIN_PAGE]);
}

#[tokio::test]
async fn a_write_session_needs_the_model_to_be_announced() {
    let t = Scripted::new(&[(PATH_LOGIN_PAGE, Fault::Body("<input id='rand' value='1'>"))]);
    let b = controlled(t.clone());
    assert!(matches!(
        b.set_port_enabled(5, false).await,
        Err(BackendError::Refused(_))
    ));
    assert_eq!(t.paths().last(), Some(&PATH_LOGOUT));
    assert!(!t.paths().contains(&PATH_PORT_SETTINGS));
}

#[tokio::test]
async fn a_write_session_logs_out_after_any_failure() {
    for fault in [
        Fault::Panic,
        Fault::Timeout,
        Fault::Status(500),
        Fault::Body("<html></html>"),
    ] {
        let t = Scripted::new(&[(PATH_PORT_SETTINGS, fault)]);
        let b = controlled(t.clone());
        // The first page already fails: an error, because nothing was sent.
        assert!(b.set_port_enabled(5, false).await.is_err());
        assert_eq!(
            t.paths(),
            [PATH_LOGIN_PAGE, PATH_LOGIN, PATH_PORT_SETTINGS, PATH_LOGOUT]
        );
        assert_eq!(b.last_report().unwrap().posts, 1);
    }
}

#[tokio::test]
async fn backend_declares_no_write_capability() {
    let b = backend(Scripted::new(&[]));
    assert_eq!(b.write_capabilities(), Default::default());
    assert!(matches!(
        b.set_port_enabled(1, false).await,
        Err(BackendError::Unsupported)
    ));
}
