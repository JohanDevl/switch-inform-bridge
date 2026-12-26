//! A fake EMx switch: a small HTTP server with state, behaving like the real
//! web UI where it matters for port control:
//!
//! * one web session at a time, opened by a login with the right hash;
//! * a token used after its logout is counted (the real switch may reboot);
//! * the port form is answered with the port page, as on a GS810EMX, or with
//!   `SUCCESS`, as documented on a GS110EMX ([`WriteReply`]);
//! * `PORT_NO` is a list of ports **each followed by a semicolon**. A bare
//!   number gets the same reply and changes nothing;
//! * the form's flow control and label are applied too: a wrong or missing
//!   value overwrites the port's setting;
//! * page rows are not closed (`</tr>`), labels are HTML-escaped.
//!
//! The form handling follows `python-netgear-switch-library` (Apache-2.0),
//! which documented it on a GS110EMX. No code is copied.
//!
//! Used by the integration tests and by the `fake_switch` example (lab).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use switch_inform_netgear_plus::crypt::merge_hash;

pub const PASSWORD: &str = "fixture";
const RAND: &str = "1234567890";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(dead_code)] // the example only uses the default
pub enum WriteFault {
    #[default]
    None,
    /// Usual reply, nothing applied. A replied page shows the requested state
    /// all the same.
    Ignored,
    /// Applied, but the reply comes after the client's timeout.
    AppliedThenHangs,
    /// Not applied, and no reply in time either.
    Hangs,
    /// HTTP 500, nothing applied.
    Error500,
    /// The session is lost: the login page comes back, nothing applied.
    SessionLost,
    /// Applied, and the next port's label is overwritten.
    SideEffect,
    /// Whatever is asked, the port ends up with a forced speed.
    ForcedSpeed,
    /// Applied, then the page cannot be read back.
    ReadBackFails,
}

/// What the port form is answered with.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(dead_code)] // the example only uses the default
pub enum WriteReply {
    /// The port page.
    #[default]
    Page,
    Success,
    /// A page of several lines that is neither, with the token in a form field
    /// and in its text.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    pub mode: String,
    pub flow: String,
    pub label: String,
    pub cabled: bool,
}

/// Where the port page shows the labels.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(dead_code)]
pub enum Labels {
    /// As text, in their own cell.
    #[default]
    Text,
    /// In a text field of that cell.
    Field,
    /// After the port number, their own cell being empty.
    NumberCell,
}

#[derive(Default)]
pub struct State {
    pub ports: Vec<Port>,
    pub fault: WriteFault,
    pub reply: WriteReply,
    pub labels: Labels,
    token: Option<String>,
    logins: u32,
    /// `METHOD path`, in order.
    pub requests: Vec<String>,
    /// Raw bodies of the port forms received.
    pub writes: Vec<String>,
    /// Requests carrying a token that is not the current one.
    pub stale_tokens: u32,
    /// Logins attempted while a session was open.
    pub login_conflicts: u32,
    rx: u64,
}

#[allow(dead_code)] // not all used by the example
impl State {
    pub fn session_open(&self) -> bool {
        self.token.is_some()
    }
    pub fn port(&mut self, n: usize) -> &mut Port {
        &mut self.ports[n - 1]
    }
    pub fn enabled(&self, n: usize) -> bool {
        self.ports[n - 1].mode != "6"
    }
    fn port_page(&self, ports: &[Port]) -> String {
        port_settings(ports, self.labels, self.token.as_deref().unwrap_or(""))
    }
    fn write_reply(&self, ports: &[Port]) -> String {
        match self.reply {
            WriteReply::Page => self.port_page(ports),
            WriteReply::Success => "SUCCESS".into(),
            WriteReply::Other => {
                let token = self.token.as_deref().unwrap_or("");
                // The visible token crosses the 80th character.
                format!(
                    "<html>\n<body>\n<input type=\"hidden\" name=\"Gambit\" value=\"{token}\">\n\
                     <h1>Busy</h1>\n<p>The settings page is not available now, reopen it with\n\
                     session {token} later</p>\n</body></html>"
                )
            }
        }
    }
}

