//! Codex app-server's stdio protocol and its independent rollout evidence.
//! RPC acknowledgements only say that the server accepted a request. The
//! node accepts a delivery only after the rollout contains its input and a
//! subsequent model output. Protocol shapes are from CLI 0.154 / 0.171.
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Seek, Write};
use std::path::{Path, PathBuf};
use triblespace::prelude::Id;

pub const DEFAULT_CONTEXT_PERCENT: u8 = 85;
pub const INITIALIZE: &str = "initialize";
pub const THREAD_START: &str = "thread-start";
pub const WAKE: &str = "wake";

pub fn write(out: &mut dyn Write, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}

/// Write one JSON-RPC line to an unbuffered Codex app-server stdin sink,
/// preserving definitive zero-byte non-submission evidence.
pub(super) fn write_stdin(
    out: &mut dyn Write,
    value: &Value,
) -> std::result::Result<(), super::handoff::StdinWriteError> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|error| super::handoff::StdinWriteError::NotSubmitted(error.into()))?;
    bytes.push(b'\n');
    super::operations::write_stdin_bytes(out, &bytes)
}

pub fn initialize() -> Value {
    json!({"id":INITIALIZE,"method":"initialize","params":{
        "clientInfo":{"name":"erlkonig_spawn","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}}})
}

pub fn initialized() -> Value {
    json!({"method":"initialized"})
}

/// The thread a fed Codex context runs in. `context_window` is the raw
/// window the host asks codex for (`SPAWN_CODEX_CONTEXT_WINDOW`); codex
/// honours it up to the `max_context_window` its catalog lists for the model,
/// and reports the effective window it then uses. `None` asks for none.
pub fn thread_start(cwd: &Path, model: Option<&str>, context_window: Option<u64>) -> Value {
    let mut params = json!({"cwd":cwd,"approvalPolicy":"never","sandbox":"danger-full-access",
        // Spawn ends the context between turns, before Codex compacts it.
        "config":{"model_auto_compact_token_limit":i64::MAX}});
    if let Some(model) = model {
        params["model"] = model.into();
    }
    if let Some(window) = context_window {
        params["config"]["model_context_window"] = window.into();
    }
    json!({"id":THREAD_START,"method":"thread/start","params":params})
}

pub fn turn_start(id: &str, thread: &str, text: &str, effort: &str, client_id: &str) -> Value {
    json!({"id":id,"method":"turn/start","params":{
        "threadId":thread,"input":[{"type":"text","text":text}],
        "effort":if effort=="max" {"xhigh"} else {effort},"clientUserMessageId":client_id}})
}

pub fn turn_steer(id: &str, thread: &str, turn: &str, text: &str, client_id: &str) -> Value {
    json!({"id":id,"method":"turn/steer","params":{
        "threadId":thread,"expectedTurnId":turn,"input":[{"type":"text","text":text}],
        "clientUserMessageId":client_id}})
}

#[derive(Clone, Debug, Default)]
pub struct Turns {
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub last_completed: Option<String>,
    pub completed_at: Option<u64>,
    pub status: Option<String>,
    pub error: Option<Value>,
    pub occupancy: u64,
    pub window: Option<u64>,
    pub compacted: bool,
}
impl Turns {
    pub fn idle_since(&self, from: u64) -> bool {
        self.turn_id.is_none() && self.completed_at.is_some_and(|at| at > from)
    }
    pub fn failed(&self) -> bool {
        self.status.as_deref() == Some("failed") || self.error.is_some()
    }
    pub fn over(&self, percent: u8) -> bool {
        self.compacted
            || self.window.is_some_and(|window| {
                window > 0
                    && u128::from(self.occupancy) * 100 > u128::from(window) * u128::from(percent)
            })
    }
}

/// One append-only stdout stream. A replacement or truncation is an error,
/// never a new run to adopt silently. Only complete JSON lines are read.
pub struct ReportReader {
    path: PathBuf,
    file: Option<(std::fs::File, (u64, u64))>,
    read: u64,
    partial: Vec<u8>,
    pub turns: Turns,
    /// Responses since the caller's last read (one outstanding RPC).
    pub responses: Vec<Value>,
}
impl ReportReader {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            read: 0,
            partial: Vec::new(),
            turns: Turns::default(),
            responses: Vec::new(),
        }
    }
    pub fn position(&self) -> u64 {
        self.read
    }
    pub fn advance(&mut self) -> Result<&Turns> {
        use std::os::unix::fs::MetadataExt;
        let meta = match std::fs::metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.file.is_none() => {
                return Ok(&self.turns)
            }
            Err(e) => return Err(e).context("stat Codex report"),
        };
        let identity = (meta.dev(), meta.ino());
        if self.file.is_none() {
            self.file = Some((std::fs::File::open(&self.path)?, identity));
        }
        let (file, opened) = self.file.as_mut().unwrap();
        if *opened != identity || meta.len() < self.read {
            bail!("Codex report was replaced or truncated");
        }
        file.seek(std::io::SeekFrom::Start(self.read))?;
        let mut added = Vec::new();
        file.read_to_end(&mut added)?;
        let mut at = self.read - self.partial.len() as u64;
        self.read += added.len() as u64;
        self.partial.extend_from_slice(&added);
        let mut whole = 0;
        while let Some(end) = self.partial[whole..].iter().position(|&b| b == b'\n') {
            let line = self.partial[whole..whole + end].to_vec();
            self.line(at, &line)?;
            at += end as u64 + 1;
            whole += end + 1;
        }
        self.partial.drain(..whole);
        Ok(&self.turns)
    }
    fn line(&mut self, at: u64, line: &[u8]) -> Result<()> {
        let v: Value = serde_json::from_slice(line).context("read Codex JSON-RPC event")?;
        if v.get("id").is_some() && (v.get("result").is_some() || v.get("error").is_some()) {
            self.responses.push(v.clone());
        }
        if let super::agy::StreamStart::Init(thread) = stream_start(line) {
            if let Some(old) = self.turns.thread_id.as_deref() {
                if old != thread {
                    if v.get("id").is_some() {
                        bail!("Codex report named another thread");
                    }
                    return Ok(());
                }
            } else {
                self.turns.thread_id = Some(thread);
            }
            return Ok(());
        }
        let p = &v["params"];
        if self.turns.thread_id.as_deref().is_none()
            || p["threadId"].as_str() != self.turns.thread_id.as_deref()
        {
            return Ok(());
        }
        match v["method"].as_str() {
            Some("turn/started") => {
                self.turns.turn_id = p["turn"]["id"].as_str().map(str::to_owned);
                self.turns.status = None;
                self.turns.error = None;
            }
            Some("turn/completed") => {
                let id = p["turn"]["id"]
                    .as_str()
                    .context("completed turn has no id")?;
                if self
                    .turns
                    .turn_id
                    .as_deref()
                    .is_some_and(|active| active != id)
                {
                    return Ok(());
                }
                self.turns.turn_id = None;
                self.turns.last_completed = Some(id.into());
                // The complete event, not its first byte, must follow the write.
                self.turns.completed_at = Some(at + line.len() as u64 + 1);
                self.turns.status = p["turn"]["status"].as_str().map(str::to_owned);
                self.turns.error =
                    (!p["turn"]["error"].is_null()).then(|| p["turn"]["error"].clone());
            }
            Some("thread/tokenUsage/updated") => {
                if let Some(tokens) = p["tokenUsage"]["last"]["totalTokens"].as_u64() {
                    self.turns.occupancy = tokens;
                }
                if let Some(window) = p["tokenUsage"]["modelContextWindow"].as_u64() {
                    self.turns.window = Some(window);
                }
            }
            // Newer app-servers report compaction as an item. Keep the
            // completion even when the next usage update is small again.
            Some("item/completed") if p["item"]["type"] == "contextCompaction" => {
                self.turns.compacted = true;
            }
            Some("thread/compacted") => self.turns.compacted = true,
            _ => {}
        }
        Ok(())
    }
}

/// Only an explicit precondition rejection permits resubmission. Other
/// errors remain ambiguous: never retry a transport error or a timeout.
pub fn stale_steer(error: &Value) -> bool {
    let message = error["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    error["code"] == -32600
        && (message == "no active turn to steer" || message.starts_with("expected active turn id "))
}

pub(crate) fn stream_start(line: &[u8]) -> super::agy::StreamStart {
    use super::agy::StreamStart;
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return StreamStart::Other;
    };
    let thread = if v["id"] == THREAD_START {
        Some(&v["result"]["thread"])
    } else if v["method"] == "thread/started" {
        Some(&v["params"]["thread"])
    } else {
        None
    };
    if let Some(thread) = thread {
        return match thread["id"].as_str().filter(|id| super::agy::plain_id(id)) {
            Some(id) => StreamStart::Init(id.into()),
            None => StreamStart::Unnamed,
        };
    }
    if v["method"] == "turn/completed" {
        StreamStart::Result
    } else {
        StreamStart::Other
    }
}

pub fn rollout_file(state_dir: &Path, zooid: &str, run: Id, conversation: &str) -> Option<PathBuf> {
    if !super::agy::plain_id(conversation) || !super::agy::plain_id(zooid) {
        return None;
    }
    let suffix = format!("-{conversation}.jsonl");
    let mut dirs = vec![super::hosted::codex_home(state_dir, zooid, run).join("sessions")];
    let mut found = None;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).ok()?.filter_map(|entry| entry.ok()) {
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file()
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(&suffix))
            {
                if found.is_some() {
                    return None;
                }
                found = Some(entry.path());
            }
        }
    }
    found
}

