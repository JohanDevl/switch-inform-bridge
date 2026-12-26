//! One guarded web session with an EMx switch.
//!
//! Safety rules enforced here (they come from a production incident where
//! replaying a stale session token froze and rebooted a GS810EMX):
//!
//! * **allow-list**: only the five `(method, path)` pairs below can be sent;
//!   paths are `&'static str` constants, so no caller can build another URL;
//! * **one POST** per session (the login) - never a second login;
//! * **port write, opt-in**: a session opened with [`Session::for_port_write`]
//!   may send one more POST, the port form, once, after the login, with a
//!   content that is checked field by field ([`PortWrite::check`]);
//! * **deadline**: after it, every request except the logout is refused, and a
//!   write is only sent if there is time left to read the result back;
//! * **logout always**: [`Session::finish`] consumes the session, so no request
//!   can follow the logout (no token replay); if a session is dropped without
//!   `finish` (task cancelled), `Drop` spawns the logout. Only exception: a
//!   session that the switch itself closed (it answers with its login page)
//!   has nothing left to log out, and its token must not be sent again.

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

/// The complete allow-list of a read session.
pub const ALLOWED: [(Method, &str); 5] = [
    (Method::Get, PATH_LOGIN_PAGE),
    (Method::Post, PATH_LOGIN),
    (Method::Get, PATH_PORT_SETTINGS),
    (Method::Get, PATH_INTERFACE_STATS),
    (Method::Get, PATH_LOGOUT),
];

/// The only request a port write session may send on top of [`ALLOWED`].
pub const ALLOWED_PORT_WRITE: (Method, &str) = (Method::Post, PATH_PORT_SETTINGS);

/// Longest port label the switch's page accepts.
pub const MAX_LABEL: usize = 20;

/// Enable or disable one port.
///
/// The page has no on/off control: a port is disabled through its "Speed"
/// setting. Its script always sends the port's label and flow control along,
/// so both are echoed from the port's current row, never guessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortWrite {
    pub port: u16,
    pub enabled: bool,
    pub flow_control: String,
    pub label: String,
}

impl PortWrite {
    /// Prepare the write from the port's current settings. Fails when the form
    /// could not be sent back without changing something else.
    pub fn from_settings(
        port: u16,
        enabled: bool,
        s: &parse::PortSettings,
    ) -> Result<Self, String> {
        match s.enabled() {
            None => {
                return Err(format!(
                    "cannot read the administrative state (PHYSICAL_MODE {:?}, text {:?})",
                    s.physical_mode, s.physical_mode_text
                ))
            }
            Some(true) if s.physical_mode.as_deref() != Some(parse::PHYSICAL_MODE_AUTO) => {
                return Err(format!(
                    "the port has a forced speed ({}), which disabling and enabling it would lose; set it to Auto on the switch first",
                    s.physical_mode_text
                ))
            }
            Some(_) => {}
        }
        let w = Self {
            port,
            enabled,
            flow_control: s
                .flow_control
                .clone()
                .ok_or("the page gives no FLOW_CONTROL_MODE value for this port")?,
            label: s.label.clone(),
        };
        if !matches!(w.flow_control.as_str(), "1" | "4") {
            return Err(format!(
                "unknown FLOW_CONTROL_MODE value {:?}",
                w.flow_control
            ));
        }
        if let Some(doubt) = &s.label_doubt {
            return Err(format!(
                "the port label cannot be read reliably, writing could erase it: {doubt}"
            ));
        }
        if s.number_cell != port.to_string() {
            return Err(format!(
                "the port number cell shows {:?} instead of {port}: if that is a label, writing could erase it",
                s.number_cell
            ));
        }
        if !label_ok(&w.label) {
            return Err(format!(
                "the port label {:?} cannot be sent back safely (plain ASCII, {MAX_LABEL} characters at most)",
                w.label
            ));
        }
        Ok(w)
    }

    /// Form fields in the page's order. The session token is added by
    /// [`Session::send`].
    fn form(&self) -> Vec<(&'static str, String)> {
        vec![
            // The page sends a list of ports, each FOLLOWED by a semicolon. A
            // bare number is answered the same way and applies nothing.
            ("PORT_NO", format!("{};", self.port)),
            ("PORT_DESCRIPTION", self.label.clone()),
            (
                "PORT_CTRL_MODE",
                if self.enabled { "1" } else { "3" }.into(),
            ),
            ("PORT_CTRL_DUPLEX", "0".into()),
            ("PORT_CTRL_SPEED", "0".into()),
            ("FLOW_CONTROL_MODE", self.flow_control.clone()),
            ("ACTION", "apply".into()),
        ]
    }

