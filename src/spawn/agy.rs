//! The Antigravity CLI (`agy`) as a zooid's agent: the pure parts.
//!
//! agy reads its MCP servers, hooks, rules and conversations from
//! `$HOME/.gemini`, always, and no variable moves it: `--settings` refuses
//! `mcpServers` and `hooks`, and a workspace's `.agents/` would be written
//! into the zooid's working tree. So an agy zooid runs with a home of its
//! own ([`prepare_home`]): spawn writes its `.gemini/config`, links the
//! login, and links every other entry of the real home, so `~` still finds
//! the zooid's tools. The host's own `~/.gemini` (the rules, MCP server and
//! conversations of an interactive agy there) is never read or written by a zooid.
//!
//! agy compacts a conversation at a token threshold that cannot be
//! switched off; spawn sets it to the whole window ([`COMPACT_AT`]), and a
//! context ends where agy shows that its window is used up: at its first
//! compaction, or when agy reports the context full or its compaction
//! failed ([`context_fill`]). Then the next run of the same zooid wakes
//! fresh into the cover. Nothing forecasts that end: until 5 Dec 2026 a
//! limit from the largest step and output seen (388,170 of 512,000 tokens)
//! ended contexts early, and JP found that both too much and unneeded
//! (#general, 5 Dec 2026, 04:17 UTC).
//!
//! agy 1.5.24 gives hooks.json no compaction event: `agy plugin validate`
//! names its events as SessionStart, PreInvocation, PostInvocation, Stop,
//! PreToolUse and PostToolUse, and ignores PreCompact, OnCompaction,
//! Compaction and PostCompact (probed on sky, 5 Dec 2026). So a compaction
//! is seen in the transcript, by the hooks that run after it. agy writes it
//! as its own record, `"type":"CHECKPOINT"`, whose content begins "# Resuming
//! from a compaction", before the first model call that runs on the summary,
//! and keeps every record before it. Observed once on sky: conversation
//! da37f211 (26 Nov 2026, 12:13:14 UTC, agy's own `~/.gemini`), step 156 on
//! line 157 of its transcript, between call 149, which read 500,424 tokens,
//! and call 157, which read 22,233. A call that reads less than the call
//! before it is read as a compaction too, in case the record changes; that
//! fall was the only one in 12,954 calls of 326 transcripts on sky.
//!
//! Whether the record is on disk before the PreInvocation hook of the first
//! call on the summary runs is not known (no live run was watched). If it
//! is, that hook ends the run and no call runs on the summary. If not, that
//! call runs, PreToolUse refuses its tools, and PreInvocation ends the run
//! before another model call: one call runs on the summary, as with the
//! fall alone.
//!
//! A full context or a failed compaction was never observed. It is read
//! from errors whose text agy's binary holds ([`reports_context_full`]),
//! in error records and in agy's own result, never in a tool's output.
//!
//! Only the context's own part of its transcript is judged: a conversation
//! continued from an earlier context is read from the byte it held at
//! launch ([`read_context_fill`]), so nothing from before decides this one.
//! Whether a conversation may be continued at all reads it whole.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};

/// `AGY_CLI_AUTO_COMPACT_OVERRIDE` for every agy zooid: compact only when
/// the model's whole window is full. The first compaction ends the context.
pub const COMPACT_AT: &str = "100%";

/// The window an agy zooid's cover is sized for, in tokens, when nothing
/// else names one: Gemini 4 Neon's, as Google states it (512K; the smaller
/// reading, 512,000). `SPAWN_AGY_WINDOW` overrides it. A context ends where
/// agy shows its window used up, not at a share of this.
pub const DEFAULT_WINDOW: u64 = 512_000;

/// The home directory's entry an agy zooid gets its own copy of.
pub const GEMINI_DIR: &str = ".gemini";

/// The login file, relative to a home.
pub const TOKEN_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token";

/// The unified file-storage login file (`agy 1.5.32+` with
/// `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`), relative to a home.
pub const UNIFIED_TOKEN_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token-unified";

/// Marker file written beside [`UNIFIED_TOKEN_FILE`] when unified file storage
/// is active; `agy` reads [`UNIFIED_TOKEN_FILE`] when this sibling exists and
/// [`TOKEN_FILE`] otherwise.
pub const UNIFIED_SESSION_FILE: &str =
    ".gemini/antigravity-cli/antigravity-oauth-token-unified-session";

const TOKEN_FILE_NAME: &str = "antigravity-oauth-token";
const UNIFIED_TOKEN_FILE_NAME: &str = "antigravity-oauth-token-unified";
const UNIFIED_SESSION_FILE_NAME: &str = "antigravity-oauth-token-unified-session";

/// Resolve the host's configured agy token path (`LaunchConfig::agy_token`) to
/// the existing login file, accepting both the legacy `antigravity-oauth-token`
/// filename and `agy 1.5.32`'s `antigravity-oauth-token-unified` filename.
///
/// When `configured` names the default `antigravity-oauth-token` path:
/// 1. If sibling `antigravity-oauth-token-unified` and its session marker
///    `antigravity-oauth-token-unified-session` both exist as files, prefer
///    the unified file (matching `agy` itself and avoiding overwriting any
///    manual symlink at the legacy name on refresh adoption).
/// 2. Otherwise use `configured` if it exists as a file.
/// 3. Otherwise fall back to sibling `antigravity-oauth-token-unified` if it
///    exists as a file.
///
/// Custom `SPAWN_AGY_TOKEN` paths with any other filename are checked verbatim.
pub fn resolve_token(configured: &Path) -> Option<PathBuf> {
    if configured.file_name() == Some(OsStr::new(TOKEN_FILE_NAME)) {
        let unified = configured.with_file_name(UNIFIED_TOKEN_FILE_NAME);
        let session = configured.with_file_name(UNIFIED_SESSION_FILE_NAME);
        if unified.is_file() && session.is_file() {
            return Some(unified);
        }
        if configured.is_file() {
            return Some(configured.to_path_buf());
        }
        if unified.is_file() {
            return Some(unified);
        }
        return None;
    }
    configured.is_file().then(|| configured.to_path_buf())
}

/// Human-readable description of the missing agy login path(s) for error
/// messages. Names paths only, never credential contents.
pub fn missing_token_description(configured: &Path) -> String {
    if configured.file_name() == Some(OsStr::new(TOKEN_FILE_NAME)) {
        format!(
            "{} (or {})",
            configured.display(),
            configured.with_file_name(UNIFIED_TOKEN_FILE_NAME).display()
        )
    } else {
        configured.display().to_string()
    }
}

fn unified_session_for(token: &Path) -> Option<PathBuf> {
    (token.file_name() == Some(OsStr::new(UNIFIED_TOKEN_FILE_NAME)))
        .then(|| token.with_file_name(UNIFIED_SESSION_FILE_NAME))
        .filter(|path| path.is_file())
}

/// What agy printed for one print-mode run (`--output-format json`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgyResult {
    pub conversation_id: Option<String>,
    /// `SUCCESS` or `ERROR`.
    pub status: Option<String>,
    pub response: Option<String>,
    pub error: Option<String>,
    pub finished_reason: Option<String>,
    pub usage: super::Usage,
    pub thinking_tokens: Option<u64>,
}

/// agy's result object. A conversation id that is empty, or not a plain
/// name, is none: it is used as a directory name and a `--conversation`
/// argument. `None` when the bytes are not agy's result. The output of a
/// stream-json run, one event per line and a result event after each turn,
/// is read by its last result event: the run's last reply.
pub fn agy_result(bytes: &[u8]) -> Option<AgyResult> {
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(value) => one_result(value),
        Err(_) => bytes
            .split(|&byte| byte == b'\n')
            .rev()
            .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
            .find(|value| value.get("event").is_some_and(|event| event == "result"))
            .and_then(one_result),
    }
}

/// One stream-json user event: what the feeder writes for each input.
pub fn user_event(text: &str) -> String {
    let event = serde_json::json!({ "event": "user", "message": { "content": text } });
    format!("{event}\n")
}

fn one_result(value: serde_json::Value) -> Option<AgyResult> {
    // stream-json wraps the same object as {"event":"result","result":{..}}.
    let value = match value.get("event") {
        Some(event) if event == "result" => value.get("result")?.clone(),
        _ => value,
    };
    value.get("status")?;
    let text = |field: &str| value[field].as_str().map(str::to_owned);
    let usage = &value["usage"];
    let count = |field: &str| usage[field].as_u64();
    Some(AgyResult {
        conversation_id: text("conversation_id").filter(|id| plain_id(id)),
        status: text("status"),
        response: text("response"),
        error: text("error").filter(|error| !error.is_empty()),
        finished_reason: text("finished_reason"),
        usage: super::Usage {
            // agy counts cache reads apart from input; the run's input is
            // both, as vibe's and claude's are.
            input_tokens: match (count("input_tokens"), count("cache_read_tokens")) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
            },
            cached_input_tokens: count("cache_read_tokens"),
            output_tokens: count("output_tokens"),
            total_tokens: count("total_tokens"),
            cost_usd: None,
        },
        thinking_tokens: count("thinking_tokens"),
    })
}

/// What one complete line of a fed agy's stream-json output says about the
/// conversation it runs in. agy names it in an `init` event
/// (`{"event":"init","conversation_id":..}`), the first it writes, before
/// any turn; a `result` event ends a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StreamStart {
    /// The `init` event, with a plain conversation id ([`plain_id`]).
    Init(String),
    /// An `init` event without a plain conversation id.
    Unnamed,
    /// A turn's `result` event.
    Result,
    /// Any other line.
    Other,
}

pub(crate) fn stream_start(line: &[u8]) -> StreamStart {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return StreamStart::Other;
    };
    match value.get("event").and_then(|event| event.as_str()) {
        Some("init") => match value.get("conversation_id").and_then(|id| id.as_str()) {
            Some(id) if plain_id(id) => StreamStart::Init(id.to_owned()),
            _ => StreamStart::Unnamed,
        },
        Some("result") => StreamStart::Result,
        _ => StreamStart::Other,
    }
}

/// The conversation id of an agy report that contains only a single
/// stream-json `init` event and no other output. Anything else (a second
/// event, a `step_update`, a `result`, plain text, malformed JSON, or an
/// unusable conversation id) returns `None`.
pub fn init_only_conversation(report: &str) -> Option<String> {
    let mut lines = report.lines().filter(|line| !line.trim().is_empty());
    let line = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    match stream_start(line.as_bytes()) {
        StreamStart::Init(conversation) => Some(conversation),
        _ => None,
    }
}

/// A conversation id spawn may use as a path component and an argument.
pub fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// One model call in a transcript: its step and how much context it read,
/// uncached and cache-read together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    pub step: u64,
    pub occupancy: u64,
}

/// The model calls of an agy `transcript_full.jsonl`, in step order: every
/// `PLANNER_RESPONSE` that carries `input_tokens`. Lines that are not JSON
/// (a record still being written) are skipped.
pub fn calls<L: AsRef<str>>(lines: impl IntoIterator<Item = L>) -> Vec<Call> {
    let mut calls: Vec<Call> = lines
        .into_iter()
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line.as_ref()).ok()?;
            planner_call(&value)
        })
        .collect();
    calls.sort_by_key(|call| call.step);
    calls
}

fn planner_call(value: &serde_json::Value) -> Option<Call> {
    if value["type"] != "PLANNER_RESPONSE" {
        return None;
    }
    let input = value["input_tokens"].as_u64()?;
    let step = match &value["step_index"] {
        serde_json::Value::String(text) => text.trim().parse().ok()?,
        other => other.as_u64()?,
    };
    Some(Call {
        step,
        occupancy: input + value["cache_read_tokens"].as_u64().unwrap_or(0),
    })
}

/// The texts of agy's errors that say a context does not fit its window, or
/// that compacting it failed, as agy 1.5.24's binary holds them (sky, 5 Dec
/// 2026): a step that "could not fit in the available context limit", "agent
/// max token limit error: truncation without checkpoint", and the model
/// API's "the input token count (N) exceeds the maximum number of tokens
/// allowed (M)". None has been seen in a transcript or a result. Matched
/// without regard to case.
pub const CONTEXT_FULL_TEXTS: [&str; 3] = [
    "could not fit in the available context limit",
    "agent max token limit error",
    "exceeds the maximum number of tokens allowed",
];

