//! Wire v1 over a real loopback endpoint, on scratch piles and scratch
//! signers only, with an injected test authority. Raw sockets: nothing here
//! trusts a client library to frame or retry.
use super::delivery::{Binding, Delivery, DeliveryAuthority, DeliveryRefused, DeliveryScope};
use super::http::{Config, Endpoint};
use crate::orient::owner_tests::{Fixture, BODY};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use triblespace::prelude::*;

struct TestAuthority {
    pile: std::path::PathBuf,
    key: std::path::PathBuf,
    bindings: HashMap<&'static str, Binding>,
    revoked: Mutex<HashSet<&'static str>>,
    /// Bindings whose `open` blocks until [`TestAuthority::release`]: a stream
    /// owner stuck while it still holds its sender.
    stuck: Mutex<HashSet<Id>>,
    /// How many owners are inside a stuck `open` now; and the release.
    gate: (Mutex<(usize, bool)>, std::sync::Condvar),
    /// Bindings whose `open` panics: an owner that dies by unwinding.
    panics: Mutex<HashSet<Id>>,
    /// Node-held per-binding scopes; a binding without one uses the
    /// endpoint's.
    scopes: Mutex<HashMap<Id, DeliveryScope>>,
}

impl TestAuthority {
    fn release(&self) {
        self.gate.0.lock().unwrap().1 = true;
        self.gate.1.notify_all();
    }

    fn stuck_now(&self) -> usize {
        self.gate.0.lock().unwrap().0
    }
}

impl DeliveryAuthority for TestAuthority {
    fn resolve(&self, credential: &str) -> Result<Binding, DeliveryRefused> {
        let (name, binding) = self
            .bindings
            .iter()
            .find(|(name, _)| **name == credential)
            .ok_or(DeliveryRefused::Unknown)?;
        if self.revoked.lock().unwrap().contains(name) {
            return Err(DeliveryRefused::Revoked);
        }
        Ok(binding.clone())
    }
    fn open(&self, binding: &Binding) -> anyhow::Result<crate::orient::Orient> {
        if self.panics.lock().unwrap().contains(&binding.id) {
            panic!("scratch owner panic for {:x}", binding.id);
        }
        if self.stuck.lock().unwrap().contains(&binding.id) {
            let mut gate = self.gate.0.lock().unwrap();
            gate.0 += 1;
            while !gate.1 {
                gate = self.gate.1.wait(gate).unwrap();
            }
            gate.0 -= 1;
        }
        Ok(crate::orient::Orient::new(
            self.pile.clone(),
            Some(self.key.clone()),
        ))
    }
    fn scope(&self, binding: &Binding) -> Option<DeliveryScope> {
        self.scopes.lock().unwrap().get(&binding.id).cloned()
    }
}

const CRED_A: &str = "scratch-credential-run-a-000000000000";
const CRED_B: &str = "scratch-credential-run-b-000000000000";
const CRED_BEA: &str = "scratch-credential-bea-0000000000000";

struct Node {
    f: Fixture,
    addr: SocketAddr,
    authority: Arc<TestAuthority>,
    delivery: Delivery,
    a: Binding,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    served: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

impl Drop for Node {
    /// A stuck test owner is never left blocked past its test.
    fn drop(&mut self) {
        self.authority.release();
    }
}

fn node() -> Node {
    node_with(None)
}

/// A node whose frame bound (`Limits::response_bytes`) is `limit`, if given.
fn node_with(limit: Option<usize>) -> Node {
    let f = Fixture::new();
    let binding = |persona, run| Binding {
        id: *ufoid(),
        workspace: Id::new([9; 16]).unwrap(),
        persona,
        run,
        conversation: "scratch-conversation".to_owned(),
    };
    let a = binding(f.ada, Some(*ufoid()));
    // The successor is a window: no run, an exact binding of its own.
    let b = binding(f.ada, None);
    let bea = binding(f.bea, Some(*ufoid()));
    let authority = Arc::new(TestAuthority {
        pile: f.pile.clone(),
        key: f.key.clone(),
        bindings: HashMap::from([(CRED_A, a.clone()), (CRED_B, b), (CRED_BEA, bea)]),
        revoked: Mutex::default(),
        stuck: Mutex::default(),
        gate: Default::default(),
        panics: Mutex::default(),
        scopes: Mutex::default(),
    });
    let delivery = Delivery::new(authority.clone(), f.path("owners"));
    let mut config =
        Config::app_loopback("127.0.0.1:0".parse().unwrap()).with_delivery(delivery.clone());
    if let Some(limit) = limit {
        config.limits.response_bytes = limit;
    }
    let endpoint = Endpoint::bind(config).unwrap();
    let addr = endpoint.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = std::thread::spawn(move || {
        endpoint.serve_until(&[], async move {
            let _ = stopped.await;
        })
    });
    Node {
        f,
        addr,
        authority,
        delivery,
        a,
        stop: Some(stop),
        served: Some(served),
    }
}

fn request(
    addr: SocketAddr,
    method: &str,
    headers: &[String],
    body: &str,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut head = format!("{method} / HTTP/1.1\r\nHost: {addr}\r\n");
    for header in headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(head.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response[9..12].parse().unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (status, head.to_ascii_lowercase(), body.to_owned())
}

fn json_headers(credential: Option<&str>, session: Option<&str>) -> Vec<String> {
    let mut headers = vec![
        "Content-Type: application/json".to_owned(),
        "Accept: application/json, text/event-stream".to_owned(),
    ];
    if let Some(credential) = credential {
        headers.push(format!("erlkonig-delivery-credential: {credential}"));
    }
    if let Some(session) = session {
        headers.push(format!("Mcp-Session-Id: {session}"));
        headers.push("MCP-Protocol-Version: 2025-06-18".to_owned());
    }
    headers
}

const INIT_DELIVERY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"experimental":{"erlkonig/delivery":{}}},"clientInfo":{"name":"t","version":"0"}}}"#;