    /// Guard on the content of the form, independent from [`PortWrite::form`]:
    /// these fields only, in this order, for the port and state the session was
    /// opened for.
    fn check(
        port: u16,
        enabled: bool,
        params: &[(&'static str, String)],
    ) -> Result<(), &'static str> {
        const FIELDS: [&str; 7] = [
            "PORT_NO",
            "PORT_DESCRIPTION",
            "PORT_CTRL_MODE",
            "PORT_CTRL_DUPLEX",
            "PORT_CTRL_SPEED",
            "FLOW_CONTROL_MODE",
            "ACTION",
        ];
        if !params.iter().map(|(k, _)| *k).eq(FIELDS) {
            return Err("unexpected form fields");
        }
        let v = |i: usize| params[i].1.as_str();
        if v(0).strip_suffix(';') != Some(port.to_string().as_str()) {
            return Err("PORT_NO is not the port of this session");
        }
        if !label_ok(v(1)) {
            return Err("invalid PORT_DESCRIPTION");
        }
        if v(2) != if enabled { "1" } else { "3" } {
            return Err("PORT_CTRL_MODE is not the state of this session");
        }
        if v(3) != "0" || v(4) != "0" || v(6) != "apply" {
            return Err("unexpected form value");
        }
        if !matches!(v(5), "1" | "4") {
            return Err("unknown FLOW_CONTROL_MODE");
        }
        Ok(())
    }
}

fn label_ok(label: &str) -> bool {
    label.len() <= MAX_LABEL && label.bytes().all(|b| (0x20..0x7f).contains(&b))
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub request_timeout: Duration,
    pub deadline: Duration,
}

impl Limits {
    /// Limits of a port write session: it sends one request more than a read,
    /// so its deadline is one request timeout longer (12 s by default).
    pub fn for_port_write(self) -> Self {
        Self {
            deadline: self.deadline + self.request_timeout,
            ..self
        }
    }

