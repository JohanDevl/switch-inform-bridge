//! Port control against a fake switch, over real HTTP.

#[path = "support/fake_switch.rs"]
mod fake_switch;

use std::sync::Arc;
use std::time::Duration;

use fake_switch::{FakeSwitch, Labels, WriteFault, WriteReply, PASSWORD};
use switch_inform_core::{BackendError, SecretString, SwitchBackend, WriteOutcome, WriteReport};
use switch_inform_netgear_plus::{EmxModel, Limits, NetgearPlusBackend};

const LOGIN: [&str; 2] = ["GET /", "POST /homepage.html"];
const GET_PORTS: &str = "GET /iss/specific/port_settings.html";
const POST_PORTS: &str = "POST /iss/specific/port_settings.html";
const GET_STATS: &str = "GET /iss/specific/interface_stats.html";
const LOGOUT: &str = "GET /iss/specific/logout.html";

/// Log lines of the running test. The subscriber is global but writes to a
/// buffer of the current thread, where `#[tokio::test]` runs everything.
mod logs {
    use std::cell::RefCell;
    use std::io::Write;
    use std::sync::Once;

    thread_local! {
        static BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    struct Buf;

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            BUF.with(|v| v.borrow_mut().extend_from_slice(b));
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub fn start() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_writer(|| Buf)
                .init();
        });
        take();
    }

    /// Lines logged since the last call.
    pub fn take() -> Vec<String> {
        let b = BUF.with(|v| std::mem::take(&mut *v.borrow_mut()));
        let text = String::from_utf8(b).unwrap();
        text.lines().map(|l| l.trim().to_string()).collect()
    }
}

fn switch() -> FakeSwitch {
    FakeSwitch::start("127.0.0.1:0").unwrap()
}

fn limits() -> Limits {
    Limits {
        // Shorter than the fake's "hangs".
        request_timeout: Duration::from_millis(700),
        deadline: Duration::from_secs(8),
    }
}

fn control(sw: &FakeSwitch, ports: &[u16]) -> NetgearPlusBackend {
    NetgearPlusBackend::http_with_port_control(
        EmxModel::Gs810emx,
        SecretString::new(PASSWORD.into()),
        &sw.addr.to_string(),
        limits(),
        ports.iter().copied().collect(),
    )
    .unwrap()
}

/// Requests since the last call, without the login.
fn requests(sw: &FakeSwitch) -> Vec<String> {
    let all = std::mem::take(&mut sw.state().requests);
    assert_eq!(all[..2], LOGIN);
    all[2..].to_vec()
}

fn admin(r: &WriteReport, port: u16) -> Option<bool> {
    r.observed
        .iter()
        .find(|p| p.index == port)
        .and_then(|p| p.admin_read)
}

/// Whatever happened: session closed, no token replayed, no second session.
fn assert_clean(sw: &FakeSwitch) {
    let s = sw.state();
    assert!(!s.session_open(), "session left open");
    assert_eq!(s.stale_tokens, 0, "token replayed");
    assert_eq!(s.login_conflicts, 0, "two sessions");
}

#[tokio::test]
async fn without_port_control_the_session_is_the_read_only_one() {
    let sw = switch();
    sw.state().port(5).mode = "6".into();
    let b = NetgearPlusBackend::http(
        EmxModel::Gs810emx,
        SecretString::new(PASSWORD.into()),
        &sw.addr.to_string(),
        limits(),
    )
    .unwrap();
    let snap = b.read().await.unwrap();
    assert_eq!(requests(&sw), [GET_PORTS, GET_STATS, LOGOUT]);
    assert_eq!(b.last_report().unwrap().posts, 1);
    // As in 0.1: the administrative state is not reported.
    assert!(snap
        .ports
        .iter()
        .all(|p| p.enabled && p.admin_read.is_none()));
    let json = serde_json::to_string(&snap.ports[4]).unwrap();
    assert!(!json.contains("admin_read"), "{json}");
    // And nothing can be written.
    assert!(!b.write_capabilities().port_enable);
    assert!(matches!(
        b.set_port_enabled(5, true).await,
        Err(BackendError::Unsupported)
    ));
    assert!(sw.state().requests.is_empty());
    assert_clean(&sw);
}