/// Initialize; the session id and whether delivery was echoed.
fn initialize(addr: SocketAddr, credential: Option<&str>) -> (String, bool) {
    let (status, head, body) =
        request(addr, "POST", &json_headers(credential, None), INIT_DELIVERY);
    assert_eq!(status, 200, "{body}");
    let session = head
        .lines()
        .find_map(|line| line.strip_prefix("mcp-session-id: "))
        .unwrap()
        .to_owned();
    let echoed = body.contains(r#""experimental":{"erlkonig/delivery":{}}"#);
    let initialized = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let (status, _, _) = request(
        addr,
        "POST",
        &json_headers(credential, Some(&session)),
        initialized,
    );
    assert_eq!(status, 202);
    (session, echoed)
}

fn confirm(
    addr: SocketAddr,
    credential: &str,
    session: &str,
    delivery: &str,
) -> (u16, serde_json::Value) {
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":7,"method":"erlkonig/delivery/confirm","params":{{"delivery":"{delivery}"}}}}"#
    );
    let (status, _, body) = request(
        addr,
        "POST",
        &json_headers(Some(credential), Some(session)),
        &body,
    );
    (
        status,
        serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
    )
}

/// A held-open GET and the SSE events read from it.
struct Sse {
    stream: TcpStream,
    buf: Vec<u8>,
    status: u16,
}