/// Whether an error agy wrote says the context does not fit its window, or
/// its compaction failed ([`CONTEXT_FULL_TEXTS`]). Any other error (a
/// transport error, a capacity error, a failed tool) says nothing of the
/// context.
pub fn reports_context_full(error: &str) -> bool {
    let error = error.to_lowercase();
    CONTEXT_FULL_TEXTS.iter().any(|text| error.contains(text))
}

/// Where a zooid's context stands, from its part of the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFill {
    /// The context of the latest call, in tokens; 0 before the first.
    pub occupancy: u64,
    /// agy summarised the conversation: it wrote a `CHECKPOINT` record, or a
    /// model call read less context than the call before it. Seen once the
    /// record is written, or on the first call that runs on the summary;
    /// never before the summary exists.
    pub compacted: bool,
    /// agy reported the context full, or its compaction failed: an
    /// `ERROR_MESSAGE` record whose error [`reports_context_full`]. A tool's
    /// error or output is not read for it.
    pub context_full: bool,
}

impl ContextFill {
    /// The context is over: no more tool calls, and no more model calls.
    pub fn over(&self) -> bool {
        self.compacted || self.context_full
    }
}

/// [`ContextFill`] from the lines of a context's part of an agy
/// `transcript_full.jsonl`. Lines that are not JSON are skipped. `None` when
/// they hold no model call and no end: nothing to judge yet. Measured only
/// from what agy wrote: nothing estimates characters, and nothing forecasts
/// the next step.
pub fn context_fill<L: AsRef<str>>(lines: impl IntoIterator<Item = L>) -> Option<ContextFill> {
    let mut calls = Vec::new();
    let mut checkpoint = false;
    let mut context_full = false;
    for line in lines {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.as_ref()) else {
            continue;
        };
        match value["type"].as_str() {
            Some("CHECKPOINT") => checkpoint = true,
            Some("ERROR_MESSAGE")
                if value["source"] != "MODEL"
                    && value["error"].as_str().is_some_and(reports_context_full) =>
            {
                context_full = true
            }
            _ => calls.extend(planner_call(&value)),
        }
    }
    calls.sort_by_key(|call| call.step);
    let fell = calls
        .windows(2)
        .any(|pair| pair[1].occupancy < pair[0].occupancy);
    (!calls.is_empty() || checkpoint || context_full).then(|| ContextFill {
        occupancy: calls.last().map_or(0, |call| call.occupancy),
        compacted: checkpoint || fell,
        context_full,
    })
}

/// What an agy transcript shows about how its turns ended
/// ([`turn_evidence`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnEvidence {
    /// The context-limit hook ended a turn: a `SYSTEM_SDK` `ERROR_MESSAGE`
    /// step whose error begins with [`CONTEXT_LIMIT_MARKER`], what agy writes
    /// for the PreInvocation hook's terminate (runs 8118a74c and e90ba275,
    /// 3 Dec 2026). A PreToolUse deny alone ends no turn and does not count.
    pub hook_ended_turn: bool,
    /// Background tasks it started that had not reported back by the
    /// transcript's end, by task id: a `GENERIC` step saying "Tool is running
    /// as a background task with task id: <id>", and no later
    /// `SYSTEM_MESSAGE` from `sender=<id>`. Read from agy 1.5.x transcripts
    /// on sky (3 Dec 2026); a completion the hook kept from being delivered
    /// is not in the transcript, so such a task counts as unfinished here.
    pub unfinished_tasks: Vec<String>,
}

const BACKGROUND_TASK: &str = "Tool is running as a background task with task id: ";

/// [`TurnEvidence`] from the lines of an agy `transcript_full.jsonl`. Lines
/// that are not JSON are skipped.
pub fn turn_evidence<L: AsRef<str>>(lines: impl IntoIterator<Item = L>) -> TurnEvidence {
    let mut evidence = TurnEvidence::default();
    for line in lines {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.as_ref()) else {
            continue;
        };
        let content = value["content"].as_str().unwrap_or("");
        match value["type"].as_str() {
            Some("ERROR_MESSAGE")
                if value["source"] == "SYSTEM_SDK"
                    && value["error"]
                        .as_str()
                        .is_some_and(|error| error.starts_with(CONTEXT_LIMIT_MARKER)) =>
            {
                evidence.hook_ended_turn = true;
            }
            Some("GENERIC") => {
                if let Some(rest) = content.split_once(BACKGROUND_TASK).map(|(_, rest)| rest) {
                    let id: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
                    if !id.is_empty() && !evidence.unfinished_tasks.contains(&id) {
                        evidence.unfinished_tasks.push(id);
                    }
                }
            }
            Some("SYSTEM_MESSAGE") => evidence.unfinished_tasks.retain(|id| {
                !content
                    .split("sender=")
                    .skip(1)
                    .any(|sender| sender.split_whitespace().next() == Some(id.as_str()))
            }),
            _ => {}
        }
    }
    evidence
}

/// How every message that ends a context begins. The PreInvocation hook
/// ends the turn with it ([`hook_answer`]), agy writes it as its result's
/// error and exits 3 (agy 1.5.20, probed on sky 29 Nov 2026), and settlement
/// reads that error as the enforcer's own record that it ended the context
/// ([`ended_by_limit`]). The text is kept from when a forecast limit ended
/// contexts, so the records of those runs read alike. Change it in one
/// place only.
pub const CONTEXT_LIMIT_MARKER: &str = "zooid context limit:";

/// What the zooid is told when its context is over, as the reason a tool call
/// is refused. Running out of context is not a goodbye: nothing is asked of
/// it, and its next context reads what this one did from the archive. Each
/// reason begins with [`CONTEXT_LIMIT_MARKER`]: the hook ended the context
/// either way, and settlement tells why from the transcript, not from this
/// text.
pub fn context_over_reason(fill: &ContextFill) -> String {
    let why = if fill.compacted {
        format!(
            "agy summarised this conversation (its latest call read {} tokens): this context \
             ends here, because a context is never summarised.",
            fill.occupancy
        )
    } else {
        format!(
            "agy found this context full, or could not summarise it (it held {} tokens at its \
             latest call): this context ends here.",
            fill.occupancy
        )
    };
    format!(
        "{CONTEXT_LIMIT_MARKER} {why} No more tool calls will run, and nothing more is asked of \
         you. Your next context starts fresh, with this conversation in the Archive to read as \
         much of as it needs."
    )
}

/// Whether agy's own result says its context ended: its error begins with
/// [`CONTEXT_LIMIT_MARKER`] (the hook ended it), or agy reports the context
/// full or its compaction failed ([`reports_context_full`]). Only a result
/// agy wrote counts; any other error is the provider's or the zooid's. An
/// interrupted result is the stop's, not the context's: agy stopped after
/// the hook ended a turn writes the hook's error again with
/// `finished_reason` `interrupted` (run e790ebeb, 2 Dec 2026), while the
/// hook's own end says `error` (agy 1.5.20, 29 Nov 2026).
pub fn ended_by_limit(result: &AgyResult) -> bool {
    result.status.as_deref() == Some("ERROR")
        && result.finished_reason.as_deref() != Some("interrupted")
        && result.error.as_deref().is_some_and(|error| {
            error.starts_with(CONTEXT_LIMIT_MARKER) || reports_context_full(error)
        })
}

/// Whether agy's own result reports the context full or its compaction
/// failed: an [`ended_by_limit`] end that is agy's, not the hook's.
pub fn result_context_full(result: &AgyResult) -> bool {
    ended_by_limit(result)
        && result
            .error
            .as_deref()
            .is_some_and(|error| !error.starts_with(CONTEXT_LIMIT_MARKER))
}

/// Whether agy's result reports a provider-level error (quota/rate limit,
/// auth/login expired, or service unavailable), distinct from context-limit
/// ends and ordinary tool/task errors.
pub fn result_provider_error(result: &AgyResult) -> Option<String> {
    if ended_by_limit(result) || result_context_full(result) {
        return None;
    }
    if result.status.as_deref() != Some("ERROR") {
        return None;
    }
    let error = result.error.as_deref()?;
    super::hosted::classify_provider_error_text("agy", error)
}

/// The zooid's own MCP server(s), as agy's `mcp_config.json`: its unit script
/// run as `mcp` (for primary `"faculties"`) and `mcp <server>` for each
/// additional workspace. A cold first call can take long; agy's timeout is per call.
pub fn mcp_config_with_servers(script: &Path, extra_servers: &[&str]) -> String {
    let mut servers = serde_json::Map::new();
    servers.insert(
        "faculties".to_owned(),
        serde_json::json!({
            "command": "/bin/bash",
            "args": [script.display().to_string(), "mcp"],
            "timeoutSeconds": 3600,
        }),
    );
    for server in extra_servers {
        servers.insert(
            (*server).to_owned(),
            serde_json::json!({
                "command": "/bin/bash",
                "args": [script.display().to_string(), "mcp", *server],
                "timeoutSeconds": 3600,
            }),
        );
    }
    let config = serde_json::json!({ "mcpServers": servers });
    format!("{config:#}\n")
}

/// The zooid's own MCP server, as agy's `mcp_config.json`: its unit script
/// run as `mcp`. A cold first call can take long; agy's timeout is per call.
pub fn mcp_config(script: &Path) -> String {
    mcp_config_with_servers(script, &[])
}

/// The session-only settings (`--settings`): the workdir is trusted, so
/// print mode never stops to ask.
pub fn settings(workdir: &Path) -> String {
    let settings = serde_json::json!({
        "trustedWorkspaces": [workdir.display().to_string()],
    });
    format!("{settings}\n")
}

/// Make `home` an agy zooid's home: `.gemini/config` holding only what
/// spawn wrote (`mcp_config.json`, `hooks.json`), the login linked from
/// `token`, so a refresh one agy writes is the one every agy here reads
/// (agy's own refresh replaces the link with a file; see [`link_login`]),
/// and every entry of `real` except `.gemini` linked, so the zooid's shell
/// finds `~/.cargo`, `~/.gitconfig` and the rest. What agy keeps in the
/// home (conversations, logs) stays from run to run, so a later run can
/// resume a conversation. An existing entry that is not a link is left as
/// it is: something wrote it there, and spawn does not delete it.
pub fn prepare_home(
    home: &Path,
    real: &Path,
    token: Option<&Path>,
    mcp: &str,
    hooks: &str,
) -> Result<()> {
    let config = home.join(GEMINI_DIR).join("config");
    std::fs::create_dir_all(&config).with_context(|| format!("create {}", config.display()))?;
    for (name, text) in [("mcp_config.json", mcp), ("hooks.json", hooks)] {
        let path = config.join(name);
        std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
    }
    if let Some(configured) = token {
        let legacy_link = home.join(TOKEN_FILE);
        if let Some(parent) = legacy_link.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let unified_link = home.join(UNIFIED_TOKEN_FILE);
        let session_link = home.join(UNIFIED_SESSION_FILE);
        let resolved = resolve_token(configured);
        let unified_session = resolved.as_deref().and_then(unified_session_for);
        if let (Some(target), Some(session)) = (resolved.as_deref(), unified_session.as_deref()) {
            link_login(&unified_link, target, configured)?;
            link_session_marker(&session_link, session)?;
            link_login(&legacy_link, target, configured)?;
        } else {
            let own_unified = std::fs::symlink_metadata(&unified_link)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false);
            let own_legacy = std::fs::symlink_metadata(&legacy_link)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false);
            if resolved.is_none()
                && own_unified
                && !own_legacy
                && configured.file_name() == Some(OsStr::new(TOKEN_FILE_NAME))
            {
                let unified_target = configured.with_file_name(UNIFIED_TOKEN_FILE_NAME);
                link_login(&unified_link, &unified_target, configured)?;
                link_login(&legacy_link, &unified_target, configured)?;
            } else {
                let target = resolved.as_deref().unwrap_or(configured);
                link_login(&legacy_link, target, configured)?;
                if own_unified {
                    link_login(&unified_link, target, configured)?;
                }
            }
            if let Ok(meta) = std::fs::symlink_metadata(&unified_link) {
                if meta.file_type().is_symlink() && !unified_link.exists() {
                    std::fs::remove_file(&unified_link)
                        .with_context(|| format!("remove dangling {}", unified_link.display()))?;
                }
            }
            match std::fs::symlink_metadata(&session_link) {
                Ok(meta)
                    if meta.file_type().is_symlink()
                        || (meta.file_type().is_file() && meta.len() == 0) =>
                {
                    std::fs::remove_file(&session_link)
                        .with_context(|| format!("remove stale {}", session_link.display()))?;
                }
                Ok(_) => bail!(
                    "{} exists and is not an empty session marker or link; spawn does not replace it",
                    session_link.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("inspect {}", session_link.display()))
                }
            }
        }
    }
    link_entries(real, home, home)?;
    Ok(())
}

