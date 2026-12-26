//! End-to-end inform loop against a fake controller (local TCP, no UniFi needed):
//! adoption switches the key and cipher, controller config is acknowledged but
//! never reaches the backend, and informs never trigger switch reads.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use serde_json::{json, Value};
use switch_inform_core::agent::Agent;
use switch_inform_core::codec::{self, Cipher};
use switch_inform_core::control::{Next, PortControl, SETTLE};
use switch_inform_core::payload::DeviceIdentity;
use switch_inform_core::poller::{self, PollPolicy, SnapshotCache};
use switch_inform_core::state::StateStore;
use switch_inform_core::{
    models, AuthKey, BackendError, HardwareInfo, PortMedia, PortSpec, PortState, SwitchBackend,
    SwitchSnapshot, WriteOutcome, WriteReport,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

const DEVICE_KEY: &str = "00112233445566778899aabbccddeeff";

struct CountingBackend {
    reads: AtomicU32,
    writes: AtomicU32,
}

#[async_trait]
impl SwitchBackend for CountingBackend {
    fn hardware(&self) -> HardwareInfo {
        HardwareInfo {
            vendor: "test".into(),
            model: "test".into(),
            poe: false,
            ports: (1..=10)
                .map(|i| PortSpec {
                    index: i,
                    media: PortMedia::Copper,
                    max_speed_mbps: if i <= 2 { 10_000 } else { 1_000 },
                })
                .collect(),
        }
    }
    async fn read(&self) -> Result<SwitchSnapshot, BackendError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(SwitchSnapshot {
            taken_at: SystemTime::now(),
            model_read: None,
            firmware_read: None,
            ports: (1..=10)
                .map(|i| PortState {
                    index: i,
                    up: i == 1,
                    speed_mbps: if i == 1 { 10_000 } else { 0 },
                    enabled: true,
                    ..Default::default()
                })
                .collect(),
            mac_table: vec![],
            uptime_s: None,
        })
    }
    async fn set_port_enabled(
        &self,
        _port: u16,
        _enabled: bool,
    ) -> Result<WriteReport, BackendError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Err(BackendError::Unsupported)
    }
}

/// Minimal controller: first reply adopts (setparam with a device key and GCM,
/// plus port config), then answers noop. Without `adopt`, only noops. Records
/// what it decoded.
async fn fake_controller(
    listener: TcpListener,
    seen: Arc<Mutex<Vec<(Cipher, Value)>>>,
    adopt: bool,
) {
    let mut n = 0u32;
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let body = loop {
            let r = sock.read(&mut tmp).await.unwrap();
            buf.extend_from_slice(&tmp[..r]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap();
                while buf.len() < pos + 4 + len {
                    let r = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..r]);
                }
                break buf[pos + 4..pos + 4 + len].to_vec();
            }
        };
        let device_key = AuthKey::from_hex(DEVICE_KEY).unwrap();
        let (header, json, key) = match codec::decode(&body, &AuthKey::default_key()) {
            Ok((h, v)) => (h, v, AuthKey::default_key()),
            Err(_) => {
                let (h, v) = codec::decode(&body, &device_key).unwrap();
                (h, v, device_key.clone())
            }
        };
        let cipher = if header.flags & codec::FLAG_GCM != 0 {
            Cipher::Gcm
        } else {
            Cipher::Cbc
        };
        seen.lock().unwrap().push((cipher, json));
        let reply = if adopt && n == 0 {
            json!({
                "_type": "setparam",
                "mgmt_cfg": format!("cfgversion=abc\nauthkey={DEVICE_KEY}\nuse_aes_gcm=true\n"),
                "system_cfg": "switch.port.3.name=Port 3\nswitch.port.3.status=disabled\nswitch.port.3.opmode=switch\n"
            })
        } else {
            json!({"_type": "noop", "interval": 10})
        };
        n += 1;
        let pkt = codec::encode(reply.to_string().as_bytes(), header.mac, &key, cipher).unwrap();
        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-binary\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", pkt.len());
        sock.write_all(resp.as_bytes()).await.unwrap();
        sock.write_all(&pkt).await.unwrap();
        let _ = sock.shutdown().await;
    }
}

