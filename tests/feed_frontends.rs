//! The `feed` CLI against a loopback stand-in for the HN API: a killed or
//! failing run keeps what it did not answer, a run with failures says so,
//! and `feed index` needs a destination like every other write.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use faculties::feed::{cutoff_fragment, law_fragment, Feed, HACKER_NEWS};
use faculties::storage::{initialize_signer, Storage};

/// How the stand-in answers one item id.
#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Item,
    Null,
    Fail,
    /// Never answer (until the server is released).
    Hang,
}

struct Api {
    base: String,
    maxitem: Arc<Mutex<u64>>,
    updates: Arc<Mutex<Vec<u64>>>,
    rule: Arc<Mutex<Box<dyn Fn(u64) -> Reply + Send>>>,
    release: Arc<AtomicBool>,
}

impl Api {
    fn start(maxitem: u64, rule: impl Fn(u64) -> Reply + Send + 'static) -> Api {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v0", listener.local_addr().unwrap());
        let api = Api {
            base,
            maxitem: Arc::new(Mutex::new(maxitem)),
            updates: Arc::new(Mutex::new(Vec::new())),
            rule: Arc::new(Mutex::new(Box::new(rule))),
            release: Arc::new(AtomicBool::new(false)),
        };
        let (maxitem, updates, rule, release) = (
            api.maxitem.clone(),
            api.updates.clone(),
            api.rule.clone(),
            api.release.clone(),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (maxitem, updates, rule, release) = (
                    maxitem.clone(),
                    updates.clone(),
                    rule.clone(),
                    release.clone(),
                );
                std::thread::spawn(move || serve(stream, &maxitem, &updates, &rule, &release));
            }
        });
        api
    }

    fn set_rule(&self, rule: impl Fn(u64) -> Reply + Send + 'static) {
        *self.rule.lock().unwrap() = Box::new(rule);
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

fn serve(
    mut stream: TcpStream,
    maxitem: &Mutex<u64>,
    updates: &Mutex<Vec<u64>>,
    rule: &Mutex<Box<dyn Fn(u64) -> Reply + Send>>,
    release: &AtomicBool,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    if reader.read_line(&mut request).unwrap_or(0) == 0 {
        return;
    }
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
    }
    let path = request.split_whitespace().nth(1).unwrap_or("").to_owned();
    let body = if path == "/v0/maxitem.json" {
        Some(maxitem.lock().unwrap().to_string())
    } else if path == "/v0/updates.json" {
        Some(format!(
            r#"{{"items":{:?},"profiles":[]}}"#,
            updates.lock().unwrap()
        ))
    } else if let Some(id) = path
        .strip_prefix("/v0/item/")
        .and_then(|rest| rest.strip_suffix(".json"))
        .and_then(|id| id.parse::<u64>().ok())
    {
        let reply = (rule.lock().unwrap())(id);
        match reply {
            Reply::Item => Some(format!(
                r#"{{"id":{id},"type":"story","by":"u{id}","time":{id},"title":"story {id}","score":1}}"#
            )),
            Reply::Null => Some("null".to_owned()),
            Reply::Fail => None,
            Reply::Hang => {
                let deadline = Instant::now() + Duration::from_secs(120);
                while !release.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                return;
            }
        }
    } else {
        None
    };
    let _ = match body {
        Some(body) => write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        None => write!(
            stream,
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    };
}

fn fresh_pile() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("feed.pile");
    let key = directory.path().join("feed.key");
    std::fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    (directory, pile, key)
}

/// The backfill's end, as `feed hn cutoff` records it (without the network).
fn record_cutoff(pile: &Path, key: &Path, max: u64) {
    let feed = Feed::new(Storage::new(pile.to_owned(), Some(key.to_owned())));
    let mut fragment = law_fragment(HACKER_NEWS);
    fragment += cutoff_fragment(HACKER_NEWS.id, max, faculties::clock::point_now().unwrap());
    feed.commit(fragment, "test cutoff", false).unwrap();
}

fn feed_cli(pile: &Path, key: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_feed"));
    command
        .env_clear()
        .arg("--pile")
        .arg(pile)
        .arg("--key")
        .arg(key);
    command
}