/// Link every entry of `real` into `into`, except `.gemini` at the top. An
/// entry that holds the home (`~/.local` holds `~/.local/state/spawn/...`)
/// becomes a real directory whose own entries are linked the same way, so
/// the home never contains a link to itself and `~/.local/bin` still
/// resolves.
fn link_entries(real: &Path, into: &Path, home: &Path) -> Result<()> {
    for entry in std::fs::read_dir(real).with_context(|| format!("read {}", real.display()))? {
        let entry = entry.with_context(|| format!("read an entry of {}", real.display()))?;
        let name = entry.file_name();
        let source = entry.path();
        if into == home && name == GEMINI_DIR || source == home {
            continue;
        }
        let link = into.join(&name);
        if home.starts_with(&source) {
            match std::fs::symlink_metadata(&link) {
                Ok(meta) if meta.file_type().is_symlink() => std::fs::remove_file(&link)
                    .with_context(|| format!("replace {}", link.display()))?,
                _ => {}
            }
            std::fs::create_dir_all(&link).with_context(|| format!("create {}", link.display()))?;
            link_entries(&source, &link, home)?;
            continue;
        }
        match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() => relink(&link, &source)?,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::os::unix::fs::symlink(&source, &link)
                    .with_context(|| format!("link {}", link.display()))?
            }
            Err(error) => return Err(error).with_context(|| format!("inspect {}", link.display())),
        }
    }
    Ok(())
}

/// Link the zooid's login at `link` to the host's shared `token`. agy
/// refreshes by writing a new file over the path, which turns the link into
/// a login of the zooid's own. That file is adopted, not refused: when it
/// is a login of the same account and newer than the shared one (by the
/// token's own expiry, or by modification time where either has none), it
/// becomes the shared login, and with no shared login it becomes it
/// regardless; then the link takes its place again. A file of another
/// account, or one that is not a login spawn can read, is refused and left
/// as it is. Messages name paths, never a login's account or contents.
fn link_login(link: &Path, token: &Path, configured: &Path) -> Result<()> {
    let not_logged_in = || {
        anyhow!(
            "agy is not logged in here: {} is not a file, so an agy zooid would be refused. \
             Nothing was started",
            missing_token_description(configured)
        )
    };
    let own = match std::fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() => None,
        Ok(meta) if meta.file_type().is_file() => Some(Login::read(link)?.ok_or_else(|| {
            anyhow!(
                "{} is not a link and not an agy login spawn can read; spawn does not replace it",
                link.display()
            )
        })?),
        Ok(_) => bail!(
            "{} exists and is neither a link nor a file; spawn does not replace it",
            link.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("inspect {}", link.display())),
    };
    let Some(own) = own else {
        if !token.is_file() {
            return Err(not_logged_in());
        }
        return relink(link, token);
    };
    match std::fs::symlink_metadata(token) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => install_login(token, &own)?,
        Err(error) => return Err(error).with_context(|| format!("inspect {}", token.display())),
        Ok(_) if !token.is_file() => return Err(not_logged_in()),
        Ok(_) => {
            let shared = Login::read(token)?.ok_or_else(|| {
                anyhow!(
                    "{} is not an agy login spawn can read, so the login at {} can't be \
                     compared with it; spawn replaces neither",
                    token.display(),
                    link.display()
                )
            })?;
            if shared.account != own.account {
                bail!(
                    "{} is a login of another account than {}; spawn does not replace it",
                    link.display(),
                    token.display()
                );
            }
            if own.newer_than(&shared) {
                install_login(token, &own)?;
            }
        }
    }
    swap_in_link(link, token)
}

/// An agy login as spawn compares it: whose it is and when it expires.
struct Login {
    account: String,
    expiry: Option<chrono::DateTime<chrono::FixedOffset>>,
    modified: Option<std::time::SystemTime>,
    bytes: Vec<u8>,
}

impl Login {
    /// The login in `path`, or `None` when its bytes are not an agy login
    /// with an account.
    fn read(path: &Path) -> Result<Option<Self>> {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let modified = std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok();
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return Ok(None);
        };
        let Some(token) = value.get("token").filter(|token| token.is_object()) else {
            return Ok(None);
        };
        let Some(account) = value
            .get("id_token_email")
            .and_then(|account| account.as_str())
            .filter(|account| !account.is_empty())
        else {
            return Ok(None);
        };
        let expiry = token
            .get("expiry")
            .and_then(|expiry| expiry.as_str())
            .and_then(|expiry| chrono::DateTime::parse_from_rfc3339(expiry).ok());
        Ok(Some(Self {
            account: account.to_owned(),
            expiry,
            modified,
            bytes,
        }))
    }

    fn newer_than(&self, other: &Self) -> bool {
        match (self.expiry, other.expiry) {
            (Some(own), Some(other)) => own > other,
            _ => self.modified > other.modified,
        }
    }
}

/// Replace `token` with `login`'s bytes in one rename, mode 600.
fn install_login(token: &Path, login: &Login) -> Result<()> {
    use std::io::Write;
    let dir = token
        .parent()
        .ok_or_else(|| anyhow!("{} has no directory", token.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut staged = tempfile::Builder::new()
        .prefix(".agy-login.")
        .tempfile_in(dir)
        .with_context(|| format!("stage a login in {}", dir.display()))?;
    staged
        .write_all(&login.bytes)
        .and_then(|()| staged.as_file().sync_all())
        .with_context(|| format!("stage a login in {}", dir.display()))?;
    staged
        .persist(token)
        .map_err(|error| error.error)
        .with_context(|| format!("replace {}", token.display()))?;
    Ok(())
}

/// Replace `link` with a link to `target` in one rename, so an agy reading
/// the path never finds it missing.
fn swap_in_link(link: &Path, target: &Path) -> Result<()> {
    let dir = link
        .parent()
        .ok_or_else(|| anyhow!("{} has no directory", link.display()))?;
    let mut attempt = 0u32;
    let staged = loop {
        let staged = dir.join(format!(".agy-login-link.{}.{attempt}", std::process::id()));
        match std::os::unix::fs::symlink(target, &staged) {
            Ok(()) => break staged,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 64 => {
                attempt += 1
            }
            Err(error) => {
                return Err(error).with_context(|| format!("stage a link in {}", dir.display()))
            }
        }
    };
    std::fs::rename(&staged, link).map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        anyhow::Error::from(error).context(format!("replace {}", link.display()))
    })
}

/// Link the 0-byte unified-session marker into the zooid's home. If `agy`
/// replaced it with an empty regular file, swap the symlink back in rather
/// than failing the next launch; a non-empty file is refused and left intact.
fn link_session_marker(link: &Path, target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() => relink(link, target),
        Ok(meta) if meta.file_type().is_file() && meta.len() == 0 => swap_in_link(link, target),
        Ok(_) => bail!(
            "{} exists and is not a link; spawn does not replace it",
            link.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(target, link)
                .with_context(|| format!("link {} to {}", link.display(), target.display()))
        }
        Err(error) => Err(error).with_context(|| format!("inspect {}", link.display())),
    }
}

fn relink(link: &Path, target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if std::fs::read_link(link).ok().as_deref() == Some(target) {
                return Ok(());
            }
            std::fs::remove_file(link).with_context(|| format!("replace {}", link.display()))?
        }
        Ok(_) => bail!(
            "{} exists and is not a link; spawn does not replace it",
            link.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("inspect {}", link.display())),
    }
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("link {} to {}", link.display(), target.display()))
}

/// A conversation's full transcript inside an agy home.
pub fn transcript(home: &Path, conversation: &str) -> Result<std::path::PathBuf> {
    if !plain_id(conversation) {
        bail!("conversation id {conversation:?} is not a plain name");
    }
    Ok(home
        .join(".gemini/antigravity-cli/brain")
        .join(conversation)
        .join(".system_generated/logs/transcript_full.jsonl"))
}

/// A conversation's SQLite database inside an agy home.
pub fn conversation_db(home: &Path, conversation: &str) -> Result<std::path::PathBuf> {
    if !plain_id(conversation) {
        bail!("conversation id {conversation:?} is not a plain name");
    }
    Ok(home
        .join(".gemini/antigravity-cli/conversations")
        .join(format!("{conversation}.db")))
}

/// Positive database check for an agy conversation that emitted only an `init`
/// event and left no transcript file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmptyConversation {
    /// Positive evidence: the database belongs uniquely to this conversation,
    /// has zero steps, zero `gen_metadata`, zero `executor_metadata`, zero
    /// `parent_references`, and zero `battle_mode_infos`, and the brain
    /// directory has no `.system_generated` artifacts.
    Confirmed,
    /// Positive or missing-evidence refusal: why the conversation cannot be
    /// treated as empty.
    NotEmpty(String),
}

/// Verify on a read-only private copy of `<home>/.gemini/antigravity-cli/conversations/<id>.db`
/// (including any SQLite WAL/SHM/journal sidecars, without mutating `home`)
/// that `conversation` recorded zero steps and zero generation metadata.
/// Fails closed (`Err` or `NotEmpty`) on any missing file, schema mismatch,
/// unexpected artifact, or sqlite3 failure.
pub fn verify_empty_conversation(home: &Path, conversation: &str) -> Result<EmptyConversation> {
    if !plain_id(conversation) {
        bail!("conversation id {conversation:?} is not a plain name");
    }
    let system_generated = home
        .join(".gemini/antigravity-cli/brain")
        .join(conversation)
        .join(".system_generated");
    if system_generated
        .try_exists()
        .with_context(|| format!("inspect {}", system_generated.display()))?
    {
        return Ok(EmptyConversation::NotEmpty(
            "its brain directory contains .system_generated artifacts".to_owned(),
        ));
    }
    let db = conversation_db(home, conversation)?;
    let meta = match std::fs::symlink_metadata(&db) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(EmptyConversation::NotEmpty(format!(
                "its conversation database {} is missing",
                db.display()
            )));
        }
        Err(error) => return Err(error).with_context(|| format!("inspect {}", db.display())),
    };
    if !meta.file_type().is_file() {
        return Ok(EmptyConversation::NotEmpty(format!(
            "its conversation database {} is not a regular file",
            db.display()
        )));
    }
    let staging = tempfile::TempDir::new().context("stage agy conversation database")?;
    let staged_db = staging.path().join("conversation.db");
    std::fs::copy(&db, &staged_db)
        .with_context(|| format!("copy {} to temporary staging", db.display()))?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut src_os = db.as_os_str().to_os_string();
        src_os.push(suffix);
        let src = PathBuf::from(src_os);
        match std::fs::symlink_metadata(&src) {
            Ok(sidecar) if sidecar.file_type().is_file() => {
                let dst = staging.path().join(format!("conversation.db{suffix}"));
                std::fs::copy(&src, &dst)
                    .with_context(|| format!("copy {} to temporary staging", src.display()))?;
            }
            Ok(_) => {
                return Ok(EmptyConversation::NotEmpty(format!(
                    "its database sidecar {} is not a regular file",
                    src.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", src.display()));
            }
        }
    }
    // `plain_id(conversation)` restricts characters to ASCII alphanumeric, `-`, `_`.
    let sql = format!(
        "SELECT \
         (SELECT COUNT(*) FROM trajectory_meta WHERE cascade_id = '{conversation}'), \
         (SELECT COUNT(*) FROM trajectory_meta), \
         (SELECT COUNT(*) FROM steps), \
         (SELECT COUNT(*) FROM gen_metadata), \
         (SELECT COUNT(*) FROM executor_metadata), \
         (SELECT COUNT(*) FROM parent_references), \
         (SELECT COUNT(*) FROM battle_mode_infos);"
    );
    let output = std::process::Command::new("sqlite3")
        .args(["-readonly", "-noheader", "-batch", "-bail"])
        .arg(&staged_db)
        .arg(&sql)
        .output()
        .context("run sqlite3 to inspect agy conversation database")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("sqlite3 exited with {}: {}", output.status, stderr.trim());
    }
    let stdout = String::from_utf8(output.stdout).context("decode sqlite3 output")?;
    let parts: Vec<u64> = stdout
        .trim()
        .split('|')
        .map(|part| part.parse::<u64>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("unexpected sqlite3 output {:?}", stdout.trim()))?;
    let [matching_meta, total_meta, steps, gen_metadata, executor_metadata, parent_references, battle_mode_infos] =
        parts.as_slice()
    else {
        bail!(
            "expected 7 counts from sqlite3, got {} ({:?})",
            parts.len(),
            stdout.trim()
        );
    };
    if *matching_meta != 1 || *total_meta != 1 {
        return Ok(EmptyConversation::NotEmpty(format!(
            "its database trajectory_meta does not uniquely match {conversation} \
             ({matching_meta} matching of {total_meta} row(s))"
        )));
    }
    if *steps != 0
        || *gen_metadata != 0
        || *executor_metadata != 0
        || *parent_references != 0
        || *battle_mode_infos != 0
    {
        return Ok(EmptyConversation::NotEmpty(format!(
            "its database is not empty (steps={steps}, gen_metadata={gen_metadata}, \
             executor_metadata={executor_metadata}, parent_references={parent_references}, \
             battle_mode_infos={battle_mode_infos})"
        )));
    }
    Ok(EmptyConversation::Confirmed)
}