fn open(addr: SocketAddr, credential: &str, session: &str, extra: &[&str]) -> Sse {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut head = format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nerlkonig-delivery-credential: {credential}\r\nMcp-Session-Id: {session}\r\nMCP-Protocol-Version: 2025-06-18\r\n"
    );
    for header in extra {
        head.push_str(header);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    let mut sse = Sse {
        stream,
        buf: Vec::new(),
        status: 0,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while sse.status == 0 && Instant::now() < deadline {
        sse.fill();
        if sse.buf.len() >= 12 {
            sse.status = String::from_utf8_lossy(&sse.buf[9..12]).parse().unwrap();
        }
    }
    sse
}

impl Sse {
    fn fill(&mut self) {
        let mut chunk = [0_u8; 65536];
        match self.stream.read(&mut chunk) {
            Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => panic!("{error}"),
        }
    }

    /// Whether the server ends the stream within `within`: the chunked
    /// body's last chunk (the connection may stay alive), EOF or a reset.
    fn closed(&mut self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        let mut chunk = [0_u8; 65536];
        while Instant::now() < deadline {
            if self.buf.ends_with(b"\n0\r\n\r\n") {
                return true;
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return true,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return true,
            }
        }
        false
    }

    /// The next event: its `id:` and its data JSON.
    fn next(&mut self, within: Duration) -> Option<(Option<String>, serde_json::Value)> {
        let deadline = Instant::now() + within;
        loop {
            let text = String::from_utf8_lossy(&self.buf).into_owned();
            if let Some(at) = text.find("data: ") {
                if let Some(end) = text[at..].find("\n\n") {
                    let event_start = text[..at]
                        .rfind("id: ")
                        .filter(|id| !text[*id..at].contains("\n\n"));
                    let id = event_start.map(|start| text[start + 4..at].trim().to_owned());
                    let data = serde_json::from_str(&text[at + 6..at + end]).unwrap();
                    let consumed = text[..at + end + 2].len();
                    self.buf.drain(..consumed);
                    return Some((id, data));
                }
            }
            if Instant::now() > deadline {
                return None;
            }
            self.fill();
        }
    }
}

#[test]
fn a_bound_session_receives_one_complete_report_and_settles_it_once() {
    let n = node();
    // Without a credential the session is tools-only and GET stays 405.
    let (plain, echoed) = initialize(n.addr, None);
    assert!(!echoed);
    let (status, _, _) = request(
        n.addr,
        "GET",
        &[
            format!("Mcp-Session-Id: {plain}"),
            "Accept: text/event-stream".into(),
        ],
        "",
    );
    assert_eq!(status, 405);

    let (session, echoed) = initialize(n.addr, Some(CRED_A));
    assert!(echoed, "the capability is echoed exactly");
    let mut sse = open(n.addr, CRED_A, &session, &[]);
    assert_eq!(sse.status, 200);
    let (id, news) = sse.next(Duration::from_secs(20)).expect("one news event");
    assert_eq!(news["method"], "notifications/erlkonig/news");
    let delivery = news["params"]["delivery"].as_str().unwrap().to_owned();
    assert_eq!(id.as_deref(), Some(delivery.as_str()));
    assert_eq!(delivery.len(), 32);
    assert_eq!(delivery, delivery.to_ascii_lowercase());
    assert_eq!(
        news["params"]["events"],
        serde_json::json!([format!("{:x}", n.f.event)])
    );
    assert!(news["params"]["report"].as_str().unwrap().contains(BODY));
    assert!(
        n.f.receipts().is_empty(),
        "not Presented before confirmation"
    );

    // An ordinary request on the same session answers while the stream is open.
    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let (status, _, body) = request(
        n.addr,
        "POST",
        &json_headers(Some(CRED_A), Some(&session)),
        list,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"tools\""));
    // A second stream for the same binding, from another session: refused.
    let (other, _) = initialize(n.addr, Some(CRED_A));
    assert_eq!(open(n.addr, CRED_A, &other, &[]).status, 409);

    let (status, settled) = confirm(n.addr, CRED_A, &session, &delivery);
    assert_eq!(status, 200);
    assert_eq!(
        settled["result"],
        serde_json::json!({"settled": true, "already": false})
    );
    // A lost reply is answered by repeating the same confirmation.
    let (_, again) = confirm(n.addr, CRED_A, &session, &delivery);
    assert_eq!(
        again["result"],
        serde_json::json!({"settled": true, "already": true})
    );
    assert_eq!(n.f.receipts(), vec![Some(n.f.ada)], "exactly once, to ada");
    assert!(
        sse.next(Duration::from_millis(800)).is_none(),
        "nothing else is news"
    );
    assert_eq!(n.delivery.health().len(), 1);
}

#[test]
fn a_successor_or_a_revoked_credential_can_neither_confirm_nor_inspect() {
    let n = node();
    let (session, _) = initialize(n.addr, Some(CRED_A));
    let mut sse = open(n.addr, CRED_A, &session, &[]);
    let (_, news) = sse.next(Duration::from_secs(20)).unwrap();
    let delivery = news["params"]["delivery"].as_str().unwrap().to_owned();

    // The successor run's own session: an unknown delivery, nothing recorded.
    let (successor, echoed) = initialize(n.addr, Some(CRED_B));
    assert!(echoed);
    let (status, answer) = confirm(n.addr, CRED_B, &successor, &delivery);
    assert_eq!(status, 200);
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    // Another credential on A's session: refused outright.
    let (status, _) = confirm(n.addr, CRED_B, &session, &delivery);
    assert_eq!(status, 403);
    // Bea's binding never receives ada's report.
    let (bea, _) = initialize(n.addr, Some(CRED_BEA));
    let mut bea_stream = open(n.addr, CRED_BEA, &bea, &[]);
    let (_, bea_news) = bea_stream.next(Duration::from_secs(20)).unwrap();
    assert_ne!(bea_news["params"]["delivery"].as_str().unwrap(), delivery);

    // Revoked: A's own credential can no longer confirm what it knows.
    n.authority.revoked.lock().unwrap().insert(CRED_A);
    let (status, _) = confirm(n.addr, CRED_A, &session, &delivery);
    assert_eq!(status, 403);
    assert!(!n.f.receipts().contains(&Some(n.f.ada)));
}