#[derive(Clone)]
pub struct FakeSwitch {
    pub addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl FakeSwitch {
    /// Serve on `bind` from a background thread. Ports 1 to 5 are cabled.
    pub fn start(bind: &str) -> std::io::Result<Self> {
        let listener = TcpListener::bind(bind)?;
        let ports = (1..=10)
            .map(|n| Port {
                mode: "1".into(),
                flow: if n % 2 == 0 { "4" } else { "1" }.into(),
                label: match n {
                    1 => "uplink".into(),
                    5 => "Desk & lamp (A)".into(),
                    _ => String::new(),
                },
                cabled: n <= 5,
            })
            .collect();
        let sw = Self {
            addr: listener.local_addr()?,
            state: Arc::new(Mutex::new(State {
                ports,
                ..State::default()
            })),
        };
        let me = sw.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming().flatten() {
                let me = me.clone();
                std::thread::spawn(move || {
                    let _ = me.serve(sock);
                });
            }
        });
        Ok(sw)
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn serve(&self, mut sock: TcpStream) -> std::io::Result<()> {
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let (head, body) = loop {
            let n = sock.read(&mut tmp)?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&tmp[..n]);
            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let len: usize = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                let body = String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
                break (head, body);
            }
        };
        let mut first = head.lines().next().unwrap_or("").split(' ');
        let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let params = parse_form(if method == "POST" { &body } else { query });
        let (status, page, delay) = self.answer(method, path, &params, &body);
        if let Some(d) = delay {
            std::thread::sleep(d);
        }
        write!(
            sock,
            "HTTP/1.0 {status} X\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{page}",
            page.len()
        )
    }

    fn answer(
        &self,
        method: &str,
        path: &str,
        params: &HashMap<String, String>,
        body: &str,
    ) -> (u16, String, Option<Duration>) {
        let mut s = self.state();
        s.requests.push(format!("{method} {path}"));
        match (method, path) {
            ("GET", "/") => return (200, login_page(), None),
            ("POST", "/homepage.html") => {
                if s.token.is_some() {
                    s.login_conflicts += 1;
                    return (200, login_page(), None);
                }
                if params.get("LoginPassword") != Some(&merge_hash(PASSWORD, RAND)) {
                    return (200, login_page(), None);
                }
                s.logins += 1;
                let token = format!("faketoken{:08}", s.logins);
                s.token = Some(token.clone());
                return (
                    200,
                    format!("<html><form><input type=\"hidden\" name=\"Gambit\" value=\"{token}\"></form></html>"),
                    None,
                );
            }
            _ => {}
        }
        let sent = params.get("Gambit");
        if sent.is_none() || sent != s.token.as_ref() {
            if sent.is_some() {
                s.stale_tokens += 1;
            }
            return (200, login_page(), None);
        }
        match (method, path) {
            ("GET", "/iss/specific/port_settings.html") => {
                if s.fault == WriteFault::ReadBackFails && !s.writes.is_empty() {
                    return (500, String::new(), None);
                }
                (200, s.port_page(&s.ports), None)
            }
            ("POST", "/iss/specific/port_settings.html") => {
                s.writes.push(body.to_string());
                let slow = Some(Duration::from_millis(1500));
                let mut asked = s.ports.clone();
                apply(&mut asked, params);
                let reply = s.write_reply(&asked);
                match s.fault {
                    WriteFault::Ignored => return (200, reply, None),
                    WriteFault::Hangs => return (200, reply, slow),
                    WriteFault::Error500 => return (500, String::new(), None),
                    WriteFault::SessionLost => {
                        s.token = None;
                        return (200, login_page(), None);
                    }
                    _ => {}
                }
                apply(&mut s.ports, params);
                if s.fault == WriteFault::SideEffect {
                    s.ports[5].label = "oops".into();
                }
                if s.fault == WriteFault::ForcedSpeed {
                    s.ports[4].mode = "5".into();
                }
                let delay = slow.filter(|_| s.fault == WriteFault::AppliedThenHangs);
                (200, reply, delay)
            }
            ("GET", "/iss/specific/interface_stats.html") => {
                s.rx += 1_000_000;
                (200, interface_stats(s.rx), None)
            }
            ("GET", "/iss/specific/logout.html") => {
                s.token = None;
                (200, login_page(), None)
            }
            _ => (404, String::new(), None),
        }
    }
}