#[tokio::test]
async fn disable_then_enable_a_port_in_one_session_each() {
    for reply in [WriteReply::Page, WriteReply::Success] {
        disable_then_enable(reply).await;
    }
}

async fn disable_then_enable(reply: WriteReply) {
    logs::start();
    let sw = switch();
    sw.state().reply = reply;
    let b = control(&sw, &[5]);
    assert!(b.write_capabilities().port_enable);
    let before = sw.state().ports.clone();

    let r = b.set_port_enabled(5, false).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::Confirmed);
    assert_eq!(admin(&r, 5), Some(false));
    assert_eq!(requests(&sw), [GET_PORTS, POST_PORTS, GET_PORTS, LOGOUT]);
    assert_clean(&sw);
    {
        let mut s = sw.state();
        let body = s.writes.pop().unwrap();
        // The semicolon is there, the label and the flow control are echoed,
        // spaces are not sent as plus signs.
        let (token, form) = body.split_once('&').unwrap();
        assert!(token.starts_with("Gambit=faketoken"), "{body}");
        assert_eq!(
            form,
            "PORT_NO=5%3B&PORT_DESCRIPTION=Desk%20%26%20lamp%20%28A%29&PORT_CTRL_MODE=3\
             &PORT_CTRL_DUPLEX=0&PORT_CTRL_SPEED=0&FLOW_CONTROL_MODE=1&ACTION=apply"
        );
        // Only the state of port 5 changed.
        let mut expected = before.clone();
        expected[4].mode = "6".into();
        assert_eq!(s.ports, expected);
    }
    // The next read reports it.
    let snap = b.read().await.unwrap();
    assert_eq!(snap.ports[4].admin_read, Some(false));
    assert!(!snap.ports[4].enabled && !snap.ports[4].up);
    assert!(snap.ports[3].enabled);
    requests(&sw);

    let r = b.set_port_enabled(5, true).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::Confirmed);
    assert_eq!(admin(&r, 5), Some(true));
    assert_eq!(sw.state().ports, before);
    assert_clean(&sw);
    // Both replies are normal: nothing to warn about.
    let log = logs::take();
    assert!(log.iter().any(|l| l.contains("writing the port setting")));
    assert!(
        !log.iter().any(|l| l.contains("WARN")),
        "{reply:?}: {log:#?}"
    );
}

#[tokio::test]
async fn an_unexpected_reply_is_logged_on_one_line_without_the_token() {
    logs::start();
    let sw = switch();
    sw.state().reply = WriteReply::Other;
    let b = control(&sw, &[5]);
    // Still not an error: the read-back decides.
    let r = b.set_port_enabled(5, false).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::Confirmed);
    let log = logs::take();
    let at = log.iter().position(|l| l.starts_with("WARN")).unwrap();
    assert!(
        log[at].contains("unexpected reply to the port write")
            && log[at].contains("reply=\"Busy The settings page is not available now"),
        "{log:#?}"
    );
    assert!(log[at + 1].starts_with("INFO"), "one line: {log:#?}");
    assert!(!log.iter().any(|l| l.contains("faket")), "{log:#?}");
    assert_clean(&sw);
}

#[tokio::test]
async fn flow_control_is_preserved() {
    let sw = switch();
    let b = control(&sw, &[6, 7]);
    for (port, flow) in [(6u16, "4"), (7, "1")] {
        let r = b.set_port_enabled(port, false).await.unwrap();
        assert_eq!(r.outcome, WriteOutcome::Confirmed);
        assert_eq!(sw.state().port(port.into()).flow, flow);
    }
}