#[test]
fn a_broken_stream_leaves_its_offer_held_and_a_reconnect_never_resends() {
    let n = node();
    let (session, _) = initialize(n.addr, Some(CRED_A));
    let mut sse = open(n.addr, CRED_A, &session, &[]);
    let (_, news) = sse.next(Duration::from_secs(20)).unwrap();
    let delivery = news["params"]["delivery"].as_str().unwrap().to_owned();
    drop(sse); // the connection breaks before any confirmation

    // Wait for the stream's registration to end.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !n.delivery.health().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let held = n.delivery.held(&n.f.pile, n.f.ada).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(
        (held[0].binding, held[0].in_flight),
        (n.a.id, false),
        "uncertain, named by binding"
    );

    // The same binding reconnects, with and without Last-Event-ID: held, not
    // resent, and its own delivery is named.
    for extra in [vec![], vec![format!("Last-Event-ID: {delivery}")]] {
        let (again, _) = initialize(n.addr, Some(CRED_A));
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        let mut sse = open(n.addr, CRED_A, &again, &extra);
        let (id, notice) = sse.next(Duration::from_secs(20)).unwrap();
        assert_eq!(id, None);
        assert_eq!(notice["method"], "notifications/erlkonig/held");
        assert_eq!(notice["params"]["blocked"], false);
        assert_eq!(
            notice["params"]["deliveries"][0]["delivery"],
            delivery.as_str()
        );
        assert_eq!(
            notice["params"]["deliveries"][0]["events"],
            serde_json::json!([format!("{:x}", n.f.event)])
        );
        assert!(
            sse.next(Duration::from_millis(600)).is_none(),
            "no news while held"
        );
        drop(sse);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !n.delivery.health().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // The successor sees only that it is blocked: no ids, times or count.
    let (successor, _) = initialize(n.addr, Some(CRED_B));
    let mut sse = open(n.addr, CRED_B, &successor, &[]);
    let (_, notice) = sse.next(Duration::from_secs(20)).unwrap();
    assert_eq!(
        notice["params"],
        serde_json::json!({"deliveries": [], "blocked": true})
    );
    drop(sse);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !n.delivery.health().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    // The bridge had flushed it before the break: its confirmation on a new
    // session of the same binding settles it, once; then delivery resumes.
    let (again, _) = initialize(n.addr, Some(CRED_A));
    let (_, settled) = confirm(n.addr, CRED_A, &again, &delivery);
    assert_eq!(
        settled["result"],
        serde_json::json!({"settled": true, "already": false})
    );
    assert_eq!(n.f.receipts(), vec![Some(n.f.ada)]);
    assert!(n.delivery.held(&n.f.pile, n.f.ada).unwrap().is_empty());
    let mut sse = open(n.addr, CRED_A, &again, &[]);
    assert_eq!(sse.status, 200);
    assert!(
        sse.next(Duration::from_millis(800)).is_none(),
        "settled is never redelivered"
    );
}

/// Wait until no stream is registered (a dropped client was noticed).
fn settle_streams(n: &Node) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !n.delivery.health().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(n.delivery.health().is_empty(), "the stream ended");
}

/// A direct message to `to` whose body is `len` bytes.
fn commit_message(f: &Fixture, to: Id, len: usize) {
    let signer = crate::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut store = crate::storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let messages = crate::collection_names::open_configured(
        &mut store,
        crate::schemas::message::DEFAULT_SCOPE_ID,
        signer.verifying_key(),
    )
    .unwrap();
    let (fragment, _) = crate::message::message_fragment(
        *ufoid(),
        &crate::message::Recipient::Person(to),
        &"x".repeat(len),
        crate::clock::point_now().unwrap(),
    );
    store.commit(messages, &signer, fragment).unwrap();
    crate::orient::owner_tests::ensured(&mut store, messages, &signer);
    store.close().unwrap();
}

#[test]
fn a_report_over_the_frame_bound_is_refused_before_anything_is_claimed() {
    // The smallest bound Limits accepts; this report's JSON exceeds it.
    let n = node_with(Some(4096));
    commit_message(&n.f, n.f.ada, 6000);
    let (session, echoed) = initialize(n.addr, Some(CRED_A));
    assert!(echoed);
    let mut sse = open(n.addr, CRED_A, &session, &[]);
    assert_eq!(sse.status, 200);
    assert!(
        sse.next(Duration::from_secs(3)).is_none(),
        "nothing offered"
    );
    settle_streams(&n);
    assert!(
        n.delivery.held(&n.f.pile, n.f.ada).unwrap().is_empty(),
        "nothing claimed"
    );
    assert!(n.f.receipts().is_empty());
    assert!(n.f.poll(n.f.ada, true).contains(BODY), "still pending");
}