/// The conversation whose transcript changed last in an agy home: the
/// running one, for a hook whose input names none.
pub fn latest_conversation(home: &Path) -> Result<Option<String>> {
    let brain = home.join(".gemini/antigravity-cli/brain");
    let entries = match std::fs::read_dir(&brain) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", brain.display())),
    };
    let mut latest = None;
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !plain_id(&name) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(transcript(home, &name)?) else {
            continue;
        };
        let modified = meta.modified().map_err(|error| anyhow!("{error}"))?;
        if latest.as_ref().is_none_or(|(at, _)| modified > *at) {
            latest = Some((modified, name));
        }
    }
    Ok(latest.map(|(_, name)| name))
}

/// Every conversation in an agy home whose transcript's modification time
/// `changed` accepts, sorted: the conversations a run wrote, for one that
/// recorded none.
pub fn conversations_changed_since(
    home: &Path,
    changed: impl Fn(std::time::SystemTime) -> bool,
) -> Result<Vec<String>> {
    let brain = home.join(".gemini/antigravity-cli/brain");
    let entries = match std::fs::read_dir(&brain) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", brain.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", brain.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !plain_id(&name) {
            continue;
        }
        let path = transcript(home, &name)?;
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        };
        let modified = meta
            .modified()
            .with_context(|| format!("read the modification time of {}", path.display()))?;
        if changed(modified) {
            found.push(name);
        }
    }
    found.sort();
    Ok(found)
}

/// Seconds agy gives one hook before it stops it: a cold pile read for the
/// inbox takes seconds.
pub const HOOK_TIMEOUT_SECS: u64 = 120;

/// The zooid's hooks, as agy's `hooks.json` (hook names mapping to their
/// events): its unit script run as `inbox agy-tool` before every tool call,
/// `inbox agy-invocation` before every model call and `inbox agy-stop` when
/// it would end, or `inbox agy-idle` when it is `fed`. PreToolUse takes a matcher and nests
/// its handlers; the other events list their handlers directly. `from` is
/// the byte the context's part of a continued conversation starts at (0 for
/// a fresh one), written into each hook's name as `agy-tool@<from>`, so the
/// hooks judge only this context ([`AgyHook::parse`]).
pub fn hooks_config(script: &Path, fed: bool, from: u64) -> String {
    let command = |hook: &str| {
        let hook = if from == 0 {
            hook.to_owned()
        } else {
            format!("{hook}@{from}")
        };
        format!(
            "/bin/bash {} inbox {hook}",
            super::shell_word(&script.display().to_string())
        )
    };
    let handler = |hook: &str| {
        serde_json::json!({
            "type": "command",
            "command": command(hook),
            "timeout": HOOK_TIMEOUT_SECS,
        })
    };
    let mut config = serde_json::json!({
        "zooid-context": {
            "PreToolUse": [{ "matcher": "*", "hooks": [handler("agy-tool")] }],
        },
        "zooid-inbox": {
            "PreInvocation": [handler("agy-invocation")],
            "Stop": [handler("agy-stop")],
        },
    });
    if fed {
        // A fed resident's turn ending is not its context ending: the feeder
        // brings news between turns, so a Stop that continued while any
        // message is unread would only spend the context's room on every
        // turn's end. Its Stop only stamps that the loop ended, and whether
        // every background task is done: the feeder writes only then.
        config["zooid-inbox"]["Stop"] = serde_json::json!([handler("agy-idle")]);
    }
    format!("{config:#}\n")
}

/// One of an agy zooid's hooks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgyHook {
    /// PreToolUse: refuses every tool call once the context is over.
    Tool,
    /// PreInvocation: before each model call, shows new unread messages;
    /// once the context is over, ends the run before that call, with
    /// [`CONTEXT_LIMIT_MARKER`].
    Invocation,
    /// Stop: continues once while messages are unread, as a claude zooid's
    /// Stop hook blocks; never once the context is over.
    Stop,
    /// A fed resident's Stop: stamps that agy's loop ended, and whether
    /// every background task is done ([`super::handoff::Handoff::stopped`]);
    /// answers nothing.
    Idle,
}

impl AgyHook {
    /// The hook a name stands for, and the byte its context's part of the
    /// transcript starts at ([`hooks_config`]): `agy-tool`, or
    /// `agy-tool@<from>`. A name with no `@` is a fresh context's, as every
    /// hook name was before the offset was written.
    pub fn parse(text: &str) -> Option<(Self, u64)> {
        let (name, from) = match text.split_once('@') {
            Some((name, from)) => (name, from.parse().ok()?),
            None => (text, 0),
        };
        let hook = match name {
            "agy-tool" => Self::Tool,
            "agy-invocation" => Self::Invocation,
            "agy-stop" => Self::Stop,
            "agy-idle" => Self::Idle,
            _ => return None,
        };
        Some((hook, from))
    }
}

/// What agy told the hook: the conversation, and for Stop whether this stop
/// already follows a continue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookInput {
    pub conversation: Option<String>,
    pub continuation_active: bool,
    /// Stop's `fullyIdle`: every background task is done too.
    pub fully_idle: bool,
}

pub fn hook_input(text: &str) -> Result<HookInput> {
    let value: serde_json::Value = serde_json::from_str(text)?;
    Ok(HookInput {
        conversation: value["conversationId"]
            .as_str()
            .filter(|id| plain_id(id))
            .map(str::to_owned),
        // agy's hook payloads are protojson, camelCase (its docs/hooks.md);
        // the snake_case spelling is read as well.
        continuation_active: value["continuationActive"]
            .as_bool()
            .or_else(|| value["continuation_active"].as_bool())
            .unwrap_or(false),
        fully_idle: value["fullyIdle"]
            .as_bool()
            .or_else(|| value["fully_idle"].as_bool())
            .unwrap_or(false),
    })
}

/// Where the conversation's context stands, read from its transcript in the
/// zooid's home, from byte `from` on: the context's own part of a continued
/// conversation (0 for a fresh one, or to judge the whole conversation).
/// `Ok(None)` when that part holds no model call and no end yet.
pub fn read_context_fill(
    home: &Path,
    conversation: Option<&str>,
    from: u64,
) -> Result<Option<ContextFill>> {
    let conversation = match conversation {
        Some(id) => id.to_owned(),
        None => match latest_conversation(home)? {
            Some(id) => id,
            None => return Ok(None),
        },
    };
    let path = transcript(home, &conversation)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    Ok(context_fill(own_part(&text, from).lines()))
}

/// The part of a transcript's text from byte `from` on; none when the text
/// is shorter, or `from` is not a character boundary.
pub fn own_part(text: &str, from: u64) -> &str {
    usize::try_from(from)
        .ok()
        .and_then(|from| text.get(from..))
        .unwrap_or("")
}