fn apply(ports: &mut [Port], params: &HashMap<String, String>) {
    let get = |k: &str| params.get(k).cloned().unwrap_or_default();
    if get("ACTION") != "apply" {
        return;
    }
    let list = get("PORT_NO");
    // What follows the last semicolon is not a selected port.
    let selected = list.rsplit_once(';').map_or("", |(ports, _)| ports);
    for n in selected.split(';').filter_map(|n| n.parse::<usize>().ok()) {
        let Some(p) = n.checked_sub(1).and_then(|i| ports.get_mut(i)) else {
            continue;
        };
        match get("PORT_CTRL_MODE").as_str() {
            "1" => p.mode = "1".into(),
            "3" => p.mode = "6".into(),
            _ => {}
        }
        p.flow = get("FLOW_CONTROL_MODE");
        p.label = get("PORT_DESCRIPTION");
    }
}

/// Form decoding of a small web server: `%XX` only, `+` is a plus sign.
fn parse_form(s: &str) -> HashMap<String, String> {
    let decode = |v: &str| {
        let b = v.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            let hex = (b[i] == b'%')
                .then(|| v.get(i + 1..i + 3))
                .flatten()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            match hex {
                Some(c) => {
                    out.push(c);
                    i += 3;
                }
                None => {
                    out.push(b[i]);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    s.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

fn login_page() -> String {
    format!(
        "<html><head><title>NETGEAR GS810EMX</title></head><body>\
         <form><input type=\"hidden\" id=\"rand\" value=\"{RAND}\"></form></body></html>"
    )
}

fn escape(s: &str) -> String {
    s.replace('&', "&#38;")
        .replace('(', "&#40;")
        .replace(')', "&#41;")
        .replace('<', "&#60;")
        .replace('>', "&#62;")
}

fn port_settings(ports: &[Port], labels: Labels, token: &str) -> String {
    let mut out = format!(
        "<!DOCTYPE HTML>\n<html>\n<head>\n<title>Port Status</title>\n</head>\n<body><form>\
         <input type=\"hidden\" name=\"Gambit\" value=\"{token}\">\
         <input type=\"hidden\" name=\"PORT_NO\" value=\"\">\
         <input type=\"hidden\" name=\"PHYSICAL_MODE\" value=\"\"></form><table>\n",
    );
    for (i, p) in ports.iter().enumerate() {
        let n = i + 1;
        let up = p.cabled && p.mode != "6";
        let mode = match p.mode.as_str() {
            "1" => "Auto",
            "5" => "100M Full",
            "6" => "Disable",
            _ => "?",
        };
        let speed = match (up, n) {
            (false, _) => "No Speed",
            (true, 1 | 2) => "10G Full",
            _ => "1000M Full",
        };
        let label = escape(&p.label);
        let (number, label) = match labels {
            Labels::Text => (n.to_string(), label),
            Labels::Field => (
                n.to_string(),
                format!("<input type=\"text\" value=\"{label}\">"),
            ),
            Labels::NumberCell => (format!("{n}<br>{label}"), String::new()),
        };
        out.push_str(&format!(
            "<tr class=\"portID\">\n<td><input type=\"checkbox\" name=\"checkbox\" value=\"checked\"></td>\n\
             <td sel=\"text\">{number}\n<input type=\"hidden\" name=\"PORT_NO\" value=\"{n}\" ></td>\n\
             <td sel=\"input\">{}</td>\n<td sel=\"plain\">{}</td>\n\
             <td id=\"an\" sel=\"select\">{mode}\n<input type=\"hidden\" name=\"PHYSICAL_MODE\" value=\"{}\" ></td>\n\
             <td sel=\"plain\">{speed}</td>\n\
             <td id=\"fc\" sel=\"select\">{}\n<input type=\"hidden\" name=\"FLOW_CONTROL_MODE\" value=\"{}\" ></td>\n\
             <td sel=\"plain\">9198</td>\n",
            label,
            if up { "Up" } else { "Down" },
            p.mode,
            if p.flow == "4" { "Enable" } else { "Disable" },
            p.flow,
        ));
    }
    out + "</table></body></html>"
}

fn interface_stats(rx: u64) -> String {
    let rows: String = (1..=10)
        .map(|n| {
            format!(
                "<tr><td>{n}</td><td>{rx}</td><td>{}</td><td>0</td>\n",
                rx / 2
            )
        })
        .collect();
    format!("<html><body><table>{rows}</table></body></html>")
}
