//! A fed Claude zooid: `claude -p --input-format stream-json
//! --output-format stream-json --verbose`, its stdin written by its feeder
//! ([`super::operations::Spawn::feed`]) as agy's is.
//!
//! What the feeder reads, and from where:
//! - Its turns, from the run's report (Claude's stdout, one JSON event per
//!   line): a turn has ended when a `result` line follows the last write, and
//!   nothing of a turn came after it ([`ReportReader`]).
//! - Its context's fill, from the same report: the latest call's usage over
//!   the window the latest `result` names ([`Turns::over`]).
//! - Whether news was presented, from the session's transcript, never from
//!   the write or an echo ([`presented`]).
//!
//! Observed once on claude 2.1.341 (receipts/probe-claude-stream.md in the
//! lane that wrote this): a message written mid-turn is logged on receipt as
//! a `queue-operation` line, and reaches the model only after the running
//! tool ends, as a `queued_command` attachment, answered in the same turn.
//! The feeder writes only between turns, so it is written as a turn's own
//! `user` line; both count as presented.

use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// The percent of the window past which a fed Claude's context ends after
/// its turn, when nothing names another (agreed in goal 15b161d5 on
/// 10 Dec 2026; 0.90 to 0.95 was proposed). Claude's own compaction, should
/// it come first, ends the context too, as agy's does ([`Turns::compacted`]).
pub const DEFAULT_CONTEXT_PERCENT: u8 = 90;

/// One stream-json user message holding `text`, as a line.
pub fn user_message(text: &str) -> String {
    let event = serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
    });
    format!("{event}\n")
}

/// What the report shows of the run's turns so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Turns {
    /// The run's own `init` was read: what follows is this run's.
    pub started: bool,
    /// Where the latest `result` line starts, in bytes.
    pub last_result_at: Option<u64>,
    /// Nothing of a turn (an assistant or user event) came after the latest
    /// `result`. Other events (`system`, rate limits) say nothing of a turn.
    pub after_result: bool,
    /// The latest main-thread call's context, in tokens: its input, cached
    /// and written cache, and output.
    pub occupancy: u64,
    /// The window the latest `result` names for the run's model.
    pub window: Option<u64>,
    /// Claude compacted the conversation (a `compact_boundary` event).
    pub compacted: bool,
    /// The latest `result` is an error (`is_error`): the turn failed, and a
    /// fed Claude still waits for input. Unfed, the same result ended it.
    pub failed: bool,
}

impl Turns {
    /// The turn that a write at byte `written_at` of the report began has
    /// ended, and no other is under way: a new write may go in.
    pub fn idle_since(&self, written_at: u64) -> bool {
        self.started && self.after_result && self.last_result_at.is_some_and(|at| at >= written_at)
    }

    /// The context is over past `percent` of its window, or compacted. Read
    /// only between turns: the input closes after a completed turn.
    pub fn over(&self, percent: u8) -> bool {
        self.compacted
            || self.window.is_some_and(|window| {
                window > 0
                    && u128::from(self.occupancy) * 100 > u128::from(window) * u128::from(percent)
            })
    }
}

/// A reader of a fed Claude run's report that keeps only its place and a
/// line not yet whole. A report that names another file, or shrinks, is a
/// new start: the script truncates it as the agent starts, and the feeder
/// may read it a moment before. Nothing counts before the `init` that names
/// the run's session.
pub struct ReportReader {
    path: PathBuf,
    session: String,
    model: Option<String>,
    file: Option<(std::fs::File, (u64, u64))>,
    /// Bytes read from the file.
    read: u64,
    partial: Vec<u8>,
    turns: Turns,
}

impl ReportReader {
    pub fn new(path: PathBuf, session: String) -> Self {
        Self {
            path,
            session,
            model: None,
            file: None,
            read: 0,
            partial: Vec::new(),
            turns: Turns::default(),
        }
    }

    /// The bytes read so far: where the next event the agent writes starts,
    /// once it is idle.
    pub fn position(&self) -> u64 {
        self.read
    }