    /// Longest time one request can take (see [`Session::send`]).
    fn hard_timeout(&self) -> Duration {
        self.request_timeout + Duration::from_millis(500)
    }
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
    /// Port and state this session may write, if any.
    write_target: Option<(u16, bool)>,
    /// The port form was handed to the transport: it may have been applied.
    write_sent: bool,
}

impl Session {
    /// A read-only session.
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
            write_target: None,
            write_sent: false,
        }
    }

    /// A session that may also send the port form once, for this port and this
    /// state only.
    pub fn for_port_write(
        transport: Arc<dyn Transport>,
        limits: Limits,
        port: u16,
        enabled: bool,
    ) -> Self {
        let mut s = Self::new(transport, limits);
        s.write_target = Some((port, enabled));
        s
    }

    pub fn write_sent(&self) -> bool {
        self.write_sent
    }

    /// Guard of the port form. Marks it as sent when it passes.
    fn check_port_write(&mut self, params: &[(&'static str, String)]) -> Result<(), BackendError> {
        let refuse = |m: &str| Err(BackendError::Guard(format!("port write refused: {m}")));
        let Some((port, enabled)) = self.write_target else {
            return refuse("read-only session");
        };
        if self.write_sent {
            return refuse("already sent in this session");
        }
        if self.token.is_none() {
            return refuse("not logged in");
        }
        if let Err(m) = PortWrite::check(port, enabled, params) {
            return refuse(m);
        }
        // Keep enough time to read the result back.
        if self.started.elapsed() + self.limits.hard_timeout() > self.limits.deadline {
            return Err(BackendError::Deadline);
        }
        self.write_sent = true;
        self.posts += 1;
        Ok(())
    }

    fn check(
        &mut self,
        method: &Method,
        path: &'static str,
        params: &[(&'static str, String)],
    ) -> Result<(), BackendError> {
        if self.finished {
            return Err(BackendError::Guard("session already closed".into()));
        }
        if self.write_target.is_some()
            && (method, path) == (&ALLOWED_PORT_WRITE.0, ALLOWED_PORT_WRITE.1)
        {
            return self.check_port_write(params);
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
        self.check(&method, path, &params)?;
        let cookie = self.token.as_ref().map(|t| t.expose().to_string());
        if let Some(t) = &self.token {
            let gambit = ("Gambit", t.expose().to_string());
            match method {
                Method::Get => params.push(gambit),
                // First field of the page's form.
                Method::Post => params.insert(0, gambit),
            }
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
        let res = match tokio::time::timeout(self.limits.hard_timeout(), self.transport.send(&req))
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
        let body = self.get_ok(PATH_PORT_SETTINGS).await?;
        self.still_open(body)
    }

    pub async fn interface_stats(&mut self) -> Result<String, BackendError> {
        let body = self.get_ok(PATH_INTERFACE_STATS).await?;
        self.still_open(body)
    }

    /// POST the port form, once. Returns the body of the reply, which proves
    /// nothing: read the page back. Any error after [`Session::write_sent`]
    /// became true means that the result is unknown.
    pub async fn write_port(&mut self, w: &PortWrite) -> Result<String, BackendError> {
        let r = self
            .send(ALLOWED_PORT_WRITE.0, ALLOWED_PORT_WRITE.1, w.form())
            .await?;
        if r.status != 200 {
            return Err(BackendError::Parse(format!(
                "port write: HTTP {}",
                r.status
            )));
        }
        self.still_open(r.body)
    }

    /// Start of a reply for the log: one line, without markup (form fields
    /// carry the session token) and with the token masked.
    pub fn excerpt(&self, body: &str) -> String {
        let mut text = parse::page_text(body);
        if let Some(t) = &self.token {
            text = text.replace(t.expose(), "[token]");
        }
        text.chars().take(80).collect()
    }

    /// After the login, the login page as an answer means that the switch
    /// already closed the session. Its token is dropped at once: sending it
    /// again, even to log out, would be the replay that can freeze the switch.
    fn still_open(&mut self, body: String) -> Result<String, BackendError> {
        if parse::is_login_page(&body) {
            self.token = None;
            return Err(BackendError::Parse(
                "the switch closed the session (login page received)".into(),
            ));
        }
        Ok(body)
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

    async fn write_session(port: u16, enabled: bool) -> (Arc<Recorder>, Session) {
        let (t, _) = session();
        let mut s = Session::for_port_write(t.clone(), Limits::default(), port, enabled);
        let (rand, _) = s.login_page().await.unwrap();
        s.login(&pw(), &rand).await.unwrap();
        (t, s)
    }

    fn write(port: u16, enabled: bool) -> PortWrite {
        PortWrite {
            port,
            enabled,
            flow_control: "4".into(),
            label: "desk".into(),
        }
    }

    fn port_forms(t: &Recorder) -> usize {
        seen(t)
            .iter()
            .filter(|r| **r == (Method::Post, PATH_PORT_SETTINGS))
            .count()
    }

    #[tokio::test]
    async fn a_read_only_session_cannot_send_the_port_form() {
        let (t, mut s) = session();
        let (rand, _) = s.login_page().await.unwrap();
        s.login(&pw(), &rand).await.unwrap();
        assert!(matches!(
            s.write_port(&write(5, false)).await,
            Err(BackendError::Guard(ref m)) if m.contains("not allow-listed")
        ));
        assert_eq!(port_forms(&t), 0);
        assert!(!s.write_sent());
        s.finish().await;
    }

    #[tokio::test]
    async fn the_port_form_is_sent_once_and_only_after_the_login() {
        let (t, _) = session();
        let mut s = Session::for_port_write(t.clone(), Limits::default(), 5, false);
        assert!(matches!(
            s.write_port(&write(5, false)).await,
            Err(BackendError::Guard(ref m)) if m.contains("not logged in")
        ));
        let (t, mut s) = write_session(5, false).await;
        s.write_port(&write(5, false)).await.unwrap();
        assert!(s.write_sent());
        assert!(matches!(
            s.write_port(&write(5, false)).await,
            Err(BackendError::Guard(ref m)) if m.contains("already sent")
        ));
        // Nor a second login.
        assert!(s.login(&pw(), "0").await.is_err());
        assert_eq!(port_forms(&t), 1);
        assert_eq!(s.finish().await.posts, 2);
    }

    #[tokio::test]
    async fn the_content_of_the_port_form_is_checked() {
        let good = write(5, false).form();
        let with = |i: usize, v: &str| {
            let mut f = good.clone();
            f[i].1 = v.to_string();
            f
        };
        let mut extra = good.clone();
        extra.push(("REBOOT", "1".into()));
        let mut twice = good.clone();
        twice.push(good[0].clone());
        let bad = [
            write(6, false).form(), // another port
            write(5, true).form(),  // another state
            with(0, "5"),
            with(0, "5;6;"),
            with(0, "05;"),
            with(0, ""),
            with(1, "a label longer than 20"),
            with(1, "line\nbreak"),
            with(2, "2"),
            with(3, "1"),
            with(4, "3"),
            with(5, ""),
            with(5, "2"),
            with(6, "reset"),
            good[..6].to_vec(),
            Vec::new(),
            extra,
            twice,
        ];
        let (t, mut s) = write_session(5, false).await;
        for form in bad {
            let err = s
                .send(Method::Post, PATH_PORT_SETTINGS, form.clone())
                .await
                .err();
            assert!(
                matches!(err, Some(BackendError::Guard(_))),
                "{form:?}: {err:?}"
            );
        }
        assert_eq!(port_forms(&t), 0);
        assert!(!s.write_sent());
        // Other pages stay out of reach.
        assert!(s
            .send(Method::Post, PATH_INTERFACE_STATS, good.clone())
            .await
            .is_err());
        s.send(Method::Post, PATH_PORT_SETTINGS, good)
            .await
            .unwrap();
        assert_eq!(port_forms(&t), 1);
        s.finish().await;
    }

    #[tokio::test(start_paused = true)]
    async fn no_write_without_time_to_read_it_back() {
        let limits = Limits::default().for_port_write();
        assert_eq!(limits.deadline, Duration::from_secs(12));
        let (t, _) = session();
        let mut s = Session::for_port_write(t.clone(), limits, 5, false);
        let (rand, _) = s.login_page().await.unwrap();
        s.login(&pw(), &rand).await.unwrap();
        tokio::time::advance(Duration::from_secs(8)).await;
        assert!(matches!(
            s.write_port(&write(5, false)).await,
            Err(BackendError::Deadline)
        ));
        assert!(!s.write_sent());
        assert_eq!(port_forms(&t), 0);
        assert!(s.finish().await.logout.attempted);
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