#[tokio::test]
async fn a_bare_port_number_would_be_accepted_and_ignored() {
    // Proves that the fake reproduces the trap the semicolon avoids.
    let sw = switch();
    let http = |req: String| {
        use std::io::{Read, Write};
        let mut c = std::net::TcpStream::connect(sw.addr).unwrap();
        c.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        out
    };
    let post = |path: &str, body: String| {
        http(format!(
            "POST {path} HTTP/1.0\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ))
    };
    sw.state().reply = WriteReply::Success;
    let hash = switch_inform_netgear_plus::crypt::merge_hash(PASSWORD, "1234567890");
    let page = post("/homepage.html", format!("LoginPassword={hash}"));
    let token = page
        .split("value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    for (port_no, applied) in [("5", false), ("5%3B", true)] {
        let reply = post(
            "/iss/specific/port_settings.html",
            format!("Gambit={token}&PORT_NO={port_no}&PORT_CTRL_MODE=3&FLOW_CONTROL_MODE=1&ACTION=apply"),
        );
        assert!(reply.starts_with("HTTP/1.0 200") && reply.ends_with("SUCCESS"));
        assert_eq!(!sw.state().enabled(5), applied, "PORT_NO={port_no}");
    }
}

#[tokio::test]
async fn a_port_already_in_the_requested_state_is_not_written() {
    let sw = switch();
    let b = control(&sw, &[5]);
    let r = b.set_port_enabled(5, true).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::AlreadySet);
    assert_eq!(requests(&sw), [GET_PORTS, LOGOUT]);
    assert_clean(&sw);
}

#[tokio::test]
async fn a_port_outside_the_list_opens_no_session() {
    let sw = switch();
    let b = control(&sw, &[5]);
    for port in [0, 1, 3, 6, 11] {
        assert!(matches!(
            b.set_port_enabled(port, false).await,
            Err(BackendError::Refused(_))
        ));
    }
    assert!(sw.state().requests.is_empty());
}

#[tokio::test]
async fn a_normal_reply_without_effect_is_detected_by_the_read_back() {
    // The replied page even shows the port as disabled.
    for reply in [WriteReply::Page, WriteReply::Success] {
        let sw = switch();
        sw.state().fault = WriteFault::Ignored;
        sw.state().reply = reply;
        let b = control(&sw, &[5]);
        let r = b.set_port_enabled(5, false).await.unwrap();
        assert_eq!(r.outcome, WriteOutcome::NotApplied, "{reply:?}");
        assert_eq!(admin(&r, 5), Some(true));
        assert_eq!(requests(&sw), [GET_PORTS, POST_PORTS, GET_PORTS, LOGOUT]);
        assert_clean(&sw);
    }
}

#[tokio::test]
async fn an_unknown_result_is_never_retried_in_the_session() {
    for (fault, applied) in [
        (WriteFault::AppliedThenHangs, true),
        (WriteFault::Hangs, false),
        (WriteFault::Error500, false),
    ] {
        let sw = switch();
        sw.state().fault = fault;
        let b = control(&sw, &[5]);
        let r = b.set_port_enabled(5, false).await.unwrap();
        assert!(
            matches!(r.outcome, WriteOutcome::Uncertain(_)),
            "{fault:?}: {r:?}"
        );
        assert!(r.observed.is_empty());
        // One POST, then straight to the logout.
        assert_eq!(requests(&sw), [GET_PORTS, POST_PORTS, LOGOUT], "{fault:?}");
        assert_clean(&sw);
        // The next read tells.
        sw.state().fault = WriteFault::None;
        let snap = b.read().await.unwrap();
        assert_eq!(snap.ports[4].admin_read, Some(!applied), "{fault:?}");
        assert_eq!(sw.state().writes.len(), 1);
    }
}

#[tokio::test]
async fn a_failed_read_back_is_uncertain_and_still_logs_out() {
    let sw = switch();
    sw.state().fault = WriteFault::ReadBackFails;
    let b = control(&sw, &[5]);
    let r = b.set_port_enabled(5, false).await.unwrap();
    assert!(matches!(r.outcome, WriteOutcome::Uncertain(_)));
    assert_eq!(requests(&sw), [GET_PORTS, POST_PORTS, GET_PORTS, LOGOUT]);
    assert_clean(&sw);
}

#[tokio::test]
async fn the_token_of_a_lost_session_is_never_sent_again() {
    let sw = switch();
    sw.state().fault = WriteFault::SessionLost;
    let b = control(&sw, &[5]);
    let r = b.set_port_enabled(5, false).await.unwrap();
    assert!(matches!(r.outcome, WriteOutcome::Uncertain(_)));
    // The switch answered with its login page: the session is over. Neither a
    // read-back nor a logout, which would replay the dead token.
    assert_eq!(requests(&sw), [GET_PORTS, POST_PORTS]);
    assert_clean(&sw);
}

#[tokio::test]
async fn an_unexpected_change_locks_port_control() {
    let sw = switch();
    sw.state().fault = WriteFault::SideEffect;
    let b = control(&sw, &[5]);
    let r = b.set_port_enabled(5, false).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::Confirmed);
    requests(&sw);
    assert!(matches!(
        b.set_port_enabled(5, true).await,
        Err(BackendError::Refused(m)) if m.contains("locked")
    ));
    assert!(sw.state().requests.is_empty(), "no session once locked");
    // Reads go on.
    assert!(b.read().await.is_ok());
    assert_clean(&sw);
}