/// Runs a claimed owner whose process dies after its offer is durable and
/// before any byte is sent, when the parent names the binding.
#[test]
fn claim_crash_child() {
    let Ok(spec) = std::env::var("FACULTIES_TEST_CLAIM_CRASH") else {
        return;
    };
    let spec: serde_json::Value = serde_json::from_str(&spec).unwrap();
    let id = |key: &str| Id::from_hex(spec[key].as_str().unwrap()).unwrap();
    let path = |key: &str| std::path::PathBuf::from(spec[key].as_str().unwrap());
    let binding = Binding {
        id: id("binding"),
        workspace: id("workspace"),
        persona: id("persona"),
        run: spec["run"].as_str().map(|run| Id::from_hex(run).unwrap()),
        conversation: spec["conversation"].as_str().unwrap().to_owned(),
    };
    struct Crash;
    impl crate::orient::delivery::ClaimedTransport for Crash {
        fn admit(&mut self, _: &crate::orient::delivery::ClaimedReport) -> anyhow::Result<()> {
            Ok(())
        }
        fn send(
            &mut self,
            _: crate::orient::delivery::ClaimedReport,
        ) -> anyhow::Result<tokio::sync::oneshot::Receiver<()>> {
            std::process::abort()
        }
    }
    let orient = crate::orient::Orient::new(path("pile"), Some(path("key")));
    let ledger = crate::orient::ledger::DeliveryLedger::open(
        &path("owners"),
        &path("pile"),
        binding.persona,
    )
    .unwrap();
    let _ = crate::orient::delivery::run_claimed_owner(
        &orient,
        &binding,
        &ledger,
        &mut Crash,
        &crate::orient::delivery::OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
        &path("owners"),
        crate::orient::delivery::OwnerStop::Signals,
    );
    std::process::exit(3);
}

#[test]
fn a_process_lost_after_its_durable_claim_is_held_and_never_presented() {
    let n = node();
    let spec = serde_json::json!({
        "binding": format!("{:x}", n.a.id),
        "workspace": format!("{:x}", n.a.workspace),
        "persona": format!("{:x}", n.a.persona),
        "run": n.a.run.map(|run| format!("{run:x}")),
        "conversation": n.a.conversation,
        "pile": n.f.pile,
        "key": n.f.key,
        "owners": n.f.path("owners"),
    });
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mcp::delivery_tests::claim_crash_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FACULTIES_TEST_CLAIM_CRASH", spec.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the child neither offered nor ended"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        status.code(),
        None,
        "it died by a signal (abort) mid-offer: {status:?}"
    );

    let held = n.delivery.held(&n.f.pile, n.f.ada).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!((held[0].binding, held[0].in_flight), (n.a.id, false));
    assert!(n.f.receipts().is_empty(), "no Presented");
    // A fresh stream for the same binding: held, its delivery named, no news.
    let (session, _) = initialize(n.addr, Some(CRED_A));
    let mut sse = open(n.addr, CRED_A, &session, &[]);
    let (_, notice) = sse.next(Duration::from_secs(20)).unwrap();
    assert_eq!(notice["method"], "notifications/erlkonig/held");
    assert_eq!(
        notice["params"]["deliveries"][0]["delivery"],
        format!("{:x}", held[0].delivery)
    );
    assert!(
        sse.next(Duration::from_millis(600)).is_none(),
        "no news while held"
    );
    assert!(n.f.receipts().is_empty());
}