/// What a Codex rollout records about one delivered `nonce` after `from`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Delivery {
    /// The exact user input at byte offset `at` followed by model output in the same turn.
    Answered(u64),
    /// The complete rollout ended on a `task_complete` whose `turn_id` matches the
    /// unanswered user input's turn, with null `last_agent_message` and
    /// `error.codex_error_info == "usage_limit_exceeded"`.
    QuotaRefused,
}

/// The byte offset of the exact user input followed by model output. A
/// terminal/aborted turn clears pending evidence so a later unrelated turn
/// cannot answer an earlier failed input. Partial lines are never evidence.
pub fn presented_at(path: &Path, from: u64, nonce: &str) -> Result<Option<u64>> {
    Ok(match scan(path, from, nonce)? {
        Some(Delivery::Answered(at)) => Some(at),
        Some(Delivery::QuotaRefused) | None => None,
    })
}

pub(super) fn scan(path: &Path, from: u64, nonce: &str) -> Result<Option<Delivery>> {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    file.seek(std::io::SeekFrom::Start(from))?;
    let mut reader = std::io::BufReader::new(file);
    let mut at = from;
    let mut seen = None;
    let mut seen_turn: Option<String> = None;
    let mut current_turn: Option<String> = None;
    let mut prior_unanswered = false;
    let mut refused = false;
    let mut complete = true;
    // A live snapshot can end inside the previous UTF-8 record. Read
    // bytes so its partial suffix cannot hide the next complete input.
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            complete = false;
            break;
        }
        let start = at;
        at += n as u64;
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            complete = false;
            refused = false;
            continue;
        };
        refused = false;
        let p = &v["payload"];
        if v["type"] == "event_msg" {
            match p["type"].as_str() {
                Some("task_started") => {
                    if seen.is_some() {
                        prior_unanswered = true;
                    }
                    seen = None;
                    seen_turn = None;
                    current_turn = p["turn_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                Some("turn_aborted") => {
                    if seen.is_some() {
                        prior_unanswered = true;
                    }
                    seen = None;
                    seen_turn = None;
                    current_turn = None;
                }
                Some("task_complete") => {
                    let matched_turn = seen.is_some()
                        && seen_turn.is_some()
                        && p["turn_id"].as_str() == seen_turn.as_deref();
                    let quota = matched_turn
                        && !prior_unanswered
                        && p["last_agent_message"].is_null()
                        && p["error"]["codex_error_info"] == "usage_limit_exceeded";
                    if quota {
                        refused = true;
                    } else if seen.is_some() {
                        prior_unanswered = true;
                    }
                    seen = None;
                    seen_turn = None;
                    current_turn = None;
                }
                _ => {}
            }
            continue;
        }
        if v["type"] == "turn_context" {
            if let Some(turn) = p["turn_id"].as_str().filter(|s| !s.is_empty()) {
                current_turn = Some(turn.to_owned());
            }
            continue;
        }
        if v["type"] != "response_item" {
            continue;
        }
        if p["type"] == "message" && p["role"] == "user" {
            if p["content"].as_array().is_some_and(|content| {
                content.iter().any(|b| {
                    b["type"] == "input_text"
                        && b["text"].as_str().is_some_and(|text| text.contains(nonce))
                })
            }) {
                seen = Some(start);
                seen_turn = p["internal_chat_message_metadata_passthrough"]["turn_id"]
                    .as_str()
                    .or_else(|| v["metadata"]["retained_source"]["id"]["turn_id"].as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| current_turn.clone());
            }
        } else if seen.is_some()
            && ((p["type"] == "message" && p["role"] == "assistant")
                || matches!(
                    p["type"].as_str(),
                    Some("function_call" | "custom_tool_call" | "reasoning")
                ))
        {
            return Ok(seen.map(Delivery::Answered));
        }
    }
    Ok((complete && refused).then_some(Delivery::QuotaRefused))
}