fn fetch_args(api: &Api) -> Vec<String> {
    [
        "--api",
        &api.base,
        "--attempts",
        "1",
        "--concurrency",
        "1",
        "--batch",
        "2",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `feed coverage` over `from..=to`: (its summary line, the unanswered ranges it lists).
fn coverage(pile: &Path, key: &Path, from: u64, to: u64) -> (String, Vec<String>) {
    let output = feed_cli(pile, key)
        .args([
            "coverage",
            "--from",
            &from.to_string(),
            "--to",
            &to.to_string(),
        ])
        .args(["--gaps", "100"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    let summary = stdout
        .lines()
        .find(|line| line.starts_with("hn ids"))
        .unwrap_or_else(|| panic!("no coverage summary in {stdout}"))
        .to_owned();
    let holes = stdout
        .lines()
        .filter_map(|line| line.trim().strip_prefix("unanswered "))
        .map(str::to_owned)
        .collect();
    (summary, holes)
}

/// A tail killed after its first committed batch: the next tail asks every
/// id the first one left unanswered, though the first already recorded its
/// new cutoff and a later `feed hn cutoff` recorded another.
#[test]
fn a_killed_tail_leaves_no_gap_for_the_next_tail() {
    let (_directory, pile, key) = fresh_pile();
    record_cutoff(&pile, &key, 10);
    // 11 and 12 answer; 13 hangs, so the run is stopped inside its second batch.
    let api = Api::start(20, |id| if id >= 13 { Reply::Hang } else { Reply::Item });
    let mut child = feed_cli(&pile, &key)
        .args(["--standalone", "hn", "tail"])
        .args(fetch_args(&api))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.starts_with("batch 1/") {
                let _ = sender.send(line);
            }
        }
    });
    let first = receiver
        .recv_timeout(Duration::from_secs(60))
        .expect("the tail committed its first batch");
    assert!(first.contains("ids 11..=12"), "{first}");
    child.kill().unwrap();
    child.wait().unwrap();
    // Reads go through the derived fact index, which a killed run left
    // behind its unensured commits; the next run ensures first, so do that.
    Feed::new(Storage::new(pile.clone(), Some(key.clone())))
        .ensure()
        .unwrap();
    let (summary, holes) = coverage(&pile, &key, 11, 20);
    assert!(summary.contains("answered 2 "), "{summary}");
    assert_eq!(holes, vec!["13..=20"]);

    // A later `feed hn cutoff` with nothing fetched in between: the cutoff
    // records what maxitem said, not what was fetched, so the gap stays asked.
    record_cutoff(&pile, &key, 25);
    *api.maxitem.lock().unwrap() = 25;

    // The next tail, with the API healthy.
    api.set_rule(|_| Reply::Item);
    let output = feed_cli(&pile, &key)
        .args(["--standalone", "hn", "tail"])
        .args(fetch_args(&api))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let (summary, holes) = coverage(&pile, &key, 11, 25);
    assert!(holes.is_empty(), "{summary} {holes:?}");
    assert!(summary.contains("unanswered 0 in 0 ranges"), "{summary}");
}

/// A tail whose requests fail exits non-zero and names the failed ranges,
/// coverage lists them as unanswered, and the next tail asks them again.
#[test]
fn a_tail_with_failures_says_so_and_the_next_asks_them_again() {
    let (_directory, pile, key) = fresh_pile();
    record_cutoff(&pile, &key, 10);
    let failing: BTreeSet<u64> = [12, 13, 17].into();
    let failing_now = failing.clone();
    let api = Api::start(18, move |id| {
        if failing_now.contains(&id) {
            Reply::Fail
        } else if id == 15 {
            Reply::Null
        } else {
            Reply::Item
        }
    });
    let output = feed_cli(&pile, &key)
        .args(["--standalone", "hn", "tail"])
        .args(fetch_args(&api))
        .output()
        .unwrap();
    let stderr = text(&output.stderr);
    assert!(
        !output.status.success(),
        "a run with failures exited 0: {}",
        text(&output.stdout)
    );
    assert!(stderr.contains("12..=13"), "{stderr}");
    assert!(stderr.contains("17..=17"), "{stderr}");
    let (summary, holes) = coverage(&pile, &key, 11, 18);
    assert_eq!(holes, vec!["12..=13", "17..=17"], "{summary}");

    // A refetch that fails is reported too, and is not a coverage hole.
    api.set_rule(|id| if id == 11 { Reply::Fail } else { Reply::Item });
    *api.updates.lock().unwrap() = vec![11];
    let output = feed_cli(&pile, &key)
        .args(["--standalone", "hn", "tail"])
        .args(fetch_args(&api))
        .output()
        .unwrap();
    let stderr = text(&output.stderr);
    assert!(
        !output.status.success(),
        "a failed refetch exited 0: {stderr}"
    );
    assert!(stderr.contains("refetch"), "{stderr}");
    let (summary, holes) = coverage(&pile, &key, 11, 18);
    assert!(holes.is_empty(), "{summary} {holes:?}");
}

/// The same for a backfill (the scratch run that exited 0 with failures).
#[test]
fn a_backfill_with_failures_exits_non_zero_and_names_them() {
    let (_directory, pile, key) = fresh_pile();
    let api = Api::start(10, |id| {
        if (4..=6).contains(&id) {
            Reply::Fail
        } else {
            Reply::Item
        }
    });
    let output = feed_cli(&pile, &key)
        .args(["--standalone", "hn", "backfill", "--range", "1-8"])
        .args(fetch_args(&api))
        .output()
        .unwrap();
    let stderr = text(&output.stderr);
    assert!(!output.status.success(), "{}", text(&output.stdout));
    assert!(stderr.contains("4..=6"), "{stderr}");
    let (_, holes) = coverage(&pile, &key, 1, 8);
    assert_eq!(holes, vec!["4..=6"]);

    api.set_rule(|_| Reply::Item);
    let output = feed_cli(&pile, &key)
        .args(["--standalone", "hn", "backfill", "--range", "1-8"])
        .args(fetch_args(&api))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let (summary, holes) = coverage(&pile, &key, 1, 8);
    assert!(holes.is_empty(), "{summary}");
}

/// `feed index` writes (it registers and maintains the BM25 covers), so it
/// needs a destination: a selected workspace whose routes bind Feed, or
/// `--standalone`.
#[test]
fn feed_index_needs_a_destination() {
    use faculties::schemas::{config::config, feed::DEFAULT_SCOPE_ID, workspace as attrs};
    use triblespace::core::collection::CollectionStoreExt;
    use triblespace::core::metadata;
    use triblespace::prelude::*;

    let (_directory, pile, key) = fresh_pile();

    // No selection, no --standalone: refused, and the pile is untouched.
    let before = std::fs::read(&pile).unwrap();
    let output = feed_cli(&pile, &key).arg("index").output().unwrap();
    let stderr = text(&output.stderr);
    assert!(!output.status.success(), "{}", text(&output.stdout));
    assert!(stderr.contains("need a destination"), "{stderr}");
    assert_eq!(
        before,
        std::fs::read(&pile).unwrap(),
        "a refused index wrote"
    );

    // --standalone: the pile's own Feed collection.
    let output = feed_cli(&pile, &key)
        .args(["--standalone", "index"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("indexed:"));

    // Two workspaces: one routes Feed, one routes nothing.
    let routed = genid();
    let unrouted = genid();
    Storage::new(pile.clone(), Some(key.clone()))
        .with_pile(|pile, signer| {
            let policy = faculties::collection_names::private_policy(signer.verifying_key());
            let selected = pile.collection("selected Feed fixture", policy.clone())?;
            let route =
                entity! { config::anchor: DEFAULT_SCOPE_ID, config::selects: selected.handle() };
            let config = pile.collection(faculties::config::COLLECTION_NAME, policy)?;
            let mut fragment = entity! { &routed @
                metadata::tag: attrs::WORKSPACE, config::anchor: genid().id,
                attrs::enrolled: true, metadata::name: "Feed CLI fixture",
                attrs::workspace_route*: route,
            };
            fragment += entity! { &unrouted @
                metadata::tag: attrs::WORKSPACE, config::anchor: genid().id,
                attrs::enrolled: true, metadata::name: "Feed-less fixture",
            };
            pile.commit(config, signer, fragment)?;
            Ok(())
        })
        .unwrap();

    let output = feed_cli(&pile, &key)
        .args(["--workspace", &format!("{:X}", routed.id), "index"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("indexed:"));

    let before = std::fs::read(&pile).unwrap();
    let output = feed_cli(&pile, &key)
        .args(["--workspace", &format!("{:X}", unrouted.id), "index"])
        .output()
        .unwrap();
    let stderr = text(&output.stderr);
    assert!(!output.status.success(), "{}", text(&output.stdout));
    assert!(stderr.contains("unconfigured"), "{stderr}");
    assert_eq!(
        before,
        std::fs::read(&pile).unwrap(),
        "a refused index wrote"
    );
}
