//! HTTP transports. Every request goes through [`crate::guard::Guard`]; the
//! transports themselves only know how to perform a GET or a form POST.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

/// Maximum body size we accept from the switch.
pub const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// A request already validated by the guard.
#[derive(Clone)]
pub struct Request {
    pub method: Method,
    pub path: &'static str,
    /// Query string pairs (GET) or form fields (POST).
    pub params: Vec<(&'static str, String)>,
    /// `gambitCookie` value, if logged in.
    pub cookie: Option<String>,
    pub timeout: Duration,
}

impl std::fmt::Debug for Request {
    // Params and cookie can hold the password hash or the session token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum TransportError {
    #[error("timeout")]
    Timeout,
    #[error("connection error: {0}")]
    Connect(String),
    #[error("response too large")]
    TooLarge,
    #[error("{0}")]
    Other(String),
}

#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, req: &Request) -> Result<Response, TransportError>;
}

/// Real HTTP transport (plain HTTP, the EMx web UI has no TLS). Redirects are
/// never followed: a redirect is returned as-is to the caller.
pub struct HttpTransport {
    base: String,
    client: reqwest::Client,
}

impl HttpTransport {
    pub fn new(host: &str) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0) // one TCP connection per request, nothing kept open
            .user_agent("Mozilla/5.0 (switch-inform-bridge; read-only)")
            .build()
            .map_err(|e| TransportError::Other(e.to_string()))?;
        Ok(Self {
            base: format!("http://{host}"),
            client,
        })
    }
}

#[async_trait]
impl Transport for HttpTransport {
    async fn send(&self, req: &Request) -> Result<Response, TransportError> {
        let url = format!("{}{}", self.base, req.path);
        let mut rb = match req.method {
            Method::Get => self.client.get(&url).query(&req.params),
            Method::Post => self.client.post(&url).form(&req.params),
        };
        if let Some(c) = &req.cookie {
            rb = rb.header(reqwest::header::COOKIE, format!("gambitCookie={c}"));
        }
        let resp = rb.timeout(req.timeout).send().await.map_err(map_err)?;
        let status = resp.status().as_u16();
        if status != 200 {
            // Do not read error bodies (some firmwares are slow to send them).
            return Ok(Response {
                status,
                body: String::new(),
            });
        }
        if resp.content_length().is_some_and(|l| l as usize > MAX_BODY) {
            return Err(TransportError::TooLarge);
        }
        let bytes = resp.bytes().await.map_err(map_err)?;
        if bytes.len() > MAX_BODY {
            return Err(TransportError::TooLarge);
        }
        Ok(Response {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

fn map_err(e: reqwest::Error) -> TransportError {
    // `without_url` drops the URL, which may contain the session token in its query.
    let e = e.without_url();
    if e.is_timeout() {
        TransportError::Timeout
    } else if e.is_connect() {
        TransportError::Connect(e.to_string())
    } else {
        TransportError::Other(e.to_string())
    }
}

/// Offline transport serving captured, anonymised pages from a directory.
/// Used for tests and for lab runs without touching a real switch.
///
/// File names: `login.html` (GET /), `homepage.html` (POST /homepage.html),
/// `port_settings.html`, `interface_stats.html`, `logout.html`.
pub struct FixtureTransport {
    dir: PathBuf,
    log: Mutex<Vec<(Method, &'static str)>>,
}

impl FixtureTransport {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            log: Mutex::new(Vec::new()),
        }
    }
    /// Requests served so far.
    pub fn requests(&self) -> Vec<(Method, &'static str)> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

#[async_trait]
impl Transport for FixtureTransport {
    async fn send(&self, req: &Request) -> Result<Response, TransportError> {
        if let Ok(mut l) = self.log.lock() {
            l.push((req.method.clone(), req.path));
        }
        let file = match req.path {
            "/" => "login.html",
            p => p.rsplit('/').next().unwrap_or(p),
        };
        match tokio::fs::read_to_string(self.dir.join(file)).await {
            Ok(body) => Ok(Response { status: 200, body }),
            Err(_) => Ok(Response {
                status: 404,
                body: String::new(),
            }),
        }
    }
}
