//! One guarded web session with an EMx switch.
//!
//! Safety rules enforced here (they come from a production incident where
//! replaying a stale session token froze and rebooted a GS810EMX):
//!
//! * **allow-list**: only the five `(method, path)` pairs below can be sent;
//!   paths are `&'static str` constants, so no caller can build another URL;
//! * **one POST** per session (the login) - never a second login, never a form;
//! * **deadline**: after it, every request except the logout is refused;
//! * **logout always**: [`Session::finish`] consumes the session, so no request
//!   can follow the logout (no token replay); if a session is dropped without
//!   `finish` (task cancelled), `Drop` spawns the logout.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use switch_inform_core::{BackendError, SecretString};
use tracing::{debug, warn};

use crate::crypt::merge_hash;
use crate::parse;
use crate::transport::{Method, Request, Response, Transport, TransportError};

pub const PATH_LOGIN_PAGE: &str = "/";
pub const PATH_LOGIN: &str = "/homepage.html";
pub const PATH_PORT_SETTINGS: &str = "/iss/specific/port_settings.html";
pub const PATH_INTERFACE_STATS: &str = "/iss/specific/interface_stats.html";
pub const PATH_LOGOUT: &str = "/iss/specific/logout.html";

/// The complete allow-list.
pub const ALLOWED: [(Method, &str); 5] = [
    (Method::Get, PATH_LOGIN_PAGE),
    (Method::Post, PATH_LOGIN),
    (Method::Get, PATH_PORT_SETTINGS),
    (Method::Get, PATH_INTERFACE_STATS),
    (Method::Get, PATH_LOGOUT),
];

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub request_timeout: Duration,
    pub deadline: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(4),
            deadline: Duration::from_secs(8),
        }
    }
}

/// Log line for one request (no parameters, no token).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RequestLog {
    pub method: &'static str,
    pub path: &'static str,
    pub status: Option<u16>,
    pub error: Option<String>,
    pub ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct LogoutReport {
    pub attempted: bool,
    pub http_status: Option<u16>,
    /// The logout reply is the login page: the switch closed the session.
    pub redirected_to_login: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SessionReport {
    pub requests: Vec<RequestLog>,
    pub posts: u32,
    pub logout: LogoutReport,
    pub elapsed_ms: u64,
}

pub struct Session {
    transport: Arc<dyn Transport>,
    limits: Limits,
    started: Instant,
    posts: u32,
    token: Option<SecretString>,
    /// A login POST was sent (a session may exist on the switch).
    login_sent: bool,
    finished: bool,
    log: Vec<RequestLog>,
}

impl Session {
    pub fn new(transport: Arc<dyn Transport>, limits: Limits) -> Self {
        Self {
            transport,
            limits,
            started: Instant::now(),
            posts: 0,
            token: None,
            login_sent: false,
            finished: false,
            log: Vec::new(),
        }
    }

    fn check(&mut self, method: &Method, path: &'static str) -> Result<(), BackendError> {
        if self.finished {
            return Err(BackendError::Guard("session already closed".into()));
        }
        if !ALLOWED.iter().any(|(m, p)| m == method && *p == path) {
            return Err(BackendError::Guard(format!(
                "{method:?} {path} is not allow-listed"
            )));
        }
        if *method == Method::Post {
            if self.posts >= 1 {
                return Err(BackendError::Guard(
                    "second POST refused (only one login per session)".into(),
                ));
            }
            self.posts += 1;
        }
        if path != PATH_LOGOUT && self.started.elapsed() > self.limits.deadline {
            return Err(BackendError::Deadline);
        }
        Ok(())
    }

    async fn send(
        &mut self,
        method: Method,
        path: &'static str,
        mut params: Vec<(&'static str, String)>,
    ) -> Result<Response, BackendError> {
        self.check(&method, path)?;
        let cookie = self.token.as_ref().map(|t| t.expose().to_string());
        if let (Some(t), Method::Get) = (&self.token, &method) {
            params.push(("Gambit", t.expose().to_string()));
        }
        let req = Request {
            method: method.clone(),
            path,
            params,
            cookie,
            timeout: self.limits.request_timeout,
        };
        let t0 = Instant::now();
        // Hard bound in case the transport ignores its timeout.
        let res = match tokio::time::timeout(
            self.limits.request_timeout + Duration::from_millis(500),
            self.transport.send(&req),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(TransportError::Timeout),
        };
        let ms = t0.elapsed().as_millis() as u64;
        let m = if method == Method::Get { "GET" } else { "POST" };
        match res {
            Ok(r) => {
                debug!(method = m, path, status = r.status, ms, "switch request");
                self.log.push(RequestLog {
                    method: m,
                    path,
                    status: Some(r.status),
                    error: None,
                    ms,
                });
                Ok(r)
            }
            Err(e) => {
                self.log.push(RequestLog {
                    method: m,
                    path,
                    status: None,
                    error: Some(e.to_string()),
                    ms,
                });
                Err(match e {
                    TransportError::Timeout | TransportError::Connect(_) => {
                        BackendError::Unreachable(e.to_string())
                    }
                    other => BackendError::Parse(other.to_string()),
                })
            }
        }
    }

    async fn get_ok(&mut self, path: &'static str) -> Result<String, BackendError> {
        let r = self.send(Method::Get, path, Vec::new()).await?;
        if r.status != 200 {
            return Err(BackendError::Parse(format!("{path}: HTTP {}", r.status)));
        }
        Ok(r.body)
    }

    /// GET the login page and return `(rand, model from title)`.
    pub async fn login_page(&mut self) -> Result<(String, Option<String>), BackendError> {
        let body = self.get_ok(PATH_LOGIN_PAGE).await?;
        parse::login_page(&body).map_err(|e| BackendError::Parse(e.to_string()))
    }

    /// POST the login form. On success the session token is kept in memory only.
    pub async fn login(&mut self, password: &SecretString, rand: &str) -> Result<(), BackendError> {
        let hash = SecretString::new(merge_hash(password.expose(), rand));
        self.login_sent = true;
        let r = self
            .send(
                Method::Post,
                PATH_LOGIN,
                vec![("LoginPassword", hash.expose().to_string())],
            )
            .await?;
        if r.status != 200 {
            return Err(BackendError::LoginRefused);
        }
        match parse::session_token(&r.body) {
            Ok(t) => {
                self.token = Some(SecretString::new(t));
                Ok(())
            }
            Err(_) => Err(BackendError::LoginRefused),
        }
    }

    pub async fn port_settings(&mut self) -> Result<String, BackendError> {
        self.get_ok(PATH_PORT_SETTINGS).await
    }

    pub async fn interface_stats(&mut self) -> Result<String, BackendError> {
        self.get_ok(PATH_INTERFACE_STATS).await
    }

    /// Log out (if logged in) and close the session. Consumes `self`: nothing
    /// can be sent after this, in particular never the old token.
    pub async fn finish(mut self) -> SessionReport {
        let mut logout = LogoutReport::default();
        if self.token.is_some() {
            logout.attempted = true;
            match self.send(Method::Get, PATH_LOGOUT, Vec::new()).await {
                Ok(r) => {
                    logout.http_status = Some(r.status);
                    logout.redirected_to_login = r.status == 200 && parse::is_login_page(&r.body);
                }
                Err(e) => logout.error = Some(e.to_string()),
            }
        } else if self.login_sent {
            // Login POST sent but no token: nothing we can log out with.
            debug!("login did not return a session token; no logout possible");
        }
        self.token = None;
        self.finished = true;
        SessionReport {
            requests: std::mem::take(&mut self.log),
            posts: self.posts,
            logout,
            elapsed_ms: self.started.elapsed().as_millis() as u64,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        if self.finished {
            return;
        }
        // Dropped mid-read (cancelled task): still close the session.
        warn!("session dropped without logout: spawning logout");
        let transport = self.transport.clone();
        let timeout = self.limits.request_timeout;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let req = Request {
                    method: Method::Get,
                    path: PATH_LOGOUT,
                    params: vec![("Gambit", token.expose().to_string())],
                    cookie: Some(token.expose().to_string()),
                    timeout,
                };
                let _ = tokio::time::timeout(timeout, transport.send(&req)).await;
            });
        }
    }
}