pub fn last_reply(report: &str) -> Option<String> {
    let thread = report
        .lines()
        .find_map(|line| match stream_start(line.as_bytes()) {
            super::agy::StreamStart::Init(thread) => Some(thread),
            _ => None,
        })?;
    report
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|v| {
            (v["method"] == "item/completed"
                && v["params"]["threadId"] == thread
                && v["params"]["item"]["type"] == "agentMessage")
                .then(|| v["params"]["item"]["text"].as_str().map(str::to_owned))
                .flatten()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn line(value: Value) -> String {
        format!("{value}\n")
    }
    fn user(text: &str) -> String {
        line(json!({"type":"response_item","payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":text}]}}))
    }
    fn output(kind: &str) -> String {
        line(json!({"type":"response_item","payload":{
        "type":kind,"role":"assistant","content":[]}}))
    }
    #[test]
    fn rollout_requires_post_offset_input_and_actual_model_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let old = format!("{}{}", user("nonce"), output("message"));
        std::fs::write(&path, &old).unwrap();
        let from = old.len() as u64;
        assert_eq!(presented_at(&path, from, "nonce").unwrap(), None);
        let unanswered = format!("{old}{}", user("nonce"));
        std::fs::write(&path, &unanswered).unwrap();
        assert_eq!(presented_at(&path, from, "nonce").unwrap(), None);
        for kind in ["message", "function_call", "custom_tool_call", "reasoning"] {
            std::fs::write(&path, format!("{unanswered}{}", output(kind))).unwrap();
            assert_eq!(presented_at(&path, from, "nonce").unwrap(), Some(from));
        }
        for stop in ["task_complete", "turn_aborted", "task_started"] {
            std::fs::write(
                &path,
                format!(
                    "{unanswered}{}{}",
                    line(json!({"type":"event_msg","payload":{"type":stop}})),
                    output("message")
                ),
            )
            .unwrap();
            assert_eq!(presented_at(&path, from, "nonce").unwrap(), None, "{stop}");
        }
        let partial = format!("{unanswered}{}", output("message"));
        std::fs::write(&path, partial.trim_end()).unwrap();
        assert_eq!(presented_at(&path, from, "nonce").unwrap(), None);
    }
    #[test]
    fn report_binds_one_thread_and_uses_last_usage_not_cumulative() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        let init = line(json!({"id":THREAD_START,"result":{"thread":{"id":"thread-one"}}}));
        let start = line(
            json!({"method":"turn/started","params":{"threadId":"thread-one","turn":{"id":"t1"}}}),
        );
        std::fs::write(&path, format!("{init}{start}")).unwrap();
        let mut reader = ReportReader::new(path.clone());
        reader.advance().unwrap();
        let from = reader.position();
        assert!(!reader.turns.idle_since(0));
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        write!(f,"{}{}",line(json!({"method":"thread/tokenUsage/updated","params":{"threadId":"thread-one","tokenUsage":{"last":{"totalTokens":85},"total":{"totalTokens":99999},"modelContextWindow":100}}})),line(json!({"method":"turn/completed","params":{"threadId":"thread-one","turn":{"id":"t1","status":"completed","error":null}}}))).unwrap();
        reader.advance().unwrap();
        assert!(reader.turns.idle_since(from));
        assert!(!reader.turns.over(85));
        assert_eq!(reader.turns.occupancy, 85);
        write!(
            f,
            "{}",
            line(json!({"method":"thread/compacted","params":{"threadId":"another"}}))
        )
        .unwrap();
        reader.advance().unwrap();
        assert!(!reader.turns.compacted);
        write!(
            f,
            "{}",
            line(json!({"method":"thread/compacted","params":{"threadId":"thread-one"}}))
        )
        .unwrap();
        reader.advance().unwrap();
        assert!(reader.turns.over(85));
        std::fs::write(path, "").unwrap();
        assert!(reader.advance().is_err());
    }
    #[test]
    fn only_a_completed_compaction_on_the_bound_thread_counts() {
        let mut reader = ReportReader::new("unused".into());
        reader.turns.thread_id = Some("main".into());
        reader.turns.turn_id = Some("active".into());
        let item = |method: &str, thread: &str, kind: &str| {
            line(json!({"method":method,"params":{
                "threadId":thread,"turnId":"active","item":{"type":kind,"id":"i"}
            }}))
        };
        for event in [
            item("item/started", "main", "contextCompaction"),
            item("item/completed", "other", "contextCompaction"),
            item("item/completed", "main", "agentMessage"),
        ] {
            reader.line(0, event.as_bytes()).unwrap();
            assert!(!reader.turns.compacted);
        }
        let done = item("item/completed", "main", "contextCompaction");
        reader.line(0, done.as_bytes()).unwrap();
        assert!(reader.turns.over(85));
        assert_eq!(reader.turns.turn_id.as_deref(), Some("active"));
        assert!(!reader.turns.idle_since(0));
    }
    #[test]
    fn locator_refuses_traversal_and_ambiguous_rollouts() {
        let dir = tempfile::tempdir().unwrap();
        let run = *triblespace::prelude::genid();
        assert!(rollout_file(dir.path(), "zooid", run, "../escape").is_none());
        assert!(rollout_file(dir.path(), "../escape", run, "thread").is_none());
        let home = super::super::hosted::codex_home(dir.path(), "zooid", run);
        let folder = home.join("sessions/2026/12/12");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("rollout-first-thread.jsonl");
        std::fs::write(&file, "").unwrap();
        assert_eq!(rollout_file(dir.path(), "zooid", run, "thread"), Some(file));
        std::fs::write(folder.join("rollout-second-thread.jsonl"), "").unwrap();
        assert!(rollout_file(dir.path(), "zooid", run, "thread").is_none());
    }
    #[test]
    fn split_completion_is_new_only_after_its_final_byte_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        let init = line(json!({"id":THREAD_START,"result":{"thread":{"id":"thread-one"}}}));
        let end = line(
            json!({"method":"turn/completed","params":{"threadId":"thread-one","turn":{"id":"t1","status":"completed"}}}),
        );
        std::fs::write(&path, format!("{init}{}", &end[..12])).unwrap();
        let mut reader = ReportReader::new(path.clone());
        reader.advance().unwrap();
        let from = reader.position();
        assert!(!reader.turns.idle_since(from));
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(end[12..].as_bytes())
            .unwrap();
        reader.advance().unwrap();
        assert!(reader.turns.idle_since(from));
        assert!(
            !reader.turns.idle_since(reader.position()),
            "a new write cannot reuse the old completed event"
        );
    }
    #[test]
    fn rejected_steer_cannot_retry_an_offer_with_rollout_evidence() {
        use crate::spawn::handoff::{Handoff, Offer, OfferState};
        let dir = tempfile::tempdir().unwrap();
        let handoff = Handoff::new(dir.path(), "zooid");
        let run = *triblespace::prelude::genid();
        let delivery = *triblespace::prelude::genid();
        handoff.open(run, 0).unwrap();
        handoff
            .deliver(Offer {
                delivery,
                binding: *triblespace::prelude::genid(),
                run,
                conversation: "thread".into(),
                from: 0,
                report: "news".into(),
                state: OfferState::Prepared,
            })
            .unwrap();
        handoff.stopped(run, false).unwrap();
        assert!(handoff.steer_stdin_from(run, 42, |_| Ok(())).unwrap());
        handoff
            .retry_rejected(run, delivery, |_| Ok(Some("thread:43".into())))
            .unwrap();
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Accepted("thread:43".into())
        );
        handoff
            .retry_rejected(run, delivery, |_| panic!("already accepted"))
            .unwrap();
        handoff.stopped(run, true).unwrap();
        assert!(!handoff
            .hand_off_from(run, 99, |_| panic!("submitted twice"))
            .unwrap());
    }
    #[test]
    fn rollout_offset_inside_old_utf8_does_not_hide_the_new_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let old = user("old é");
        let from = old.find('é').unwrap() as u64 + 1;
        let text = format!("{old}{}{}", user("nonce"), output("message"));
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            presented_at(&path, from, "nonce").unwrap(),
            Some(old.len() as u64)
        );
    }
    #[test]
    fn secondary_thread_started_notification_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        let main = "11111111-2222-4333-8444-555555555555";
        let sub = "22222222-2222-4333-8444-555555555555";
        let turn = "11111111-2222-4333-8444-555555555551";
        let mut reader = ReportReader::new(path.clone());
        let events = format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::json!({"id": THREAD_START, "result": {"thread": {"id": main}}}),
            serde_json::json!({"method": "thread/started", "params": {"thread": {"id": sub}}}),
            serde_json::json!({"method": "turn/started", "params": {"threadId": main, "turn": {"id": turn}}}),
            serde_json::json!({"method": "turn/completed", "params": {"threadId": main, "turn": {"id": turn, "status": "completed"}}}),
        );
        std::fs::write(&path, events).unwrap();
        reader.advance().unwrap();
        assert_eq!(reader.turns.thread_id.as_deref(), Some(main));
        assert_eq!(reader.turns.last_completed.as_deref(), Some(turn));
        assert!(reader.turns.idle_since(0));
    }

    #[test]
    fn codex_write_stdin_withdraws_only_on_zero_byte_broken_pipe() {
        use super::super::handoff::{Answer, Handoff, Offer, OfferState, Path as Ingress};
        use std::io::ErrorKind;
        use triblespace::prelude::ufoid;

        struct Sink {
            steps: std::collections::VecDeque<std::io::Result<usize>>,
            flush_err: Option<std::io::Error>,
        }
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                match self.steps.pop_front() {
                    Some(Ok(n)) => Ok(n.min(buf.len())),
                    Some(Err(err)) => Err(err),
                    None => Ok(buf.len()),
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                match self.flush_err.take() {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
        }

        let os_epipe = || {
            #[cfg(unix)]
            {
                std::io::Error::from_raw_os_error(libc::EPIPE)
            }
            #[cfg(not(unix))]
            {
                std::io::Error::new(ErrorKind::BrokenPipe, "broken pipe")
            }
        };
        let hosted_fence = || std::io::Error::new(ErrorKind::BrokenPipe, "hosted input fenced");

        let cases: [(&str, Sink, bool); 5] = [
            (
                "os-epipe",
                Sink {
                    steps: [Err(os_epipe())].into(),
                    flush_err: None,
                },
                true,
            ),
            (
                "hosted-fence",
                Sink {
                    steps: [Err(hosted_fence())].into(),
                    flush_err: None,
                },
                true,
            ),
            (
                "partial-then-epipe",
                Sink {
                    steps: [Ok(4), Err(os_epipe())].into(),
                    flush_err: None,
                },
                false,
            ),
            (
                "flush-epipe",
                Sink {
                    steps: std::collections::VecDeque::new(),
                    flush_err: Some(os_epipe()),
                },
                false,
            ),
            (
                "would-block",
                Sink {
                    steps: [Err(std::io::Error::new(ErrorKind::WouldBlock, "eagain"))].into(),
                    flush_err: None,
                },
                false,
            ),
        ];

        for (label, mut sink, expect_withdrawn) in cases {
            let dir = tempfile::tempdir().unwrap();
            let handoff = Handoff::new(dir.path(), label);
            let run = *ufoid();
            let binding = *ufoid();
            let delivery = *ufoid();
            handoff.open(run, 0).unwrap();
            handoff.stopped(run, true).unwrap();
            let offer = Offer {
                delivery,
                binding,
                run,
                conversation: "thread-1".into(),
                from: 0,
                report: "News: codex line".into(),
                state: OfferState::Prepared,
            };
            assert_eq!(handoff.deliver(offer).unwrap(), Answer::Pending, "{label}");
            let res = handoff.hand_off_stdin_from(run, 0, |text| {
                write_stdin(&mut sink, &turn_start("1", "thread-1", text, "high", "cid"))
            });
            assert!(res.is_err(), "{label}");
            handoff.close(run).unwrap();
            let state = handoff.offer().unwrap().unwrap().state;
            let verdict = handoff
                .lookup(binding, delivery, true, |_| Ok(String::new()))
                .unwrap();
            if expect_withdrawn {
                assert_eq!(state, OfferState::Withdrawn, "{label}");
                assert_eq!(verdict, Answer::NotSubmitted, "{label}");
            } else {
                assert_eq!(state, OfferState::Handing(Ingress::Stdin), "{label}");
                assert_eq!(verdict, Answer::Held, "{label}");
            }
        }
    }
}