    /// Read what was added, and tell what the report shows now.
    pub fn advance(&mut self) -> Result<&Turns> {
        use std::os::unix::fs::MetadataExt as _;
        let identity = |metadata: &std::fs::Metadata| (metadata.dev(), metadata.ino());
        let metadata = match std::fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(&self.turns),
            Err(error) => {
                return Err(error).with_context(|| format!("stat {}", self.path.display()))
            }
        };
        // Until the run's own `init` is read, the report is read from its
        // start each time: what was read may be another run's, before the
        // script truncated it.
        let renewed = match &self.file {
            Some((_, opened)) => {
                *opened != identity(&metadata) || metadata.len() < self.read || !self.turns.started
            }
            None => true,
        };
        if renewed {
            let file = std::fs::File::open(&self.path)
                .with_context(|| format!("open {}", self.path.display()))?;
            let opened = identity(&file.metadata()?);
            self.file = Some((file, opened));
            self.read = 0;
            self.partial.clear();
            self.model = None;
            self.turns = Turns::default();
        }
        let Some((file, _)) = self.file.as_mut() else {
            return Ok(&self.turns);
        };
        file.seek(std::io::SeekFrom::Start(self.read))?;
        let mut added = Vec::new();
        file.read_to_end(&mut added)
            .with_context(|| format!("read {}", self.path.display()))?;
        let mut start = self.read - self.partial.len() as u64;
        self.read += added.len() as u64;
        self.partial.extend_from_slice(&added);
        let mut whole = 0;
        while let Some(end) = self.partial[whole..].iter().position(|&byte| byte == b'\n') {
            let line = self.partial[whole..whole + end].to_vec();
            self.line(start, &line);
            start += end as u64 + 1;
            whole += end + 1;
        }
        self.partial.drain(..whole);
        Ok(&self.turns)
    }

    fn line(&mut self, at: u64, line: &[u8]) {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            return;
        };
        let kind = value["type"].as_str().unwrap_or_default();
        if kind == "system" && value["subtype"] == "init" {
            if value["session_id"].as_str() == Some(self.session.as_str()) {
                self.turns = Turns {
                    started: true,
                    ..Turns::default()
                };
                self.model = value["model"].as_str().map(str::to_owned);
            } else {
                self.turns.started = false;
            }
            return;
        }
        if !self.turns.started {
            return;
        }
        // A subagent's events are inside a turn of the main thread, and
        // their usage is the subagent's own context.
        let main = value["parent_tool_use_id"].is_null();
        match kind {
            "assistant" | "user" if main => {
                self.turns.after_result = false;
                if kind == "assistant" {
                    if let Some(occupancy) = call_occupancy(&value["message"]["usage"]) {
                        self.turns.occupancy = occupancy;
                    }
                }
            }
            "result" => {
                self.turns.last_result_at = Some(at);
                self.turns.after_result = true;
                self.turns.failed = value["is_error"] == true;
                if let Some(window) = result_window(&value, self.model.as_deref()) {
                    self.turns.window = Some(window);
                }
            }
            "system" if value["subtype"] == "compact_boundary" => self.turns.compacted = true,
            _ => {}
        }
    }
}

/// One call's context: its input, the cache it read and wrote, and its
/// output, which the next call reads.
fn call_occupancy(usage: &serde_json::Value) -> Option<u64> {
    let fields = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ];
    let mut sum = 0u64;
    let mut any = false;
    for field in fields {
        if let Some(tokens) = usage[field].as_u64() {
            sum = sum.saturating_add(tokens);
            any = true;
        }
    }
    any.then_some(sum)
}

/// The window a `result` names for `model` (its `modelUsage` entry), or,
/// when it names that model in no entry, the largest it names.
fn result_window(result: &serde_json::Value, model: Option<&str>) -> Option<u64> {
    let usage = result["modelUsage"].as_object()?;
    let window = |entry: &serde_json::Value| entry["contextWindow"].as_u64();
    if let Some(model) = model {
        if let Some(window) = usage.get(model).and_then(window) {
            return Some(window);
        }
    }
    usage.values().filter_map(window).max()
}

/// The last `result` event of a stream-json report, or the report itself
/// when it is one JSON object (`--output-format json`).
pub fn last_result(report: &str) -> Option<serde_json::Value> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(report.trim()) {
        if value.is_object() {
            return Some(value);
        }
    }
    report
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["type"] == "result")
}