#[test]
fn stopping_the_endpoint_ends_connected_streams() {
    let mut n = node();
    // One live stream with an unconfirmed offer, one held stream: both idle
    // and connected when the endpoint stops.
    let (session, _) = initialize(n.addr, Some(CRED_A));
    let mut live = open(n.addr, CRED_A, &session, &[]);
    let (_, news) = live.next(Duration::from_secs(20)).unwrap();
    let delivery = news["params"]["delivery"].as_str().unwrap().to_owned();
    let (successor, _) = initialize(n.addr, Some(CRED_B));
    let mut blocked = open(n.addr, CRED_B, &successor, &[]);
    assert_eq!(
        blocked.next(Duration::from_secs(20)).unwrap().1["params"]["blocked"],
        true
    );

    drop(n.stop.take());
    let served = n.served.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !served.is_finished() {
        assert!(
            Instant::now() < deadline,
            "serve_until still waits on connected streams"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // serve_until returned Ok: every stream owner was joined, not abandoned.
    served.join().unwrap().unwrap();
    assert!(n.delivery.health().is_empty());
    // Their owner locks are released: the persona can be owned again.
    crate::orient::delivery::OwnerLock::acquire(&n.f.path("owners"), &n.f.pile, n.f.ada).unwrap();
    // The unconfirmed offer stays held for its binding; nothing was presented.
    let held = n.delivery.held(&n.f.pile, n.f.ada).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(format!("{:x}", held[0].delivery), delivery);
    assert!(n.f.receipts().is_empty());
    drop((live, blocked));
}

/// Wait for `serve_until` to return, at most `within`.
fn served_within(
    served: std::thread::JoinHandle<anyhow::Result<()>>,
    within: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + within;
    while !served.is_finished() {
        assert!(
            Instant::now() < deadline,
            "serve_until did not return within {within:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    served.join().unwrap()
}

#[test]
fn a_stuck_owner_holds_neither_its_stream_nor_shutdown_past_the_bound() {
    let mut n = node();
    n.authority.stuck.lock().unwrap().insert(n.a.id);
    let (session, _) = initialize(n.addr, Some(CRED_A));
    let mut sse = open(n.addr, CRED_A, &session, &[]);
    assert_eq!(sse.status, 200);
    let deadline = Instant::now() + Duration::from_secs(10);
    while n.authority.stuck_now() == 0 {
        assert!(Instant::now() < deadline, "the owner never reached open");
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(n.stop.take());
    // The stream ends on the stop, though its owner still holds its sender.
    assert!(
        sse.closed(Duration::from_secs(10)),
        "the stream stays open while its owner is stuck"
    );
    // serve_until returns within the 30 s join bound, and says the owner
    // did not stop rather than calling it a clean stop.
    let error = served_within(n.served.take().unwrap(), Duration::from_secs(45)).unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("did not stop") && text.contains(&format!("{:x}", n.a.id)),
        "{text}"
    );
    assert_eq!(n.authority.stuck_now(), 1, "the owner was still stuck");
}

#[test]
fn a_panicked_owner_stays_observable_after_it_is_reaped() {
    let mut n = node();
    n.authority.panics.lock().unwrap().insert(n.a.id);
    let (session, _) = initialize(n.addr, Some(CRED_A));
    let mut sse = open(n.addr, CRED_A, &session, &[]);
    assert_eq!(sse.status, 200);
    // The owner's unwind drops its sender: the stream ends.
    assert!(sse.closed(Duration::from_secs(10)));
    std::thread::sleep(Duration::from_millis(300));
    // Another stream opens: the ended owner is reaped lazily here.
    let (other, _) = initialize(n.addr, Some(CRED_BEA));
    let bea = open(n.addr, CRED_BEA, &other, &[]);
    assert_eq!(bea.status, 200);
    std::thread::sleep(Duration::from_millis(300));
    // The delivery health still names the binding and its panic.
    let health = n.delivery.health();
    assert!(
        health.iter().any(|entry| entry.binding == n.a.id
            && entry
                .panicked
                .as_deref()
                .is_some_and(|message| message.contains("scratch owner panic"))),
        "{health:?}"
    );
    drop(n.stop.take());
    let error = served_within(n.served.take().unwrap(), Duration::from_secs(20)).unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("panicked") && text.contains(&format!("{:x}", n.a.id)),
        "{text}"
    );
    drop(bea);
}

/// Open a bound stream for `credential`, take its first report and confirm
/// it: the stream is then idle, holding its owner lock.
fn idle_stream(n: &Node, credential: &str) -> (String, Sse) {
    let (session, echoed) = initialize(n.addr, Some(credential));
    assert!(echoed);
    let mut sse = open(n.addr, credential, &session, &[]);
    assert_eq!(sse.status, 200);
    let (_, news) = sse.next(Duration::from_secs(20)).expect("first report");
    let delivery = news["params"]["delivery"].as_str().unwrap().to_owned();
    let (_, settled) = confirm(n.addr, credential, &session, &delivery);
    assert_eq!(settled["result"]["settled"], true, "{settled}");
    (session, sse)
}

/// An idle stream whose credential was revoked keeps its owner lock until
/// its next offer, so a newcomer for the persona would collide with it. The
/// host's revalidation ends exactly that stream within its bound, and the
/// newcomer (the successor window of the same persona) then binds and
/// receives news.
#[test]
fn a_revoked_credential_ends_its_idle_stream_and_a_newcomer_binds() {
    let n = node();
    let (_, mut old) = idle_stream(&n, CRED_A);
    n.authority.revoked.lock().unwrap().insert(CRED_A);
    let started = Instant::now();
    let ended = n.delivery.revalidate(Duration::from_secs(10)).unwrap();
    assert_eq!(ended, vec![n.a.id], "exactly the revoked binding");
    assert!(
        old.closed(Duration::from_secs(5)),
        "the stale stream ended within the bound ({:?})",
        started.elapsed()
    );
    assert!(n.delivery.health().is_empty(), "nothing left registered");

    let (session, _) = initialize(n.addr, Some(CRED_B));
    let mut newcomer = open(n.addr, CRED_B, &session, &[]);
    assert_eq!(newcomer.status, 200);
    commit_message(&n.f, n.f.ada, 10);
    let (_, news) = newcomer
        .next(Duration::from_secs(20))
        .expect("the newcomer owns the persona now");
    assert_eq!(news["method"], "notifications/erlkonig/news", "{news}");
}

/// Revalidation never ends a stream whose credential still resolves to its
/// binding: with nothing revoked it ends nothing, and revoking one binding
/// leaves another persona's stream open and delivering.
#[test]
fn a_still_valid_credential_is_never_cancelled() {
    let n = node();
    let (_, mut ada) = idle_stream(&n, CRED_A);
    let (_, mut bea) = idle_stream(&n, CRED_BEA);
    assert_eq!(
        n.delivery.revalidate(Duration::from_secs(10)).unwrap(),
        Vec::<Id>::new()
    );
    assert!(
        !ada.closed(Duration::from_millis(500)),
        "ada's stream stays"
    );
    n.authority.revoked.lock().unwrap().insert(CRED_A);
    assert_eq!(
        n.delivery.revalidate(Duration::from_secs(10)).unwrap(),
        vec![n.a.id]
    );
    assert!(ada.closed(Duration::from_secs(5)));
    assert!(
        !bea.closed(Duration::from_millis(500)),
        "bea's stream stays"
    );
    commit_message(&n.f, n.f.bea, 10);
    let (_, news) = bea.next(Duration::from_secs(20)).expect("bea still served");
    assert_eq!(news["method"], "notifications/erlkonig/news", "{news}");
}

/// A stream ended by revalidation with an offer still unconfirmed leaves
/// that offer exactly as it was: the same ledger bytes, held, not in flight,
/// and a newcomer for the persona opens held behind it.
#[test]
fn a_held_offer_survives_the_cancellation_unchanged() {
    let n = node();
    let (session, _) = initialize(n.addr, Some(CRED_A));
    let mut old = open(n.addr, CRED_A, &session, &[]);
    let (_, news) = old.next(Duration::from_secs(20)).unwrap();
    let delivery = news["params"]["delivery"].as_str().unwrap().to_owned();
    let file = crate::orient::ledger::DeliveryLedger::path(&n.f.path("owners"), &n.f.pile, n.f.ada)
        .unwrap()
        .join(format!("{delivery}.json"));
    let before = std::fs::read(&file).unwrap();

    n.authority.revoked.lock().unwrap().insert(CRED_A);
    assert_eq!(
        n.delivery.revalidate(Duration::from_secs(10)).unwrap(),
        vec![n.a.id]
    );
    assert!(old.closed(Duration::from_secs(5)));
    assert_eq!(
        std::fs::read(&file).unwrap(),
        before,
        "the offer is untouched"
    );
    let held = n.delivery.held(&n.f.pile, n.f.ada).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!((held[0].binding, held[0].in_flight), (n.a.id, false));
    assert!(n.f.receipts().is_empty(), "nothing presented");

    let (successor, _) = initialize(n.addr, Some(CRED_B));
    let mut sse = open(n.addr, CRED_B, &successor, &[]);
    let (_, notice) = sse.next(Duration::from_secs(20)).unwrap();
    assert_eq!(
        notice["params"],
        serde_json::json!({"deliveries": [], "blocked": true})
    );
}

/// The scratch pile's Habit collection: the root a node would trust.
fn habit_collection(f: &Fixture) -> triblespace::core::collection::records::CollectionHandle {
    let signer = crate::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut store = crate::storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let habits = crate::collection_names::open_configured(
        &mut store,
        crate::schemas::habit::DEFAULT_SCOPE_ID,
        signer.verifying_key(),
    )
    .unwrap();
    store.close().unwrap();
    habits.handle()
}

/// An `every 2s` intention addressed to ada and bea, done just now: due
/// about two seconds later.
fn commit_shared_habit(f: &Fixture) -> triblespace::core::collection::records::CollectionHandle {
    let signer = crate::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut store = crate::storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let habits = crate::collection_names::open_configured(
        &mut store,
        crate::schemas::habit::DEFAULT_SCOPE_ID,
        signer.verifying_key(),
    )
    .unwrap();
    let (mut fragment, habit) = crate::habits::habit_fragment(
        "scratch-stretch",
        "every 2s",
        "stand up and stretch",
        None,
        &[],
        &[f.ada, f.bea],
    )
    .unwrap();
    let (done, _) =
        crate::habits::completion_fragment(habit, crate::clock::point_now().unwrap()).unwrap();
    fragment += done;
    store.commit(habits, &signer, fragment).unwrap();
    crate::orient::owner_tests::ensured(&mut store, habits, &signer);
    store.close().unwrap();
    habits.handle()
}

/// Two bindings on one endpoint, each in the scope the node holds for it:
/// ada's with a trusted habit root and its own owner directory, bea's
/// passive in another. Each gets exactly its own habit behaviour, owner
/// lock and ledger, and neither touches the endpoint's own directory. A
/// changed scope ends the stream on revalidation, as a changed binding does.
#[test]
fn each_binding_acts_in_its_own_node_held_scope() {
    let n = node();
    let root = habit_collection(&n.f);
    let bea_binding = n.authority.bindings[CRED_BEA].clone();
    let (ada_dir, bea_dir) = (n.f.path("ada-owner"), n.f.path("bea-owner"));
    n.authority.scopes.lock().unwrap().extend([
        (
            n.a.id,
            DeliveryScope {
                owner_dir: ada_dir.clone(),
                habit_root: Some(root),
            },
        ),
        (
            bea_binding.id,
            DeliveryScope {
                owner_dir: bea_dir.clone(),
                habit_root: None,
            },
        ),
    ]);
    let (_, mut ada) = idle_stream(&n, CRED_A);
    let (_, mut bea) = idle_stream(&n, CRED_BEA);
    // Due only now that both streams are idle, so it is a report of its own.
    assert_eq!(commit_shared_habit(&n.f), root, "one Habit collection");
    let (_, habit) = ada
        .next(Duration::from_secs(20))
        .expect("ada's trusted root delivers the due habit");
    assert!(
        habit["params"]["report"]
            .as_str()
            .unwrap()
            .contains("stand up and stretch"),
        "{habit}"
    );
    assert_eq!(habit["params"]["events"], serde_json::json!([]));
    assert!(
        bea.next(Duration::from_secs(5)).is_none(),
        "bea's binding is passive: the same due habit is never news"
    );

    use crate::orient::delivery::{OwnerBusy, OwnerLock};
    use crate::orient::ledger::DeliveryLedger;
    for (dir, persona) in [(&ada_dir, n.f.ada), (&bea_dir, n.f.bea)] {
        let busy = OwnerLock::acquire(dir, &n.f.pile, persona).unwrap_err();
        assert!(busy.is::<OwnerBusy>(), "the scoped lock is held: {busy:#}");
        assert!(
            !DeliveryLedger::open(dir, &n.f.pile, persona)
                .unwrap()
                .entries()
                .unwrap()
                .is_empty(),
            "its offers are in its own ledger"
        );
    }
    let endpoint = n.f.path("owners");
    for persona in [n.f.ada, n.f.bea] {
        assert!(
            !DeliveryLedger::path(&endpoint, &n.f.pile, persona)
                .unwrap()
                .exists(),
            "nothing in the endpoint's own directory"
        );
        drop(OwnerLock::acquire(&endpoint, &n.f.pile, persona).unwrap());
    }
    assert_eq!(
        n.delivery.held_for(&n.a, &n.f.pile).unwrap().len(),
        1,
        "ada's habit offer is unconfirmed, in her scope"
    );
    assert!(n.delivery.held(&n.f.pile, n.f.ada).unwrap().is_empty());

    // The node withdraws bea's scope: her stream ends on revalidation.
    n.authority.scopes.lock().unwrap().insert(
        bea_binding.id,
        DeliveryScope {
            owner_dir: bea_dir.clone(),
            habit_root: Some(root),
        },
    );
    assert_eq!(
        n.delivery.revalidate(Duration::from_secs(10)).unwrap(),
        vec![bea_binding.id]
    );
    assert!(bea.closed(Duration::from_secs(5)));
    assert!(
        !ada.closed(Duration::from_millis(300)),
        "ada's scope is unchanged"
    );
}