fn agent(
    url: String,
    backend: &CountingBackend,
    cache: SnapshotCache,
    dir: &tempfile::TempDir,
    stale_after: Duration,
) -> Agent {
    Agent {
        identity: DeviceIdentity {
            mac: "02:00:00:00:00:01".parse().unwrap(),
            ip: "192.0.2.10".into(),
            hostname: "test".into(),
            model: models::by_code("USLP8P").unwrap(),
            firmware: "1.0.0".into(),
            inform_url: url,
            inform_ip: "127.0.0.1".into(),
            uplink_port: 1,
            uplink_neighbor: None,
            static_clients: vec![],
        },
        hardware: backend.hardware(),
        cache,
        store: StateStore::new(dir.path().join("state.json")),
        started: Instant::now(),
        stale_after,
        control: None,
    }
}

/// Run the agent loop for `run_for` with a cache that never gets a successful
/// read, and return how many informs reached the controller.
async fn informs_with_empty_cache(stale_after: Duration, run_for: Duration) -> usize {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/inform", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ctrl = tokio::spawn(fake_controller(listener, seen.clone(), true));
    let backend = CountingBackend {
        reads: AtomicU32::new(0),
        writes: AtomicU32::new(0),
    };
    let dir = tempfile::tempdir().unwrap();
    let a = Arc::new(agent(
        url,
        &backend,
        SnapshotCache::new(),
        &dir,
        stale_after,
    ));
    let (tx, rx) = watch::channel(false);
    let h = tokio::spawn(a.run(rx));
    tokio::time::sleep(run_for).await;
    tx.send(true).unwrap();
    h.await.unwrap();
    ctrl.abort();
    let n = seen.lock().unwrap().len();
    n
}

#[tokio::test]
async fn stale_cache_pauses_informs() {
    // No successful read within `stale_after`: nothing is reported.
    assert_eq!(
        informs_with_empty_cache(Duration::ZERO, Duration::from_millis(500)).await,
        0
    );
    // Control: same setup inside the freshness window informs right away.
    assert!(
        informs_with_empty_cache(Duration::from_secs(3600), Duration::from_millis(500)).await >= 1
    );
}

/// Informs that reached the controller 2 s, 4.5 s and 8 s after the first one,
/// when a write session ends just after it. The normal interval is 10 s, the
/// back-off after a failure 30 s.
async fn informs_around_a_write(controller_fails: bool) -> [usize; 3] {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/inform", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ctrl = if controller_fails {
        let seen = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 16384];
                let _ = sock.read(&mut buf).await;
                seen.lock().unwrap().push((Cipher::Cbc, Value::Null));
                let _ = sock
                    .write_all(b"HTTP/1.1 500 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        })
    } else {
        tokio::spawn(fake_controller(listener, seen.clone(), false))
    };
    let backend = CountingBackend {
        reads: AtomicU32::new(0),
        writes: AtomicU32::new(0),
    };
    let dir = tempfile::tempdir().unwrap();
    let control = Arc::new(PortControl::new([3]));
    let mut a = agent(
        url,
        &backend,
        SnapshotCache::new(),
        &dir,
        Duration::from_secs(3600),
    );
    a.control = Some(control.clone());
    let (tx, rx) = watch::channel(false);
    let h = tokio::spawn(Arc::new(a).run(rx));
    while seen.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let first = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The end of a write session, as the poll task reports it.
    control.submit(&[(3, false)]);
    let on = PortState {
        index: 3,
        admin_read: Some(true),
        ..Default::default()
    };
    let Next::Write(w) = control.next(tokio::time::Instant::now() + SETTLE, true, &[on]) else {
        panic!("no write to make");
    };
    control.finish(w, &Ok(WriteOutcome::Confirmed));
    let mut counts = [0; 3];
    for (n, ms) in counts.iter_mut().zip([2000, 4500, 8000]) {
        tokio::time::sleep_until(first + Duration::from_millis(ms)).await;
        *n = seen.lock().unwrap().len();
    }
    tx.send(true).unwrap();
    h.await.unwrap();
    ctrl.abort();
    counts
}

#[tokio::test]
async fn the_end_of_a_write_session_brings_one_early_inform() {
    let (normal, failing) =
        tokio::join!(informs_around_a_write(false), informs_around_a_write(true));
    // One, 3 s after the previous inform, then the normal interval again.
    assert_eq!(normal, [1, 2, 2]);
    // The back-off of an unreachable controller is not cut short.
    assert_eq!(failing, [1, 1, 1]);
}