/// A hook's answer: the JSON agy reads from stdout, if any.
///
/// `fill` is where the conversation's context stands (none before its first
/// call, or when it could not be read: then nothing is ended and the caller
/// logs why). `inbox` answers the claude-shaped inbox hook it stands for:
/// PreInvocation is the post hook (new messages as context), Stop the stop
/// hook (a block becomes a continue).
pub fn hook_answer(
    hook: AgyHook,
    fill: Option<&ContextFill>,
    inbox: impl FnOnce() -> Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let over = fill.filter(|fill| fill.over());
    match hook {
        AgyHook::Tool => over.map(
            |fill| serde_json::json!({ "decision": "deny", "reason": context_over_reason(fill) }),
        ),
        AgyHook::Invocation => {
            if let Some(fill) = over {
                // The context ends before the next model call: no closing
                // reply is asked for, so none is spent, and no model call
                // runs on a summary after this one. The message is the
                // record settlement reads ([`ended_by_limit`]).
                return Some(serde_json::json!({
                    "injectSteps": [{ "errorMessage": { "userMessage": context_over_reason(fill) } }],
                    "terminationBehavior": "terminate",
                }));
            }
            let mut steps = Vec::new();
            if let Some(context) = inbox().and_then(|value| {
                value["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .map(str::to_owned)
            }) {
                steps.push(system_step(&context));
            }
            (!steps.is_empty()).then(|| serde_json::json!({ "injectSteps": steps }))
        }
        AgyHook::Stop => {
            if over.is_some() {
                return None;
            }
            let answer = inbox()?;
            (answer["decision"] == "block").then(|| {
                serde_json::json!({ "decision": "continue", "reason": answer["reason"].clone() })
            })
        }
        AgyHook::Idle => None,
    }
}

fn system_step(text: &str) -> serde_json::Value {
    serde_json::json!({ "systemMessage": { "systemMessage": text } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The steps of run e90ba275's end (conversation c0c43eb4, 3 Dec 2026),
    /// trimmed: a background task started, a finished one reported back, the
    /// hook denied a tool call and then ended the turn.
    #[test]
    fn turn_evidence_reads_the_hooks_end_and_unreported_background_tasks() {
        let lines = [
            r#"{"step_index":124,"source":"MODEL","type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: c-1/task-124\nTask Description: wait"}"#,
            r#"{"step_index":126,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=t sender=c-1/task-124 priority=P content=done"}"#,
            r#"{"step_index":146,"source":"MODEL","type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: c-1/task-146\nTask Description: wait"}"#,
            r#"{"step_index":148,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"[Message] timestamp=t sender=system priority=HIGH content=idle"}"#,
            r#"{"step_index":152,"source":"MODEL","type":"GENERIC","status":"ERROR","content":"x","error":"tool call denied by pre-tool hook: zooid context limit: your context holds 392375"}"#,
            "not json",
        ];
        let before_end = turn_evidence(lines);
        assert_eq!(
            before_end,
            TurnEvidence {
                hook_ended_turn: false,
                unfinished_tasks: vec!["c-1/task-146".to_owned()],
            },
            "a deny alone ends no turn"
        );
        let end = r#"{"step_index":153,"source":"SYSTEM_SDK","type":"ERROR_MESSAGE","status":"DONE","error":"zooid context limit: your context holds 392375 of 512000 tokens"}"#;
        let evidence = turn_evidence(lines.iter().copied().chain([end]));
        assert!(evidence.hook_ended_turn);
        assert_eq!(evidence.unfinished_tasks, ["c-1/task-146"]);
    }

    /// One planner record in agy 1.5.17's shape (keys as written on sky,
    /// 25 Nov 2026; the numbers are what matters).
    fn planner(step: u64, input: u64, cached: u64, output: u64) -> String {
        format!(
            r#"{{"step_index":{step},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T22:37:58Z","model":"gemini-4-neon-high","input_tokens":{input},"cache_read_tokens":{cached},"output_tokens":{output},"tool_calls":[]}}"#
        )
    }

    /// The calls of conversation de757c9f (sky, 25 and 26 Nov 2026), the
    /// fullest agy context on sky with no compaction: (step, occupancy).
    /// Its first twelve are its first hour; it passed 388,170 tokens (the
    /// old limit) at step 106 and ended at 505,786 of 512,000, never
    /// summarised.
    const DE757C9F: [(u64, u64); 46] = [
        (1, 11992),
        (5, 13641),
        (7, 13960),
        (10, 27005),
        (16, 80759),
        (26, 190561),
        (37, 293824),
        (45, 309745),
        (51, 324453),
        (56, 343310),
        (59, 345239),
        (63, 347270),
        (66, 353990),
        (70, 358285),
        (74, 363388),
        (78, 368298),
        (80, 369140),
        (83, 371792),
        (87, 374787),
        (89, 376407),
        (91, 377026),
        (95, 381044),
        (97, 381700),
        (99, 382091),
        (103, 385143),
        (106, 388858),
        (109, 395525),
        (113, 425153),
        (117, 437977),
        (121, 443015),
        (126, 451452),
        (130, 460687),
        (134, 468986),
        (138, 476718),
        (141, 479173),
        (144, 482380),
        (148, 485118),
        (151, 487195),
        (154, 490106),
        (157, 494160),
        (159, 495197),
        (163, 499981),
        (166, 502283),
        (169, 504128),
        (171, 505075),
        (174, 505786),
    ];

    /// The planner records of [`DE757C9F`], 1,000 tokens of each uncached.
    fn de757c9f() -> Vec<String> {
        DE757C9F
            .iter()
            .map(|&(step, occupancy)| planner(step, 1_000, occupancy - 1_000, 500))
            .collect()
    }

    /// The first hour of that conversation as written (input, cache read,
    /// output).
    const FIRST_HOUR: [(u64, u64, u64, u64); 12] = [
        (1, 11992, 0, 613),
        (5, 3706, 9935, 166),
        (7, 2230, 11730, 319),
        (10, 13044, 13961, 1101),
        (16, 53753, 27006, 1129),
        (26, 109801, 80760, 1218),
        (37, 103262, 190562, 566),
        (45, 15920, 293825, 406),
        (51, 14707, 309746, 464),
        (56, 18856, 324454, 1095),
        (59, 3978, 341261, 1537),
        (63, 2864, 344406, 1020),
    ];

    fn first_hour() -> Vec<String> {
        FIRST_HOUR
            .iter()
            .map(|(step, input, cached, output)| planner(*step, *input, *cached, *output))
            .collect()
    }

    #[test]
    fn occupancy_is_uncached_input_plus_cache_reads_in_step_order() {
        let mut lines = first_hour();
        lines.reverse();
        lines.push(r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"ERROR","error":"file does not exist","content":"x"}"#.to_owned());
        lines.push("{\"step_index\":64,\"source\":\"MO".to_owned());
        let calls = calls(&lines);
        assert_eq!(calls.len(), 12);
        assert_eq!(
            calls[0],
            Call {
                step: 1,
                occupancy: 11992,
            }
        );
        assert_eq!(calls[11].occupancy, 347_270);
        let read: Vec<(u64, u64)> = calls.iter().map(|c| (c.step, c.occupancy)).collect();
        assert_eq!(read, DE757C9F[..12]);
        // Uncached input is smaller than the cache read on most calls, so
        // input_tokens cannot already include the cache reads.
        assert!(FIRST_HOUR.iter().filter(|(_, i, c, _)| i < c).count() >= 7);
        // The same lines, unordered, read as the same context.
        let fill = context_fill(&lines).unwrap();
        assert_eq!(fill.occupancy, 347_270);
        assert!(!fill.over(), "{fill:?}");
        assert_eq!(context_fill(["not json"]), None);
    }

    /// Fixture (a): a context that grows past the old limit (388,170 at a
    /// 512,000 window) without being summarised is never over, call by
    /// call, up to 505,786 tokens; no hook refuses a tool or ends the run.
    #[test]
    fn growth_past_the_old_limit_never_ends_a_context() {
        let lines = de757c9f();
        let never = || -> Option<serde_json::Value> { None };
        for seen in 1..=lines.len() {
            let fill = context_fill(&lines[..seen]).unwrap();
            assert!(!fill.over(), "step {}: {fill:?}", DE757C9F[seen - 1].0);
            assert_eq!(hook_answer(AgyHook::Tool, Some(&fill), never), None);
            assert_eq!(hook_answer(AgyHook::Invocation, Some(&fill), never), None);
        }
        let last = context_fill(&lines).unwrap();
        assert_eq!(last.occupancy, 505_786);
        assert!(last.occupancy > 388_170);
        // A call that reads exactly as much as the one before is no fall.
        let held = [planner(1, 10_000, 0, 5), planner(2, 10_000, 0, 5)];
        assert!(!context_fill(&held).unwrap().over());
    }

    /// The records around the one compaction seen on sky: conversation
    /// da37f211 (26 Nov 2026), transcript lines 150, 157 and 158 (steps 149,
    /// 156 and 157), trimmed to their keys. Call 149 read 500,424 tokens;
    /// agy wrote the CHECKPOINT at 12:13:14Z; call 157, the first on the
    /// summary, read 22,233.
    const BEFORE_CHECKPOINT: &str = r#"{"step_index":149,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-26T12:12:52Z","model":"gemini-4-neon-high","input_tokens":6524,"cache_read_tokens":493900,"output_tokens":1314,"tool_calls":[]}"#;
    const CHECKPOINT: &str = r##"{"step_index":156,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-11-26T12:13:14Z","input_tokens":12639,"cache_read_tokens":500425,"output_tokens":4660,"content":"# Resuming from a compaction\n\nYou are continuing work on the task described above."}"##;
    const ON_SUMMARY: &str = r#"{"step_index":157,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-26T12:14:03Z","model":"gemini-4-neon-high","input_tokens":22233,"cache_read_tokens":0,"output_tokens":742,"tool_calls":[]}"#;

    /// The hooks' answers once a context is over: every tool refused, the
    /// run ended before the next model call with the marker settlement
    /// reads, no unread news read and no Stop continued. Returns the reason.
    fn ends_once(fill: &ContextFill) -> String {
        assert!(fill.over(), "{fill:?}");
        let never = || -> Option<serde_json::Value> { panic!("inbox read") };
        let denied = hook_answer(AgyHook::Tool, Some(fill), never).unwrap();
        assert_eq!(denied["decision"], "deny");
        let reason = denied["reason"].as_str().unwrap().to_owned();
        assert!(reason.starts_with(CONTEXT_LIMIT_MARKER), "{reason}");
        // Running out of context is not a goodbye: nothing asks for a
        // report or a closing reply.
        assert!(!reason.to_lowercase().contains("report"), "{reason}");
        assert!(!reason.contains("closing reply"), "{reason}");
        let stopped = hook_answer(AgyHook::Invocation, Some(fill), never).unwrap();
        assert_eq!(stopped["terminationBehavior"], "terminate", "{stopped}");
        let steps = stopped["injectSteps"].as_array().unwrap();
        assert_eq!(steps.len(), 1, "{stopped}");
        assert_eq!(steps[0]["errorMessage"]["userMessage"], reason.as_str());
        // agy writes it as its result's error, and settlement reads it as
        // the hook's end: the next context starts, once.
        let result = AgyResult {
            status: Some("ERROR".to_owned()),
            error: Some(reason.clone()),
            ..AgyResult::default()
        };
        assert!(ended_by_limit(&result));
        assert!(!result_context_full(&result));
        // A context that is over ends even with messages unread.
        let unread = || Some(serde_json::json!({"decision": "block", "reason": "unread"}));
        assert_eq!(hook_answer(AgyHook::Stop, Some(fill), unread), None);
        // The run's end is the marker agy writes into the transcript: read
        // once, as the end of this context's turn.
        let end = serde_json::json!({"step_index": 999, "source": "SYSTEM_SDK",
            "type": "ERROR_MESSAGE", "status": "DONE", "error": reason})
        .to_string();
        assert!(turn_evidence([end]).hook_ended_turn);
        reason
    }

    /// Fixture (b): the CHECKPOINT ends the context. Whether agy writes it
    /// before PreInvocation of call 157 is not known, so both are covered:
    /// with only the checkpoint on disk, the run ends before any call on the
    /// summary; with call 157 written too, its tools are refused and the run
    /// ends before call 158.
    #[test]
    fn a_compaction_ends_the_context_once() {
        let before = context_fill([BEFORE_CHECKPOINT]).unwrap();
        assert_eq!(before.occupancy, 500_424);
        assert!(!before.over(), "{before:?}");
        let never = || -> Option<serde_json::Value> { None };
        assert_eq!(hook_answer(AgyHook::Tool, Some(&before), never), None);
        assert_eq!(hook_answer(AgyHook::Invocation, Some(&before), never), None);

        let checkpoint = context_fill([BEFORE_CHECKPOINT, CHECKPOINT]).unwrap();
        assert!(
            checkpoint.compacted && !checkpoint.context_full,
            "{checkpoint:?}"
        );
        assert_eq!(checkpoint.occupancy, 500_424);
        let reason = ends_once(&checkpoint);
        assert!(reason.contains("summarised"), "{reason}");

        let on_summary = context_fill([BEFORE_CHECKPOINT, CHECKPOINT, ON_SUMMARY]).unwrap();
        assert_eq!(on_summary.occupancy, 22_233);
        let reason = ends_once(&on_summary);
        assert!(reason.contains("22233"), "{reason}");

        // The fall alone (a summary agy wrote no CHECKPOINT for) ends it the
        // same way, once the call on the summary is written.
        let fell = context_fill([BEFORE_CHECKPOINT, ON_SUMMARY]).unwrap();
        assert!(fell.compacted, "{fell:?}");
        ends_once(&fell);
        // Read whole, the real conversation is over from its checkpoint on.
        let mut whole = de757c9f();
        whole.extend([BEFORE_CHECKPOINT, CHECKPOINT, ON_SUMMARY].map(str::to_owned));
        assert!(context_fill(&whole).unwrap().compacted);
    }

    /// Fixture (c): a context agy reports full, or could not compact, ends
    /// once, as read from its error records or its result. None of these
    /// texts has been seen on sky; they are agy 1.5.24's own.
    #[test]
    fn a_full_context_or_a_failed_compaction_ends_the_context_once() {
        let error = |source: &str, error: &str| {
            serde_json::json!({"step_index": 160, "source": source, "type": "ERROR_MESSAGE",
                "status": "DONE", "error": error})
            .to_string()
        };
        for text in [
            "the most recent step (12) could not fit in the available context limit",
            "agent max token limit error: truncation without checkpoint",
            "API error (attempt 1): INVALID_ARGUMENT: The input token count (530000) exceeds the maximum number of tokens allowed (512000).",
        ] {
            assert!(reports_context_full(text), "{text}");
            for source in ["SYSTEM", "SYSTEM_SDK"] {
                let fill = context_fill([BEFORE_CHECKPOINT.to_owned(), error(source, text)]).unwrap();
                assert!(fill.context_full && !fill.compacted, "{fill:?}");
                let reason = ends_once(&fill);
                assert!(reason.contains("full"), "{reason}");
            }
            // Its result, when agy ends the turn itself.
            let result = AgyResult {
                status: Some("ERROR".to_owned()),
                error: Some(text.to_owned()),
                ..AgyResult::default()
            };
            assert!(ended_by_limit(&result) && result_context_full(&result));
            // An interrupt is not agy's own end.
            let interrupted = AgyResult {
                finished_reason: Some("interrupted".to_owned()),
                ..result.clone()
            };
            assert!(!ended_by_limit(&interrupted));
            // The same words from the model, or in a tool's error or output,
            // are no report.
            for record in [
                error("MODEL", text),
                serde_json::json!({"step_index": 161, "source": "MODEL", "type": "GENERIC",
                    "status": "ERROR", "error": text, "content": text})
                .to_string(),
            ] {
                let fill = context_fill([BEFORE_CHECKPOINT.to_owned(), record]).unwrap();
                assert!(!fill.over(), "{fill:?}");
            }
        }
        // A report with no call before it still ends the context.
        let alone = context_fill([error("SYSTEM", "agent max token limit error")]).unwrap();
        assert_eq!(alone.occupancy, 0);
        ends_once(&alone);
    }

    /// Fixture (d): ordinary failures end nothing: the capacity error agy
    /// retries (146 on sky), a tool's error (de757c9f step 170), a timeout,
    /// and results that failed for other reasons.
    #[test]
    fn ordinary_api_transport_and_tool_errors_do_not_end_a_context() {
        let capacity = r#"{"step_index":13,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","error":"API error (attempt 1): transport error (Unavailable, HTTP 503): No capacity available for model gemini-4-neon-high on the server: UNAVAILABLE (code 503): No capacity available for model gemini-4-neon-high on the server","created_at":"2026-12-03T16:51:34Z"}"#;
        let tool = r#"{"step_index":170,"source":"MODEL","type":"GENERIC","status":"ERROR","error":"attach maintained Memory collection: cannot read 1 selected foundation(s) of collection 121346486dee","created_at":"2026-11-26T05:42:45Z","content":"x"}"#;
        let timeout = r#"{"step_index":171,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","error":"API error (attempt 3): transport error (DeadlineExceeded): request timed out"}"#;
        let mut lines = de757c9f();
        lines.extend([capacity, tool, timeout].map(str::to_owned));
        let fill = context_fill(&lines).unwrap();
        assert!(!fill.over(), "{fill:?}");
        let never = || -> Option<serde_json::Value> { None };
        assert_eq!(hook_answer(AgyHook::Tool, Some(&fill), never), None);
        assert_eq!(hook_answer(AgyHook::Invocation, Some(&fill), never), None);
        for (error, finished) in [
            ("authentication failed or timed out", "error"),
            ("API error (attempt 5): transport error (Unavailable, HTTP 503): No capacity available", "error"),
            ("timed out", "print_timeout"),
        ] {
            let result = AgyResult {
                status: Some("ERROR".to_owned()),
                error: Some(error.to_owned()),
                finished_reason: Some(finished.to_owned()),
                ..AgyResult::default()
            };
            assert!(!ended_by_limit(&result), "{error}");
            assert!(!result_context_full(&result), "{error}");
        }
        // An unreadable transcript is no end either (`None`: nothing is
        // refused).
        assert_eq!(hook_answer(AgyHook::Tool, None, never), None);
    }

    /// Fixture (e): the high-occupancy calls replayed from agy transcripts
    /// on sky (step, occupancy), 29 and 30 Nov 2026: the last calls of the
    /// two contexts the old limit ended (27bef7d6, 955b78c1), and the
    /// largest step and largest output seen (79c25254, bde70843). None was
    /// summarised, so no prefix of any is over. (Every one of the 326 agy
    /// transcripts on sky, 12,954 calls, replays the same way but for
    /// da37f211's compaction: [`every_transcript_replays_without_an_early_end`].)
    const REPLAYED: [&[(u64, u64)]; 4] = [
        &[
            (91, 352_014),
            (94, 375_101),
            (98, 380_519),
            (100, 386_171),
            (102, 387_137),
            (104, 388_690),
            (106, 391_994),
            (110, 401_859),
        ],
        &[
            (67, 365_174),
            (72, 366_901),
            (76, 378_853),
            (79, 388_890),
            (81, 394_003),
            (83, 395_507),
            (86, 398_029),
            (91, 413_311),
        ],
        &[(23, 230_364), (31, 316_980), (35, 342_271)],
        &[
            (79, 283_504),
            (81, 289_193),
            (85, 290_512),
            (87, 327_809),
            (90, 331_219),
        ],
    ];

    #[test]
    fn replayed_high_occupancy_contexts_do_not_end_early() {
        for calls in REPLAYED {
            let lines: Vec<String> = calls
                .iter()
                .map(|&(step, occupancy)| planner(step, 2_000, occupancy - 2_000, 500))
                .collect();
            for seen in 1..=lines.len() {
                let fill = context_fill(&lines[..seen]).unwrap();
                assert!(!fill.over(), "{fill:?}");
                assert_eq!(hook_answer(AgyHook::Invocation, Some(&fill), || None), None);
            }
        }
    }

    /// Every agy transcript copied into `AGY_REPLAY_DIR` (`*.jsonl`), read
    /// call by call as the hooks read it: only a conversation with a
    /// CHECKPOINT or a fall is ever over, and from that record on. Run by
    /// hand on read-only copies of sky's transcripts (5 Dec 2026: 326
    /// transcripts, one over, da37f211 at step 156).
    #[test]
    #[ignore = "reads AGY_REPLAY_DIR, copies of real transcripts"]
    fn every_transcript_replays_without_an_early_end() {
        let dir = std::env::var("AGY_REPLAY_DIR").expect("AGY_REPLAY_DIR");
        let mut read = 0;
        let mut over = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
            let lines: Vec<&str> = text.lines().collect();
            read += 1;
            // The first line at which the context reads as over. Over only
            // grows with the prefix (a CHECKPOINT or a report stays, and a
            // fall stays a fall whatever call lands between its two), so a
            // binary search finds it: the whole transcript first.
            let is_over =
                |seen: usize| context_fill(&lines[..seen]).is_some_and(|fill| fill.over());
            let first = is_over(lines.len()).then(|| {
                let (mut low, mut high) = (0, lines.len());
                while high - low > 1 {
                    let mid = (low + high) / 2;
                    if is_over(mid) {
                        high = mid;
                    } else {
                        low = mid;
                    }
                }
                high
            });
            if let Some(seen) = first {
                let value: serde_json::Value = serde_json::from_str(lines[seen - 1]).unwrap();
                let record = value["type"].as_str().unwrap_or("").to_owned();
                // It is over at a CHECKPOINT, a fall, or a full context.
                assert!(
                    record == "CHECKPOINT"
                        || record == "PLANNER_RESPONSE"
                        || record == "ERROR_MESSAGE",
                    "{}: {record}",
                    path.display()
                );
                over.push(format!("{} at line {seen} ({record})", path.display()));
            }
        }
        eprintln!("replayed {read} transcripts; over: {over:#?}");
        assert!(read > 0);
    }

    /// CC's loop case: a resumed conversation that holds a CHECKPOINT or an
    /// occupancy fall from before the resume does not read as over to the
    /// new context, which judges only its own part (from the byte it
    /// started at). Read whole, it is over, so the resume decision starts
    /// fresh instead of continuing it.
    #[test]
    fn a_compaction_before_the_resume_does_not_end_the_resumed_context() {
        for earlier in [
            vec![BEFORE_CHECKPOINT, CHECKPOINT, ON_SUMMARY],
            vec![BEFORE_CHECKPOINT, ON_SUMMARY],
        ] {
            let mut text = earlier.join("\n");
            text.push('\n');
            let from = text.len() as u64;
            // The resumed context's own calls, growing from the summary.
            for (step, occupancy) in [(200, 30_000), (204, 41_000)] {
                text.push_str(&planner(step, 1_000, occupancy - 1_000, 500));
                text.push('\n');
            }
            assert!(context_fill(text.lines()).unwrap().over());
            let own = context_fill(own_part(&text, from).lines()).unwrap();
            assert!(!own.over(), "{own:?}");
            assert_eq!(own.occupancy, 41_000);
            let never = || -> Option<serde_json::Value> { None };
            assert_eq!(hook_answer(AgyHook::Tool, Some(&own), never), None);
            assert_eq!(hook_answer(AgyHook::Invocation, Some(&own), never), None);
            // A compaction inside its own part still ends it.
            let mut later = text.clone();
            later.push_str(CHECKPOINT);
            assert!(context_fill(own_part(&later, from).lines()).unwrap().over());
            // A context that has written nothing yet is not over.
            assert_eq!(
                context_fill(own_part(&text, text.len() as u64).lines()),
                None
            );
        }
        // An offset past the text, or inside a character, reads nothing.
        assert_eq!(own_part("ab", 3), "");
        assert_eq!(own_part("é", 1), "");
        assert_eq!(own_part("ab", 1), "b");
    }

    #[test]
    fn the_inbox_reaches_agy_as_a_system_message_and_a_continue() {
        let post = || {
            Some(serde_json::json!({"hookSpecificOutput": {
                "hookEventName": "PostToolUse", "additionalContext": "message 1 from cc"}}))
        };
        let shown = hook_answer(AgyHook::Invocation, None, post).unwrap();
        assert_eq!(
            shown,
            serde_json::json!({"injectSteps": [{"systemMessage": {"systemMessage": "message 1 from cc"}}]})
        );
        assert_eq!(hook_answer(AgyHook::Invocation, None, || None), None);
        let block = || Some(serde_json::json!({"decision": "block", "reason": "unread: 2"}));
        assert_eq!(
            hook_answer(AgyHook::Stop, None, block).unwrap(),
            serde_json::json!({"decision": "continue", "reason": "unread: 2"})
        );
        assert_eq!(hook_answer(AgyHook::Stop, None, || None), None);
    }

    #[test]
    fn the_result_object_and_its_stream_form_parse_alike() {
        let json = br#"{"conversation_id":"de757c9f-94f5-4a44-aa7e-05886331f4ef","status":"SUCCESS","response":"done","duration_seconds":3.5,"num_turns":1,"usage":{"input_tokens":100,"output_tokens":20,"thinking_tokens":5,"cache_read_tokens":900,"total_tokens":1025}}"#;
        let result = agy_result(json).unwrap();
        assert_eq!(
            result.conversation_id.as_deref(),
            Some("de757c9f-94f5-4a44-aa7e-05886331f4ef")
        );
        assert_eq!(result.response.as_deref(), Some("done"));
        assert_eq!(result.usage.input_tokens, Some(1000));
        assert_eq!(result.usage.cached_input_tokens, Some(900));
        assert_eq!(result.usage.output_tokens, Some(20));
        let stream = format!(
            r#"{{"event":"result","result":{}}}"#,
            std::str::from_utf8(json).unwrap()
        );
        assert_eq!(agy_result(stream.as_bytes()).unwrap(), result);
        // The failure seen on sky with no login: no conversation, an error.
        let failed = br#"{"conversation_id":"","status":"ERROR","response":"","error":"authentication failed or timed out","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"finished_reason":"error"}"#;
        let failed = agy_result(failed).unwrap();
        assert_eq!(failed.conversation_id, None);
        assert_eq!(
            failed.error.as_deref(),
            Some("authentication failed or timed out")
        );
        assert_eq!(agy_result(b"plain text"), None);
        assert!(!plain_id("../x") && !plain_id("") && plain_id("abc-1_2"));
    }

    #[test]
    fn a_stream_runs_report_is_its_last_result_event() {
        let result = |response: &str| {
            format!(
                r#"{{"event":"result","result":{{"conversation_id":"c-7","status":"SUCCESS","response":"{response}","usage":{{"input_tokens":10,"output_tokens":2,"cache_read_tokens":90,"total_tokens":102}}}}}}"#
            )
        };
        let stream = [
            r#"{"event":"init","conversation_id":"c-7"}"#.to_owned(),
            result("the first turn"),
            r#"{"event":"assistant","message":{"content":"working"}}"#.to_owned(),
            result("the last turn"),
            r#"{"event":"assistant","message":{"content":"cut"#.to_owned(),
        ]
        .join("\n");
        let parsed = agy_result(stream.as_bytes()).unwrap();
        assert_eq!(parsed.response.as_deref(), Some("the last turn"));
        assert_eq!(parsed.conversation_id.as_deref(), Some("c-7"));
        assert_eq!(parsed.usage.input_tokens, Some(100));
        // Events with no result yet are no result.
        assert_eq!(agy_result(br#"{"event":"init"}"#), None);
        // What the feeder writes is one user event per line.
        let event = user_event("line one\nline two");
        assert!(
            event.ends_with('\n') && event.matches('\n').count() == 1,
            "{event}"
        );
        let value: serde_json::Value = serde_json::from_str(&event).unwrap();
        assert_eq!(value["event"], "user");
        assert_eq!(value["message"]["content"], "line one\nline two");
    }

    #[test]
    fn hooks_config_names_each_event_in_agys_shape() {
        let config: serde_json::Value =
            serde_json::from_str(&hooks_config(Path::new("/s/n.sh"), false, 0)).unwrap();
        let tool = &config["zooid-context"]["PreToolUse"][0];
        assert_eq!(tool["matcher"], "*");
        assert_eq!(
            tool["hooks"][0]["command"],
            "/bin/bash /s/n.sh inbox agy-tool"
        );
        assert_eq!(
            config["zooid-inbox"]["PreInvocation"][0]["command"],
            "/bin/bash /s/n.sh inbox agy-invocation"
        );
        assert_eq!(
            config["zooid-inbox"]["Stop"][0]["command"],
            "/bin/bash /s/n.sh inbox agy-stop"
        );
        assert_eq!(AgyHook::parse("agy-tool"), Some((AgyHook::Tool, 0)));
        assert_eq!(AgyHook::parse("agy-stop"), Some((AgyHook::Stop, 0)));
        // A continued conversation's hooks carry the byte its context began at.
        let resumed: serde_json::Value =
            serde_json::from_str(&hooks_config(Path::new("/s/n.sh"), true, 4096)).unwrap();
        assert_eq!(
            resumed["zooid-context"]["PreToolUse"][0]["hooks"][0]["command"],
            "/bin/bash /s/n.sh inbox agy-tool@4096"
        );
        assert_eq!(
            resumed["zooid-inbox"]["PreInvocation"][0]["command"],
            "/bin/bash /s/n.sh inbox agy-invocation@4096"
        );
        // A fed resident's Stop only stamps that its loop ended: news comes
        // from the node, and its feeder writes only while it is idle.
        assert_eq!(
            resumed["zooid-inbox"]["Stop"][0]["command"],
            "/bin/bash /s/n.sh inbox agy-idle@4096"
        );
        assert_eq!(AgyHook::parse("agy-idle@4096"), Some((AgyHook::Idle, 4096)));
        assert_eq!(
            AgyHook::parse("agy-invocation@4096"),
            Some((AgyHook::Invocation, 4096))
        );
        for bad in ["agy-tool@", "agy-tool@x", "agy-other", "agy-tool@-1"] {
            assert_eq!(AgyHook::parse(bad), None, "{bad}");
        }
        let mcp: serde_json::Value =
            serde_json::from_str(&mcp_config(Path::new("/s/n.sh"))).unwrap();
        assert_eq!(mcp["mcpServers"]["faculties"]["args"][1], "mcp");
        assert_eq!(
            hook_input(r#"{"conversationId":"c-1","continuation_active":true}"#).unwrap(),
            HookInput {
                conversation: Some("c-1".to_owned()),
                continuation_active: true,
                fully_idle: false,
            }
        );
        // agy's hook payloads are protojson, camelCase (docs/hooks.md).
        assert_eq!(
            hook_input(r#"{"conversationId":"c-1","continuationActive":true}"#).unwrap(),
            HookInput {
                conversation: Some("c-1".to_owned()),
                continuation_active: true,
                fully_idle: false,
            }
        );
        // Stop says whether every background task is done too.
        assert!(
            hook_input(
                r#"{"conversationId":"c-1","terminationReason":"NO_TOOL_CALL","fullyIdle":true}"#
            )
            .unwrap()
            .fully_idle
        );
        assert!(
            !hook_input(r#"{"conversationId":"c-1","continuationActive":false}"#)
                .unwrap()
                .continuation_active
        );
    }

    #[test]
    fn the_home_links_everything_but_gemini_and_never_itself() {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().join("real");
        let state = real.join(".local/state/spawn");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(real.join(".local/bin")).unwrap();
        std::fs::create_dir_all(real.join(".gemini/config")).unwrap();
        std::fs::write(real.join(".gemini/GEMINI.md"), "the host's own rules").unwrap();
        std::fs::write(real.join(".gitconfig"), "[user]").unwrap();
        std::fs::write(state.join("other.prompt"), "x").unwrap();
        let token = real.join("token");
        std::fs::write(&token, "login").unwrap();
        let home = state.join("n.agy");
        for _ in 0..2 {
            // Twice: a later run of the same zooid finds it prepared.
            prepare_home(&home, &real, Some(&token), "{\"mcp\":1}", "{\"hooks\":1}").unwrap();
        }
        let link = |path: &str| std::fs::read_link(home.join(path)).unwrap();
        assert_eq!(link(".gitconfig"), real.join(".gitconfig"));
        assert_eq!(link(".local/bin"), real.join(".local/bin"));
        assert_eq!(
            link(".local/state/spawn/other.prompt"),
            state.join("other.prompt")
        );
        assert_eq!(link(TOKEN_FILE), token);
        assert!(!home.join(".local/state/spawn/n.agy").exists());
        assert!(!home.join(".gemini/GEMINI.md").exists());
        assert!(std::fs::symlink_metadata(home.join(".gemini"))
            .unwrap()
            .is_dir());
        assert_eq!(
            std::fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
            "{\"mcp\":1}"
        );
        // The host's own agy files were not touched.
        assert_eq!(
            std::fs::read_to_string(real.join(".gemini/GEMINI.md")).unwrap(),
            "the host's own rules"
        );
        assert!(!real.join(".gemini/config/mcp_config.json").exists());
        // A missing login refuses.
        assert!(prepare_home(&home, &real, Some(&real.join("absent")), "", "").is_err());
    }

    /// An agy login as agy writes it, for `account`, expiring at `expiry`.
    fn login(account: &str, expiry: &str, access: &str) -> String {
        serde_json::json!({
            "token": {
                "access_token": access,
                "token_type": "Bearer",
                "refresh_token": "the-same-refresh",
                "expiry": expiry,
                "expires_in": 3599
            },
            "auth_method": "oauth",
            "id_token_email": account
        })
        .to_string()
    }

    /// A host with a shared login and one agy zooid's home, prepared once so
    /// its login is a link; then `private`, if any, written over that link the
    /// way agy's refresh does (a new file replacing the path).
    fn refreshed_home(
        shared: Option<&str>,
        private: &str,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().join("real");
        let token = real.join(TOKEN_FILE);
        std::fs::create_dir_all(token.parent().unwrap()).unwrap();
        std::fs::write(
            &token,
            login(
                "a@example.org",
                "2026-12-09T03:50:00.000000000+01:00",
                "first",
            ),
        )
        .unwrap();
        let home = real.join(".local/state/spawn/n.agy");
        prepare_home(&home, &real, Some(&token), "", "").unwrap();
        let path = home.join(TOKEN_FILE);
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        let staged = path.with_extension("tmp");
        std::fs::write(&staged, private).unwrap();
        std::fs::rename(&staged, &path).unwrap();
        match shared {
            Some(text) => std::fs::write(&token, text).unwrap(),
            None => std::fs::remove_file(&token).unwrap(),
        }
        (dir, real, home, token)
    }

    fn is_link_to(path: &Path, target: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .unwrap()
            .file_type()
            .is_symlink()
            && std::fs::read_link(path).unwrap() == target
    }

    #[test]
    fn a_newer_refresh_in_the_zooids_home_is_adopted_and_linked_again() {
        let shared = login(
            "a@example.org",
            "2026-12-09T03:50:00.000000000+01:00",
            "old",
        );
        let newer = login(
            "a@example.org",
            "2026-12-09T07:17:00.000000000+01:00",
            "new",
        );
        let (_dir, real, home, token) = refreshed_home(Some(&shared), &newer);
        prepare_home(&home, &real, Some(&token), "", "").unwrap();
        assert!(is_link_to(&home.join(TOKEN_FILE), &token));
        assert_eq!(std::fs::read_to_string(&token).unwrap(), newer);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&token).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // No staging file is left beside either path.
        for dir in [
            token.parent().unwrap(),
            home.join(TOKEN_FILE).parent().unwrap(),
        ] {
            let names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names.len(), 1, "{names:?}");
        }
    }

    #[test]
    fn an_older_refresh_in_the_zooids_home_keeps_the_shared_login() {
        let shared = login(
            "a@example.org",
            "2026-12-09T07:17:00.000000000+01:00",
            "new",
        );
        let older = login(
            "a@example.org",
            "2026-12-09T06:35:00.000000000+01:00",
            "old",
        );
        let (_dir, real, home, token) = refreshed_home(Some(&shared), &older);
        prepare_home(&home, &real, Some(&token), "", "").unwrap();
        assert!(is_link_to(&home.join(TOKEN_FILE), &token));
        assert_eq!(std::fs::read_to_string(&token).unwrap(), shared);
    }

    #[test]
    fn a_login_of_another_account_or_an_unreadable_one_is_refused_and_left() {
        let shared = login(
            "a@example.org",
            "2026-12-09T03:50:00.000000000+01:00",
            "old",
        );
        for private in [
            login(
                "b@example.org",
                "2026-12-09T07:17:00.000000000+01:00",
                "other",
            ),
            "not a login".to_owned(),
        ] {
            let (_dir, real, home, token) = refreshed_home(Some(&shared), &private);
            let error = prepare_home(&home, &real, Some(&token), "", "").unwrap_err();
            let text = format!("{error:#}");
            assert!(
                !text.contains("example.org") && !text.contains("refresh"),
                "{text}"
            );
            assert_eq!(
                std::fs::read_to_string(home.join(TOKEN_FILE)).unwrap(),
                private
            );
            assert!(!std::fs::symlink_metadata(home.join(TOKEN_FILE))
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read_to_string(&token).unwrap(), shared);
        }
    }

    #[test]
    fn a_refresh_in_the_zooids_home_becomes_the_shared_login_when_there_is_none() {
        let private = login(
            "a@example.org",
            "2026-12-09T07:17:00.000000000+01:00",
            "new",
        );
        let (_dir, real, home, token) = refreshed_home(None, &private);
        prepare_home(&home, &real, Some(&token), "", "").unwrap();
        assert!(is_link_to(&home.join(TOKEN_FILE), &token));
        assert_eq!(std::fs::read_to_string(&token).unwrap(), private);
        // With neither, it still refuses.
        std::fs::remove_file(&token).unwrap();
        assert!(prepare_home(&home, &real, Some(&token), "", "").is_err());
    }

    #[test]
    fn resolve_token_supports_legacy_and_unified_filenames() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join(TOKEN_FILE);
        let unified = dir.path().join(UNIFIED_TOKEN_FILE);
        let session = dir.path().join(UNIFIED_SESSION_FILE);
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();

        // Neither present -> None, and description names both filenames.
        assert_eq!(resolve_token(&legacy), None);
        let missing = missing_token_description(&legacy);
        assert!(missing.contains("antigravity-oauth-token"), "{missing}");
        assert!(
            missing.contains("antigravity-oauth-token-unified"),
            "{missing}"
        );

        // Legacy only (Sky layout).
        std::fs::write(&legacy, "legacy").unwrap();
        assert_eq!(resolve_token(&legacy).as_deref(), Some(legacy.as_path()));

        // Unified + session alongside legacy (fresh agy 1.5.32 login or manual symlink) -> prefers unified.
        std::fs::write(&unified, "unified").unwrap();
        std::fs::write(&session, "").unwrap();
        assert_eq!(resolve_token(&legacy).as_deref(), Some(unified.as_path()));

        // Unified + session alone (fresh Mac file-storage login, no manual symlink).
        std::fs::remove_file(&legacy).unwrap();
        assert_eq!(resolve_token(&legacy).as_deref(), Some(unified.as_path()));

        // Unified + session + manual legacy symlink -> still resolves directly to unified.
        std::os::unix::fs::symlink(&unified, &legacy).unwrap();
        assert_eq!(resolve_token(&legacy).as_deref(), Some(unified.as_path()));

        // Unified without session marker (no legacy) -> still resolves to unified.
        std::fs::remove_file(&legacy).unwrap();
        std::fs::remove_file(&session).unwrap();
        assert_eq!(resolve_token(&legacy).as_deref(), Some(unified.as_path()));

        // Custom SPAWN_AGY_TOKEN filename is checked verbatim without sibling fallback.
        let custom = dir.path().join("custom-agy-token");
        assert_eq!(resolve_token(&custom), None);
        std::fs::write(&custom, "custom").unwrap();
        assert_eq!(resolve_token(&custom).as_deref(), Some(custom.as_path()));
    }

    #[test]
    fn prepare_home_links_unified_login_and_adopts_refreshes() {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().join("real");
        let legacy = real.join(TOKEN_FILE);
        let unified = real.join(UNIFIED_TOKEN_FILE);
        let session = real.join(UNIFIED_SESSION_FILE);
        std::fs::create_dir_all(unified.parent().unwrap()).unwrap();
        let v1 = login("a@example.org", "2026-12-17T09:59:00.000000000+01:00", "v1");
        std::fs::write(&unified, &v1).unwrap();
        std::fs::write(&session, "").unwrap();

        let home = real.join(".local/state/spawn/n.agy");
        // Configured with default legacy TOKEN_FILE: resolves to unified + session.
        prepare_home(&home, &real, Some(&legacy), "", "").unwrap();
        assert!(is_link_to(&home.join(UNIFIED_TOKEN_FILE), &unified));
        assert!(is_link_to(&home.join(UNIFIED_SESSION_FILE), &session));
        assert!(is_link_to(&home.join(TOKEN_FILE), &unified));
        assert!(!legacy.exists(), "must not create a legacy file on host");

        // Simulate agy refreshing the unified token AND replacing the 0-byte session marker.
        let v2 = login("a@example.org", "2026-12-17T10:59:00.000000000+01:00", "v2");
        let staged = home.join(UNIFIED_TOKEN_FILE).with_extension("tmp");
        std::fs::write(&staged, &v2).unwrap();
        std::fs::rename(&staged, home.join(UNIFIED_TOKEN_FILE)).unwrap();
        let staged_session = home.join(UNIFIED_SESSION_FILE).with_extension("tmp");
        std::fs::write(&staged_session, "").unwrap();
        std::fs::rename(&staged_session, home.join(UNIFIED_SESSION_FILE)).unwrap();

        prepare_home(&home, &real, Some(&legacy), "", "").unwrap();
        assert!(is_link_to(&home.join(UNIFIED_TOKEN_FILE), &unified));
        assert!(is_link_to(&home.join(UNIFIED_SESSION_FILE), &session));
        assert!(is_link_to(&home.join(TOKEN_FILE), &unified));
        assert_eq!(std::fs::read_to_string(&unified).unwrap(), v2);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&unified).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Simulate a legacy-path refresh in the zooid home: adopted into unified too.
        let v3 = login("a@example.org", "2026-12-17T11:59:00.000000000+01:00", "v3");
        let staged = home.join(TOKEN_FILE).with_extension("tmp");
        std::fs::write(&staged, &v3).unwrap();
        std::fs::rename(&staged, home.join(TOKEN_FILE)).unwrap();
        prepare_home(&home, &real, Some(&legacy), "", "").unwrap();
        assert!(is_link_to(&home.join(TOKEN_FILE), &unified));
        assert_eq!(std::fs::read_to_string(&unified).unwrap(), v3);

        // Switching host back to legacy-only after agy replaced the session marker
        // with a 0-byte regular file removes both the marker and the dangling unified link.
        let staged_session = home.join(UNIFIED_SESSION_FILE).with_extension("tmp");
        std::fs::write(&staged_session, "").unwrap();
        std::fs::rename(&staged_session, home.join(UNIFIED_SESSION_FILE)).unwrap();
        assert!(std::fs::symlink_metadata(home.join(UNIFIED_SESSION_FILE))
            .unwrap()
            .file_type()
            .is_file());
        std::fs::remove_file(&unified).unwrap();
        std::fs::remove_file(&session).unwrap();
        std::fs::write(&legacy, &v3).unwrap();
        prepare_home(&home, &real, Some(&legacy), "", "").unwrap();
        assert!(is_link_to(&home.join(TOKEN_FILE), &legacy));
        assert!(std::fs::symlink_metadata(home.join(UNIFIED_SESSION_FILE)).is_err());
        assert!(std::fs::symlink_metadata(home.join(UNIFIED_TOKEN_FILE)).is_err());

        // An unexpected non-empty file at the session marker path is refused and left intact.
        std::fs::write(home.join(UNIFIED_SESSION_FILE), "unexpected").unwrap();
        let err = prepare_home(&home, &real, Some(&legacy), "", "").unwrap_err();
        assert!(
            format!("{err:#}").contains("not an empty session marker"),
            "{err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(home.join(UNIFIED_SESSION_FILE)).unwrap(),
            "unexpected"
        );
    }

    #[test]
    fn context_fill_is_read_from_the_conversation_in_the_zooids_home() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path();
        assert_eq!(read_context_fill(home, None, 0).unwrap(), None);
        let path = transcript(home, "c-1").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = [BEFORE_CHECKPOINT, CHECKPOINT, ON_SUMMARY].join("\n");
        text.push('\n');
        let from = text.len() as u64;
        text.push_str(&first_hour().join("\n"));
        std::fs::write(&path, &text).unwrap();
        let fill = read_context_fill(home, None, 0).unwrap().unwrap();
        assert!(fill.compacted, "{fill:?}");
        assert_eq!(read_context_fill(home, Some("c-1"), 0).unwrap(), Some(fill));
        let own = read_context_fill(home, Some("c-1"), from).unwrap().unwrap();
        assert_eq!(own.occupancy, 347_270);
        assert!(!own.over(), "{own:?}");
        assert_eq!(read_context_fill(home, Some("c-2"), 0).unwrap(), None);
        assert!(transcript(home, "../c").is_err());
    }

    fn write_agy_db(home: &Path, conversation: &str, extra_sql: &str) -> PathBuf {
        let db = conversation_db(home, conversation).unwrap();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let schema = format!(
            "PRAGMA journal_mode=WAL;\
             CREATE TABLE trajectory_meta (trajectory_id text, cascade_id text, trajectory_type integer, source integer, PRIMARY KEY (trajectory_id));\
             CREATE TABLE steps (idx integer PRIMARY KEY);\
             CREATE TABLE gen_metadata (idx integer PRIMARY KEY);\
             CREATE TABLE executor_metadata (idx integer PRIMARY KEY);\
             CREATE TABLE parent_references (idx integer PRIMARY KEY);\
             CREATE TABLE trajectory_metadata_blob (id text DEFAULT 'main' PRIMARY KEY, data blob);\
             CREATE TABLE battle_mode_infos (idx integer PRIMARY KEY);\
             INSERT INTO trajectory_meta VALUES ('traj-1', '{conversation}', 4, 17);\
             INSERT INTO trajectory_metadata_blob VALUES ('main', zeroblob(16));\
             {extra_sql}"
        );
        let status = std::process::Command::new("sqlite3")
            .args(["-batch", "-bail"])
            .arg(&db)
            .arg(&schema)
            .status()
            .expect("sqlite3 must be installed for agy DB tests");
        assert!(status.success(), "sqlite3 fixture setup failed");
        db
    }

    #[test]
    fn init_only_conversation_accepts_only_one_init_event() {
        let init = r#"{"event":"init","conversation_id":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","init":{"cwd":"/work/project"}}"#;
        assert_eq!(
            init_only_conversation(&format!("{init}\n")),
            Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned())
        );
        // Any second event, step update, result, plain text, or bad id is rejected.
        let step = r#"{"event":"step_update","step_update":{"conversation_id":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","step_index":0}}"#;
        assert_eq!(init_only_conversation(&format!("{init}\n{step}\n")), None);
        assert_eq!(init_only_conversation(&format!("{init}\n{init}\n")), None);
        assert_eq!(init_only_conversation(""), None);
        assert_eq!(init_only_conversation("hello"), None);
        assert_eq!(
            init_only_conversation(r#"{"event":"init","conversation_id":"../escape"}"#),
            None
        );
        assert_eq!(init_only_conversation(r#"{"event":"init"}"#), None);
    }

    #[test]
    fn verify_empty_conversation_checks_positive_db_evidence_and_fails_closed() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path();
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

        // Missing DB fails closed.
        assert!(matches!(
            verify_empty_conversation(home, id).unwrap(),
            EmptyConversation::NotEmpty(why) if why.contains("missing")
        ));

        // Empty DB with matching cascade_id and no .system_generated confirms empty
        // and does not create WAL/SHM sidecars in `home`.
        let db = write_agy_db(home, id, "PRAGMA wal_checkpoint(TRUNCATE);");
        let _ = std::fs::remove_file(format!("{}-wal", db.display()));
        let _ = std::fs::remove_file(format!("{}-shm", db.display()));
        assert_eq!(
            verify_empty_conversation(home, id).unwrap(),
            EmptyConversation::Confirmed
        );
        assert!(
            !PathBuf::from(format!("{}-wal", db.display())).exists(),
            "must not mutate agy home with -wal"
        );
        assert!(
            !PathBuf::from(format!("{}-shm", db.display())).exists(),
            "must not mutate agy home with -shm"
        );

        // Any .system_generated directory in brain refuses.
        let sys_gen = home
            .join(".gemini/antigravity-cli/brain")
            .join(id)
            .join(".system_generated");
        std::fs::create_dir_all(&sys_gen).unwrap();
        assert!(matches!(
            verify_empty_conversation(home, id).unwrap(),
            EmptyConversation::NotEmpty(why) if why.contains(".system_generated")
        ));
        std::fs::remove_dir_all(&sys_gen).unwrap();

        // Non-zero steps refuses.
        let with_step = "11111111-2222-3333-4444-555555555555";
        write_agy_db(home, with_step, "INSERT INTO steps VALUES (0);");
        assert!(matches!(
            verify_empty_conversation(home, with_step).unwrap(),
            EmptyConversation::NotEmpty(why) if why.contains("steps=1")
        ));

        // Non-zero gen_metadata refuses even with zero steps.
        let with_gen = "22222222-2222-3333-4444-555555555555";
        write_agy_db(home, with_gen, "INSERT INTO gen_metadata VALUES (0);");
        assert!(matches!(
            verify_empty_conversation(home, with_gen).unwrap(),
            EmptyConversation::NotEmpty(why) if why.contains("gen_metadata=1")
        ));

        // Uncheckpointed step residing only in -wal refuses.
        let with_wal = "33333333-2222-3333-4444-555555555555";
        let wal_db = write_agy_db(home, with_wal, "PRAGMA wal_checkpoint(TRUNCATE);");
        let status = std::process::Command::new("sqlite3")
            .args(["-batch", "-bail"])
            .arg(&wal_db)
            .arg("PRAGMA wal_autocheckpoint=0; INSERT INTO steps VALUES (0);")
            .status()
            .unwrap();
        assert!(status.success());
        assert!(matches!(
            verify_empty_conversation(home, with_wal).unwrap(),
            EmptyConversation::NotEmpty(why) if why.contains("steps=1")
        ));

        // Mismatched cascade_id refuses.
        let wrong_meta = "44444444-2222-3333-4444-555555555555";
        write_agy_db(
            home,
            wrong_meta,
            "UPDATE trajectory_meta SET cascade_id = 'other-id';",
        );
        assert!(matches!(
            verify_empty_conversation(home, wrong_meta).unwrap(),
            EmptyConversation::NotEmpty(why) if why.contains("trajectory_meta")
        ));

        // Corrupt DB fails closed with Err.
        let corrupt = "55555555-2222-3333-4444-555555555555";
        let corrupt_db = conversation_db(home, corrupt).unwrap();
        std::fs::write(&corrupt_db, b"not a sqlite database").unwrap();
        assert!(verify_empty_conversation(home, corrupt).is_err());
    }
}