fn assert_locked(r: Result<WriteReport, BackendError>) {
    assert!(
        matches!(&r, Err(BackendError::Refused(m)) if m.contains("locked")),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_forced_speed_is_neither_a_success_nor_an_unapplied_write() {
    for enable in [true, false] {
        let sw = switch();
        sw.state().port(5).mode = if enable { "6" } else { "1" }.into();
        sw.state().fault = WriteFault::ForcedSpeed;
        let b = control(&sw, &[5, 6]);
        let r = b.set_port_enabled(5, enable).await.unwrap();
        assert!(
            matches!(&r.outcome, WriteOutcome::Unexpected(m) if m.contains("100M Full")),
            "{r:?}"
        );
        assert_eq!(admin(&r, 5), None, "not the state of any order");
        assert_eq!(requests(&sw), [GET_PORTS, POST_PORTS, GET_PORTS, LOGOUT]);
        // Locked, for the other ports too, without opening a session.
        assert_locked(b.set_port_enabled(6, false).await);
        assert!(sw.state().requests.is_empty());
        assert_clean(&sw);
    }
}

/// A write on port 5 whose read-back fails, then `damage` found on the switch.
async fn unverified_write(
    enable: bool,
    damage: fn(&mut fake_switch::State),
) -> (FakeSwitch, NetgearPlusBackend) {
    let sw = switch();
    sw.state().port(5).mode = if enable { "6" } else { "1" }.into();
    sw.state().fault = WriteFault::ReadBackFails;
    let b = control(&sw, &[5, 7]);
    let r = b.set_port_enabled(5, enable).await.unwrap();
    assert!(matches!(r.outcome, WriteOutcome::Uncertain(_)));
    {
        let mut s = sw.state();
        s.fault = WriteFault::None;
        damage(&mut s);
    }
    requests(&sw);
    (sw, b)
}

#[tokio::test]
async fn a_side_effect_missed_by_the_read_back_is_caught_by_the_next_read() {
    let (sw, b) = unverified_write(false, |s| s.port(6).label = "oops".into()).await;
    // A read that does not get the port page verifies nothing yet.
    sw.state().fault = WriteFault::ReadBackFails;
    assert!(b.read().await.is_err());
    sw.state().fault = WriteFault::None;
    b.read().await.unwrap();
    sw.state().requests.clear();
    assert_locked(b.set_port_enabled(7, false).await);
    assert!(sw.state().requests.is_empty());
    assert!(b.read().await.is_ok(), "reads go on");
    assert_clean(&sw);
}

#[tokio::test]
async fn a_side_effect_missed_by_the_read_back_is_caught_before_the_next_write() {
    let (sw, b) = unverified_write(false, |s| s.port(6).flow = "1".into()).await;
    // A write session that fails before its form forgets nothing.
    sw.state().fault = WriteFault::ReadBackFails;
    assert!(matches!(
        b.set_port_enabled(7, false).await,
        Err(BackendError::Parse(_))
    ));
    sw.state().fault = WriteFault::None;
    requests(&sw);
    assert_locked(b.set_port_enabled(7, false).await);
    // The page was read, no form was sent.
    assert_eq!(requests(&sw), [GET_PORTS, LOGOUT]);
    assert!(sw.state().enabled(7));
    assert_clean(&sw);
}

#[tokio::test]
async fn a_forced_speed_found_by_the_next_read_is_not_the_requested_state() {
    let (sw, b) = unverified_write(true, |s| s.port(5).mode = "5".into()).await;
    let snap = b.read().await.unwrap();
    // "Enabled" here would settle the order as done.
    assert_eq!(snap.ports[4].admin_read, None);
    assert!(
        snap.ports[4].enabled,
        "still shown as the enabled port it is"
    );
    assert_locked(b.set_port_enabled(5, true).await);
    assert_clean(&sw);
}

#[tokio::test]
async fn an_unverified_write_without_side_effect_does_not_lock() {
    // Applied, or not applied after all: both are normal.
    for undo in [false, true] {
        let damage = if undo {
            |s: &mut fake_switch::State| s.port(5).mode = "1".into()
        } else {
            |_: &mut fake_switch::State| {}
        };
        let (sw, b) = unverified_write(false, damage).await;
        let snap = b.read().await.unwrap();
        assert_eq!(snap.ports[4].admin_read, Some(undo));
        // Verified once: a later change by hand is not blamed on that write.
        sw.state().port(6).label = "by hand".into();
        let r = b.set_port_enabled(7, false).await.unwrap();
        assert_eq!(r.outcome, WriteOutcome::Confirmed);
        assert_clean(&sw);
    }
}

#[tokio::test]
async fn a_label_shown_in_a_form_field_is_never_erased() {
    let sw = switch();
    sw.state().labels = Labels::Field;
    sw.state().port(5).label = "Media Streaming".into();
    let b = control(&sw, &[5, 6]);
    match b.set_port_enabled(5, false).await {
        Err(BackendError::Refused(m)) => assert!(m.contains("Media Streaming"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(requests(&sw), [GET_PORTS, LOGOUT]);
    assert_eq!(sw.state().port(5).label, "Media Streaming");
    // An empty field holds nothing to lose.
    let r = b.set_port_enabled(6, false).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::Confirmed);
    assert_clean(&sw);
}

#[tokio::test]
async fn a_label_in_a_form_field_changed_on_another_port_locks() {
    let sw = switch();
    sw.state().labels = Labels::Field;
    sw.state().port(5).label = String::new();
    sw.state().port(6).label = "Gaming".into();
    sw.state().fault = WriteFault::SideEffect;
    let b = control(&sw, &[5]);
    b.set_port_enabled(5, false).await.unwrap();
    assert_locked(b.set_port_enabled(5, true).await);
}

#[tokio::test]
async fn a_label_shown_in_the_number_cell_is_never_erased() {
    logs::start();
    let sw = switch();
    sw.state().labels = Labels::NumberCell;
    sw.state().port(9).label = "Media Streaming".into();
    let b = control(&sw, &[6, 9]);
    b.read().await.unwrap();
    let log = logs::take();
    let line = |port: &str| log.iter().find(|l| l.contains(port)).unwrap();
    assert!(line("port=6").contains("this port can be controlled"));
    let refused = line("port=9");
    assert!(
        refused.contains("CANNOT be controlled") && refused.contains("9 Media Streaming"),
        "{refused}"
    );
    requests(&sw);
    match b.set_port_enabled(9, false).await {
        Err(BackendError::Refused(m)) => assert!(m.contains("9 Media Streaming"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(requests(&sw), [GET_PORTS, LOGOUT]);
    assert_eq!(sw.state().port(9).label, "Media Streaming");
    // A cell with the number alone holds nothing to lose.
    let r = b.set_port_enabled(6, false).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::Confirmed);
    assert_clean(&sw);
}

#[tokio::test]
async fn a_label_in_the_number_cell_changed_on_another_port_locks() {
    let sw = switch();
    sw.state().labels = Labels::NumberCell;
    sw.state().port(5).label = String::new();
    sw.state().port(6).label = "Gaming".into();
    sw.state().fault = WriteFault::SideEffect;
    let b = control(&sw, &[5]);
    b.set_port_enabled(5, false).await.unwrap();
    assert_locked(b.set_port_enabled(5, true).await);
}

#[tokio::test]
async fn the_label_read_is_logged_with_each_controllable_port() {
    logs::start();
    let sw = switch();
    let b = control(&sw, &[5, 6]);
    b.read().await.unwrap();
    let log = logs::take();
    for expected in [
        "port=5 enabled=Some(true) label=\"Desk & lamp (A)\"",
        "port=6 enabled=Some(true) label=\"\"",
    ] {
        assert!(
            log.iter()
                .any(|l| l.contains("this port can be controlled") && l.contains(expected)),
            "{expected}: {log:#?}"
        );
    }
}

#[tokio::test]
async fn a_label_that_looks_like_the_login_page_does_not_leave_the_session_open() {
    let sw = switch();
    sw.state().port(5).label = "/wmi/login".into();
    let b = control(&sw, &[5]);
    b.read().await.unwrap();
    assert_eq!(requests(&sw), [GET_PORTS, GET_STATS, LOGOUT]);
    let r = b.set_port_enabled(5, false).await.unwrap();
    assert_eq!(r.outcome, WriteOutcome::Confirmed);
    assert_eq!(requests(&sw), [GET_PORTS, POST_PORTS, GET_PORTS, LOGOUT]);
    assert_eq!(sw.state().port(5).label, "/wmi/login");
    assert_clean(&sw);
}

#[tokio::test]
async fn a_write_refused_before_it_is_sent_leaves_nothing_to_verify() {
    let sw = switch();
    // A write needs one request's worst case (timeout + 0.5 s) before the
    // deadline (this one + the timeout): there is never enough time left.
    let b = NetgearPlusBackend::http_with_port_control(
        EmxModel::Gs810emx,
        SecretString::new(PASSWORD.into()),
        &sw.addr.to_string(),
        Limits {
            request_timeout: Duration::from_secs(5),
            deadline: Duration::from_millis(500),
        },
        [5, 7].into(),
    )
    .unwrap();
    for port in [5, 7] {
        // Not "locked" the second time: the change made by hand in between is
        // not blamed on a write that never left.
        assert!(matches!(
            b.set_port_enabled(port, false).await,
            Err(BackendError::Deadline)
        ));
        assert_eq!(requests(&sw), [GET_PORTS, LOGOUT]);
        sw.state().port(6).label = "by hand".into();
    }
    assert!(sw.state().writes.is_empty());
    assert_clean(&sw);
}

#[tokio::test]
async fn settings_that_cannot_be_sent_back_are_refused_before_writing() {
    type Edit = fn(&mut fake_switch::Port);
    let cases: [(&str, Edit); 4] = [
        ("forced speed", |p| p.mode = "5".into()),
        ("administrative state", |p| p.mode = "9".into()),
        ("FLOW_CONTROL_MODE", |p| p.flow = "2".into()),
        ("label", |p| p.label = "Écran".into()),
    ];
    for (why, edit) in cases {
        let sw = switch();
        edit(sw.state().port(5));
        let before = sw.state().ports.clone();
        let b = control(&sw, &[5]);
        match b.set_port_enabled(5, false).await {
            Err(BackendError::Refused(m)) => assert!(m.contains(why), "{why}: {m}"),
            other => panic!("{why}: {other:?}"),
        }
        assert_eq!(requests(&sw), [GET_PORTS, LOGOUT], "{why}");
        assert_eq!(sw.state().ports, before);
        assert_clean(&sw);
    }
}

#[tokio::test]
async fn a_refused_login_writes_nothing() {
    let sw = switch();
    let b = NetgearPlusBackend::http_with_port_control(
        EmxModel::Gs810emx,
        SecretString::new("wrong".into()),
        &sw.addr.to_string(),
        limits(),
        [5].into(),
    )
    .unwrap();
    assert!(matches!(
        b.set_port_enabled(5, false).await,
        Err(BackendError::LoginRefused)
    ));
    assert_eq!(sw.state().requests, LOGIN);
}

#[tokio::test]
async fn reads_and_writes_never_overlap() {
    let sw = switch();
    let b = Arc::new(control(&sw, &[5, 6]));
    let (w1, w2, r) = tokio::join!(
        b.set_port_enabled(5, false),
        b.set_port_enabled(6, false),
        b.read()
    );
    let ok = [w1.is_ok(), w2.is_ok(), r.is_ok()];
    assert_eq!(ok.iter().filter(|x| **x).count(), 1, "{ok:?}");
    assert_clean(&sw);
}

#[test]
fn port_control_is_limited_to_the_model_it_was_designed_for() {
    for model in [EmxModel::Gs110emx, EmxModel::Xs512em] {
        assert!(!model.port_control());
        let r = NetgearPlusBackend::http_with_port_control(
            model,
            SecretString::new(PASSWORD.into()),
            "192.0.2.10",
            Limits::default(),
            [5].into(),
        );
        assert!(matches!(r, Err(BackendError::Unsupported)));
    }
}