#[cfg(test)]
mod guard_tests {
    //! Direct tests of the guards in `Session::check`: each refused request
    //! must never reach the transport.

    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::transport::FixtureTransport;

    const FX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/gs810emx");

    /// Serves the fixtures and records every request that reached it.
    struct Recorder {
        fixtures: FixtureTransport,
        seen: Mutex<Vec<(Method, &'static str)>>,
    }

    #[async_trait]
    impl Transport for Recorder {
        async fn send(&self, req: &Request) -> Result<Response, TransportError> {
            self.seen
                .lock()
                .unwrap()
                .push((req.method.clone(), req.path));
            self.fixtures.send(req).await
        }
    }

    fn session() -> (Arc<Recorder>, Session) {
        let t = Arc::new(Recorder {
            fixtures: FixtureTransport::new(FX),
            seen: Mutex::new(Vec::new()),
        });
        let s = Session::new(t.clone(), Limits::default());
        (t, s)
    }

    fn seen(t: &Recorder) -> Vec<(Method, &'static str)> {
        t.seen.lock().unwrap().clone()
    }

    fn pw() -> SecretString {
        SecretString::new("fixture".into())
    }

    #[tokio::test]
    async fn second_post_is_refused_before_the_network() {
        let (t, mut s) = session();
        let (rand, _) = s.login_page().await.unwrap();
        s.login(&pw(), &rand).await.unwrap();
        let err = s.login(&pw(), &rand).await.unwrap_err();
        assert!(matches!(err, BackendError::Guard(ref m) if m.contains("second POST")));
        let posts = seen(&t)
            .into_iter()
            .filter(|(m, _)| *m == Method::Post)
            .count();
        assert_eq!(posts, 1);
        assert_eq!(s.posts, 1);
        s.finish().await;
    }

    #[tokio::test]
    async fn path_outside_the_allow_list_is_refused() {
        let (t, mut s) = session();
        let err = s
            .send(Method::Get, "/iss/specific/reboot.html", Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Guard(ref m) if m.contains("not allow-listed")));
        // An allow-listed path with the wrong method is refused too.
        assert!(matches!(
            s.send(Method::Post, PATH_PORT_SETTINGS, Vec::new()).await,
            Err(BackendError::Guard(_))
        ));
        assert!(matches!(
            s.send(Method::Get, PATH_LOGIN, Vec::new()).await,
            Err(BackendError::Guard(_))
        ));
        assert!(seen(&t).is_empty());
        // The allow-list is checked first: the refused POST was not counted.
        assert_eq!(s.posts, 0);
        s.finish().await;
    }

    #[tokio::test]
    async fn closed_session_refuses_every_request() {
        let (t, mut s) = session();
        // `finish` consumes the session; this flag is the second line of
        // defence for any future code path that keeps a closed session around.
        s.finished = true;
        assert!(matches!(
            s.port_settings().await,
            Err(BackendError::Guard(ref m)) if m.contains("closed")
        ));
        assert!(matches!(
            s.send(Method::Get, PATH_LOGOUT, Vec::new()).await,
            Err(BackendError::Guard(_))
        ));
        assert!(matches!(
            s.login(&pw(), "0").await,
            Err(BackendError::Guard(_))
        ));
        assert!(seen(&t).is_empty());
    }
}