#[tokio::test]
async fn the_agent_records_the_mac_its_key_was_issued_for() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/inform", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ctrl = tokio::spawn(fake_controller(listener, seen.clone(), true));
    let backend = CountingBackend {
        reads: AtomicU32::new(0),
        writes: AtomicU32::new(0),
    };
    let dir = tempfile::tempdir().unwrap();
    let a = Arc::new(agent(
        url,
        &backend,
        SnapshotCache::new(),
        &dir,
        Duration::from_secs(3600),
    ));
    let store = StateStore::new(dir.path().join("state.json"));
    let (tx, rx) = watch::channel(false);
    let h = tokio::spawn(a.clone().run(rx));
    // The setparam answers the first inform; the state is saved right after.
    for _ in 0..200 {
        if store.load().unwrap().adopted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tx.send(true).unwrap();
    h.await.unwrap();
    ctrl.abort();
    let st = store.load().unwrap();
    assert!(st.adopted);
    assert_eq!(st.mac, Some(a.identity.mac));
    assert_eq!(st.issued_for_other_mac(a.identity.mac), None);
}

#[tokio::test]
async fn a_legacy_state_without_mac_gets_it_at_start_up() {
    // State written before the `mac` field existed, already adopted. No
    // inform goes out (stale cache): only the start-up records the MAC.
    let backend = CountingBackend {
        reads: AtomicU32::new(0),
        writes: AtomicU32::new(0),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    std::fs::write(
        &path,
        format!(
            r#"{{"authkey":"{DEVICE_KEY}","use_aes_gcm":true,"cfgversion":"x","adopted":true}}"#
        ),
    )
    .unwrap();
    let store = StateStore::new(&path);
    assert_eq!(store.load().unwrap().mac, None);
    let a = Arc::new(agent(
        "http://127.0.0.1:9/inform".into(),
        &backend,
        SnapshotCache::new(),
        &dir,
        Duration::ZERO,
    ));
    let (tx, rx) = watch::channel(false);
    let h = tokio::spawn(a.clone().run(rx));
    for _ in 0..200 {
        if store.load().unwrap().mac.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tx.send(true).unwrap();
    h.await.unwrap();
    let st = store.load().unwrap();
    assert_eq!(st.mac, Some(a.identity.mac));
    // Nothing else changed: same key, cipher and cfgversion.
    assert!(st.adopted);
    assert_eq!(st.cipher, Cipher::Gcm);
    assert_eq!(st.cfgversion, "x");
    assert_eq!(
        st.issued_for_other_mac("02:00:00:00:00:09".parse().unwrap()),
        Some(a.identity.mac)
    );
}

#[tokio::test]
async fn adoption_then_many_informs_use_cache_only() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/inform", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn(fake_controller(listener, seen.clone(), true));

    let backend = Arc::new(CountingBackend {
        reads: AtomicU32::new(0),
        writes: AtomicU32::new(0),
    });
    let cache = SnapshotCache::new();
    let (tx, rx) = watch::channel(false);
    let poll = tokio::spawn(poller::run(
        backend.clone(),
        cache.clone(),
        PollPolicy::new(Duration::from_secs(60), Duration::from_secs(900)),
        rx,
    ));
    // Wait for the first read to land in the cache.
    for _ in 0..100 {
        if cache.get().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let dir = tempfile::tempdir().unwrap();
    let agent = agent(
        url,
        &backend,
        cache.clone(),
        &dir,
        Duration::from_secs(3600),
    );
    let client = reqwest::Client::new();
    let mut state = agent.store.load().unwrap();
    for _ in 0..20 {
        let reply = agent
            .inform_once(&client, &agent.identity, &state)
            .await
            .unwrap();
        let out = switch_inform_core::response::handle(&reply, &mut state);
        if out.state_changed {
            agent.store.save(&state).unwrap();
        }
    }

    // Adoption: first inform in CBC with the factory key, the rest in GCM with the device key.
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 20);
    assert_eq!(seen[0].0, Cipher::Cbc);
    assert_eq!(seen[0].1["default"], true);
    assert!(seen[1..]
        .iter()
        .all(|(c, v)| *c == Cipher::Gcm && v["default"] == false && v["cfgversion"] == "abc"));
    // Ten ports reported from the cache.
    assert_eq!(seen[19].1["port_table"].as_array().unwrap().len(), 10);
    assert_eq!(seen[19].1["port_table"][0]["speed"], 10_000);
    // Persisted key, never the factory one.
    let reloaded = agent.store.load().unwrap();
    assert!(reloaded.adopted && !reloaded.authkey.is_default());
    // 20 informs, one switch read, and the port config never reached the backend.
    assert_eq!(backend.reads.load(Ordering::SeqCst), 1);
    assert_eq!(backend.writes.load(Ordering::SeqCst), 0);

    tx.send(true).unwrap();
    poll.await.unwrap();
}