/// The report is stream-json from a run that ended before its first turn:
/// every line is a `system` event claude writes before any turn, its `init`
/// or a SessionStart hook's start and response. A fed start
/// (session 18cb98ae, 12 Dec 2026) left only its two SessionStart hook
/// events. Anything else (plain text, a crash, a turn's event, a partial
/// `stream_event`, an event of a type not named here) is not this: it is
/// the evidence of what happened, and kept.
pub fn said_nothing(report: &str) -> bool {
    let mut events = 0;
    for line in report.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        let before_a_turn = event["type"] == "system"
            && match event["subtype"].as_str() {
                Some("init") => true,
                Some("hook_started" | "hook_response") => event["hook_event"] == "SessionStart",
                _ => false,
            };
        if !before_a_turn {
            return false;
        }
        events += 1;
    }
    events > 0
}

/// The transcript's length now: where what is written after a write starts.
/// 0 when there is none yet.
pub fn transcript_len(transcript: Option<&Path>) -> u64 {
    transcript
        .and_then(|path| std::fs::metadata(path).ok())
        .map_or(0, |metadata| metadata.len())
}

/// Whether the transcript, from byte `from` on, shows `nonce` presented to
/// the model: a main-thread `user` line with it in its text, or a
/// `queued_command` attachment holding it, and a main-thread `assistant` line
/// after that. A `queue-operation` line is the CLI's receipt, not
/// presentation, and a tool's result is not text the feeder wrote. The
/// assistant line a failed API call leaves (`isApiErrorMessage`) is no
/// answer.
pub fn presented(transcript: &Path, from: u64, nonce: &str) -> Result<bool> {
    Ok(presented_at(transcript, from, nonce)?.is_some())
}

/// [`presented`], and where: the byte at which the line that presented
/// `nonce` starts, once an answer follows it.
pub fn presented_at(transcript: &Path, from: u64, nonce: &str) -> Result<Option<u64>> {
    let mut file = match std::fs::File::open(transcript) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("open {}", transcript.display())),
    };
    file.seek(std::io::SeekFrom::Start(from))?;
    let mut text = String::new();
    std::io::BufReader::new(file)
        .read_to_string(&mut text)
        .with_context(|| format!("read {}", transcript.display()))?;
    let mut seen = None;
    // Only whole lines: the last one may still be written.
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    let mut at = from;
    for line in whole.split('\n') {
        let start = at;
        at += line.len() as u64 + 1;
        if !line.contains(if seen.is_some() { "assistant" } else { nonce }) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value["isSidechain"] == true {
            continue;
        }
        if seen.is_some() {
            if value["type"] == "assistant" && value["isApiErrorMessage"] != true {
                return Ok(seen);
            }
        } else {
            let holds = match value["type"].as_str() {
                Some("user") => texts_hold(&value["message"]["content"], nonce),
                Some("attachment") => {
                    value["attachment"]["type"] == "queued_command"
                        && (texts_hold(&value["attachment"]["prompt"], nonce)
                            || value["attachment"]["prompt"]
                                .as_str()
                                .is_some_and(|text| text.contains(nonce)))
                }
                _ => false,
            };
            seen = holds.then_some(start);
        }
    }
    Ok(None)
}

/// The transcript of Claude session `session` among `projects` (a
/// `~/.claude/projects`): `<project>/<session>.jsonl`, in whichever project
/// directory the CLI chose. None when there is none yet, or the session is
/// not a plain name.
pub fn session_file(projects: &Path, session: &str) -> Option<PathBuf> {
    if !super::agy::plain_id(session) {
        return None;
    }
    std::fs::read_dir(projects)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(format!("{session}.jsonl")))
        .find(|path| path.is_file())
}

/// What one line of a fed Claude's report says of its start, in the terms
/// an agy `init` is read in ([`super::agy::stream_start`]): its `system`
/// `init` names its session, which is the conversation the node binds.
pub(crate) fn stream_start(line: &[u8]) -> super::agy::StreamStart {
    use super::agy::StreamStart;
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return StreamStart::Other;
    };
    match value["type"].as_str() {
        Some("system") if value["subtype"] == "init" => match value["session_id"].as_str() {
            Some(session) if super::agy::plain_id(session) => StreamStart::Init(session.to_owned()),
            _ => StreamStart::Unnamed,
        },
        Some("result") => StreamStart::Result,
        _ => StreamStart::Other,
    }
}

/// Whether message content (a string, or blocks) holds `nonce` in a text
/// block of its own.
fn texts_hold(content: &serde_json::Value, nonce: &str) -> bool {
    match content {
        serde_json::Value::String(text) => text.contains(nonce),
        serde_json::Value::Array(blocks) => blocks.iter().any(|block| {
            block["type"] == "text"
                && block["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(nonce))
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "11111111-2222-4333-8444-555555555555";

    #[test]
    fn only_init_and_session_start_hooks_say_nothing() {
        let hook = |subtype: &str, event: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type":"system","subtype":subtype,
                    "hook_event":event,"session_id":SESSION})
            )
        };
        let hooks = hook("hook_started", "SessionStart") + &hook("hook_response", "SessionStart");
        assert!(said_nothing(&hooks));
        assert!(said_nothing(&(hooks.clone() + &init())));
        // Any of a turn, or its end, is something said.
        assert!(!said_nothing(&(hooks.clone() + &assistant(5))));
        assert!(!said_nothing(&(hooks.clone() + &result(100))));
        let user = serde_json::json!({"type":"user","message":{"content":"x"}});
        assert!(!said_nothing(&format!("{hooks}{user}\n")));
        // A partial message, a hook inside a turn, another system event, an
        // event of a type not named: evidence, kept (Astra's review).
        let partial = serde_json::json!({"type":"stream_event","event":{"type":"content_block_delta",
            "delta":{"type":"text_delta","text":"half a reply"}}});
        assert!(!said_nothing(&format!("{hooks}{partial}\n")));
        assert!(!said_nothing(
            &(hooks.clone() + &hook("hook_started", "UserPromptSubmit"))
        ));
        let other = serde_json::json!({"type":"system","subtype":"compact_boundary"});
        assert!(!said_nothing(&format!("{hooks}{other}\n")));
        assert!(!said_nothing(&(hooks.clone() + "{\"type\":\"foo\"}\n")));
        // Bytes that are not all events are evidence, kept as they are.
        assert!(!said_nothing(&(hooks.clone() + "Error: crashed\n")));
        assert!(!said_nothing(&(hooks + "{\"no_type\":1}\n")));
        assert!(!said_nothing("plain words\n"));
        assert!(!said_nothing(""));
        assert!(!said_nothing("\n  \n"));
    }

    fn init() -> String {
        format!(
            "{}\n",
            serde_json::json!({"type":"system","subtype":"init","session_id":SESSION,"model":"m"})
        )
    }

    fn assistant(tokens: u64) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type":"assistant","parent_tool_use_id":null,"message":{
                "usage":{"input_tokens":tokens,"cache_read_input_tokens":0,
                         "cache_creation_input_tokens":0,"output_tokens":0}}})
        )
    }

    fn result(window: u64) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type":"result","subtype":"success",
                "usage":{"input_tokens":999_999},
                "modelUsage":{"m":{"contextWindow":window},"small":{"contextWindow":window*9}}})
        )
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn a_turn_has_ended_only_once_a_result_follows_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        let mut reader = ReportReader::new(path.clone(), SESSION.to_owned());
        assert!(
            !reader.advance().unwrap().idle_since(0),
            "nothing written yet"
        );
        append(&path, &init());
        append(&path, &assistant(10));
        assert!(!reader.advance().unwrap().idle_since(0), "a turn under way");
        // Half a result line is not a result.
        let whole = result(1_000);
        append(&path, &whole[..whole.len() / 2]);
        assert!(!reader.advance().unwrap().idle_since(0));
        append(&path, &whole[whole.len() / 2..]);
        let turns = reader.advance().unwrap().clone();
        assert!(turns.idle_since(0));
        assert_eq!(turns.occupancy, 10, "the call's usage, not the turn's sum");
        assert_eq!(turns.window, Some(1_000), "the run's model's window");
        let written_at = reader.position();
        assert!(
            !reader.advance().unwrap().idle_since(written_at),
            "the write's turn has not ended"
        );
        append(&path, &assistant(20));
        append(
            &path,
            &format!("{}\n", serde_json::json!({"type":"system","subtype":"x"})),
        );
        assert!(!reader.advance().unwrap().idle_since(written_at));
        append(&path, &result(1_000));
        assert!(reader.advance().unwrap().idle_since(written_at));
    }

    #[test]
    fn another_sessions_report_counts_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        append(
            &path,
            &format!(
                "{}\n",
                serde_json::json!({"type":"system","subtype":"init","session_id":"other"})
            ),
        );
        append(&path, &result(1_000));
        let mut reader = ReportReader::new(path.clone(), SESSION.to_owned());
        assert!(!reader.advance().unwrap().idle_since(0));
        // The script truncates the report as its agent starts.
        std::fs::write(&path, init()).unwrap();
        assert!(!reader.advance().unwrap().idle_since(0));
        append(&path, &result(1_000));
        assert!(reader.advance().unwrap().idle_since(0));
    }

    #[test]
    fn the_context_is_over_at_its_share_of_the_window_or_once_compacted() {
        let mut turns = Turns {
            started: true,
            occupancy: 900,
            window: Some(1_000),
            ..Turns::default()
        };
        assert!(!turns.over(90), "at the share is not past it");
        turns.occupancy = 901;
        assert!(turns.over(90));
        assert!(!turns.over(100));
        turns.compacted = true;
        assert!(turns.over(100));
        assert!(!Turns::default().over(1), "no window known is not over");
    }

    #[test]
    fn presented_needs_the_text_and_then_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let nonce = "feed 0123abcd";
        let line = |value: serde_json::Value| format!("{value}\n");
        // Receipt, a tool's result holding the nonce, and a sidechain's
        // message are not presentation.
        append(
            &path,
            &line(
                serde_json::json!({"type":"queue-operation","operation":"enqueue",
            "content": nonce}),
            ),
        );
        append(
            &path,
            &line(serde_json::json!({"type":"user","message":{"content":[
            {"type":"tool_result","content": nonce}]}})),
        );
        append(
            &path,
            &line(serde_json::json!({"type":"user","isSidechain":true,
            "message":{"content": nonce}})),
        );
        append(
            &path,
            &line(serde_json::json!({"type":"assistant","message":{}})),
        );
        assert!(!presented(&path, 0, nonce).unwrap());
        let from = std::fs::metadata(&path).unwrap().len();
        append(
            &path,
            &line(serde_json::json!({"type":"user","message":{"content":[
            {"type":"text","text": format!("[{nonce}] news")}]}})),
        );
        assert!(!presented(&path, from, nonce).unwrap(), "not answered yet");
        append(
            &path,
            &line(serde_json::json!({"type":"assistant","message":{}})),
        );
        assert!(presented(&path, from, nonce).unwrap());
        assert!(!presented(&path, std::fs::metadata(&path).unwrap().len(), nonce).unwrap());
        // A failed API call's synthetic assistant line is no answer.
        let path = dir.path().join("e.jsonl");
        append(
            &path,
            &line(serde_json::json!({"type":"user","message":{"content":[
            {"type":"text","text": nonce}]}})),
        );
        append(
            &path,
            &line(
                serde_json::json!({"type":"assistant","isApiErrorMessage":true,
            "message":{"content":[{"type":"text","text":"API Error: overloaded"}]}}),
            ),
        );
        assert!(!presented(&path, 0, nonce).unwrap());
        // Read mid-turn: a queued command, then the answer.
        let path = dir.path().join("q.jsonl");
        append(
            &path,
            &line(serde_json::json!({"type":"attachment","attachment":{
            "type":"queued_command","prompt":[{"type":"text","text": nonce}]}})),
        );
        append(
            &path,
            &line(serde_json::json!({"type":"assistant","message":{}})),
        );
        assert!(presented(&path, 0, nonce).unwrap());
        assert!(!presented(&dir.path().join("none"), 0, nonce).unwrap());
    }

    #[test]
    fn the_last_result_is_read_from_a_stream() {
        let stream = format!("{}{}{}", init(), assistant(1), result(7));
        assert_eq!(last_result(&stream).unwrap()["type"], "result");
        let one = r#"{"type":"result","result":"done"}"#;
        assert_eq!(last_result(one).unwrap()["result"], "done");
        assert!(last_result("").is_none());
    }
}
