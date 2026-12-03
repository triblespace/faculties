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
//! switched off; spawn sets it to the whole window ([`COMPACT_AT`]) and aims
//! to end the zooid's context before it is reached ([`context_fill`]), after which the
//! next run of the same zooid wakes fresh into the cover. The limit is a
//! bound from the largest step and output seen, not a guarantee: one larger
//! step can still pass the window. The hooks that enforce it ran against
//! agy 1.5.20 on sky on 30 Nov 2026 (conversations 27bef7d6 and 955b78c1,
//! ended at 401,859 and 413,311 tokens): PreToolUse denied the tools of the
//! very call whose occupancy it read, and PreInvocation ended the run before
//! another model call.
//!
//! A context agy summarised anyway is over too ([`ContextFill::compacted`]):
//! any summary ends a context, as the limit does (JP, 30 Nov 2026). agy
//! documents no hook event for compaction, so it is seen afterwards, from
//! the provider's own usage: the first model call that runs on the summary
//! reads less context than the call before it. That call has already run
//! when it is seen; its tools are refused and the run ends before another
//! model call, so exactly one call runs on the summary.

use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};

/// `AGY_CLI_AUTO_COMPACT_OVERRIDE` for every agy zooid: compact only when
/// the model's whole window is full, which a zooid's context never reaches.
pub const COMPACT_AT: &str = "100%";

/// The window a zooid's context is measured against, in tokens, when nothing
/// else names one: Gemini 4 Neon's, as Google states it (512K; the smaller
/// reading, 512,000, so a context ends early rather than late).
/// `SPAWN_AGY_WINDOW` overrides it.
pub const DEFAULT_WINDOW: u64 = 512_000;

/// The largest output of one model call in every agy transcript on sky
/// from 27 Nov 2026, when news turns were bounded, to 30 Nov 2026: 37,214
/// tokens (conversation bde70843, step 85), of 6,398
/// calls; one in a thousand was over 18,878. agy counts thinking apart and
/// writes no per-call count of it.
pub const LARGEST_OUTPUT_SEEN: u64 = 37_214;

/// LAST_OUTPUT: the room kept for the output of the next call, the last a
/// context makes once it is over. Nothing else is spent after the limit:
/// the tools that call asked for are refused and the run ends before another
/// model call (no closing reply is asked for, so the old 32,000-token report
/// reserve protected nothing). But that call was allowed with its
/// predecessor under the limit, and its own output is generated inside the
/// window (agy caps its compaction threshold at the window less the model's
/// maximum output). A step's growth, input to input, already holds the
/// previous call's output; this is only the one output no later input
/// shows. [`LARGEST_OUTPUT_SEEN`], until a conversation has shown a larger
/// output.
pub const LAST_OUTPUT_FLOOR: u64 = LARGEST_OUTPUT_SEEN;

/// The largest step between two model calls in the same transcripts that
/// was not only reads of a wake: 86,616 tokens, seven tool calls at once
/// (conversation 79c25254, step 31, 30 Nov 2026), of 5,453 such
/// steps by 52 zooids. Half were under 2,821, 99 in a hundred under
/// 35,844, 999 in a thousand under 56,542. Before news turns were bounded
/// ([`super::wake_files::EVENT_BYTES`]) one news turn grew a context by
/// 53,791 (26 Nov), which no longer happens.
pub const LARGEST_STEP_SEEN: u64 = 86_616;

/// The step growth assumed until a conversation has shown a larger one:
/// [`LARGEST_STEP_SEEN`], the largest measured, with no margin added; a
/// conversation that shows a larger step widens the margin to it. It was
/// 80,686, half again a pre-bound news turn, under the largest step since.
pub const GROWTH_FLOOR: u64 = LARGEST_STEP_SEEN;

/// The home directory's entry an agy zooid gets its own copy of.
pub const GEMINI_DIR: &str = ".gemini";

/// The login file, relative to a home.
pub const TOKEN_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token";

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
    pub output: u64,
    /// Every tool call it asked for reads a part of the context's wake: the
    /// growth to the next call is the wake, read once, not a step the rest
    /// of the context repeats.
    pub wake_read: bool,
}

/// The model calls of an agy `transcript_full.jsonl`, in step order: every
/// `PLANNER_RESPONSE` that carries `input_tokens`. Lines that are not JSON
/// (a record still being written) are skipped.
pub fn calls<L: AsRef<str>>(lines: impl IntoIterator<Item = L>) -> Vec<Call> {
    calls_reading(lines, None)
}

/// [`calls`], with each call that only reads the context's wake parts in
/// `wake` ([`super::wake_files`]) marked as such: a call with tool calls,
/// every one agy's `read_file` of a file directly in `wake` named as a part
/// ([`super::wake_files::is_part_name`]). The launch leaves nothing else
/// there; any other read counts. The mark is from the calls asked for, not
/// from what the growth after them was: the whole growth to the next call is
/// taken as the wake's (the occupancy itself is still counted in full).
pub fn calls_reading<L: AsRef<str>>(
    lines: impl IntoIterator<Item = L>,
    wake: Option<&Path>,
) -> Vec<Call> {
    let reads_wake = |value: &serde_json::Value| {
        let Some(dir) = wake else { return false };
        let Some(tools) = value["tool_calls"].as_array() else {
            return false;
        };
        !tools.is_empty()
            && tools.iter().all(|tool| {
                tool["name"] == "read_file"
                    && tool["args"]["Path"].as_str().is_some_and(|path| {
                        let path = Path::new(path);
                        path.parent() == Some(dir)
                            && path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(super::wake_files::is_part_name)
                    })
            })
    };
    let mut calls: Vec<Call> = lines
        .into_iter()
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line.as_ref()).ok()?;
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
                output: value["output_tokens"].as_u64().unwrap_or(0),
                wake_read: reads_wake(&value),
            })
        })
        .collect();
    calls.sort_by_key(|call| call.step);
    calls
}

/// Where a zooid's context stands, from its transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFill {
    /// The context of the latest call, in tokens.
    pub occupancy: u64,
    /// The largest growth between two calls of this conversation, or
    /// [`GROWTH_FLOOR`] while it has shown none as large. The growth after
    /// a call that only read the wake is not counted.
    pub growth: u64,
    pub window: u64,
    /// The largest output of one call of this conversation, or
    /// [`LAST_OUTPUT_FLOOR`] while it has shown none as large: the room the
    /// next call needs for its own output.
    pub last_output: u64,
    /// The latest occupancy at which one more step and the next call's
    /// output still fit: `window - growth - last_output`.
    pub limit: u64,
    /// agy summarised the conversation: some model call read less context
    /// than the call before it. Seen one call late, on the first call that
    /// runs on the summary, never before it.
    ///
    /// Observed: across 6,317 planner calls of every agy transcript on sky
    /// (30 Nov 2026) occupancy never fell from one call
    /// to the next, and agy's compaction writes a summary of the
    /// conversation as new input. Inferred, not observed: that a compaction
    /// shows as such a fall (no real one has been seen on sky), and that the
    /// transcript keeps everything before the summary, so the archive still
    /// holds the whole conversation. What a compaction's own record looks
    /// like in the transcript is unknown, so it is not read.
    pub compacted: bool,
    /// The context is over: no more tool calls, and no more model calls.
    /// Past its limit, or [`Self::compacted`].
    pub over: bool,
}

/// Whether one more step fits. A step may add as much as the largest step
/// seen so far (never less than [`GROWTH_FLOOR`]), and the call after it
/// may write as much as the largest output seen so far (never less than
/// [`LAST_OUTPUT_FLOOR`]). Measured only from the provider's own per-call usage:
/// nothing estimates characters. A context the provider summarised is over
/// whatever its occupancy ([`ContextFill::compacted`]).
pub fn context_fill(calls: &[Call], window: u64) -> ContextFill {
    let occupancy = calls.last().map_or(0, |call| call.occupancy);
    let compacted = calls
        .windows(2)
        .any(|pair| pair[1].occupancy < pair[0].occupancy);
    let growth = calls
        .windows(2)
        .filter(|pair| !pair[0].wake_read)
        .map(|pair| pair[1].occupancy.saturating_sub(pair[0].occupancy))
        .max()
        .unwrap_or(0)
        .max(GROWTH_FLOOR);
    let last_output = calls
        .iter()
        .map(|call| call.output)
        .max()
        .unwrap_or(0)
        .max(LAST_OUTPUT_FLOOR);
    let limit = window.saturating_sub(growth).saturating_sub(last_output);
    ContextFill {
        occupancy,
        growth,
        last_output,
        window,
        limit,
        compacted,
        over: occupancy > limit || compacted,
    }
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

/// How every message that ends a context at its limit begins. The
/// PreInvocation hook ends the turn with it ([`hook_answer`]), agy writes
/// it as its result's error and exits 3 (agy 1.5.20, probed on sky 29 Nov
/// 2026), and settlement reads that error as the enforcer's own record that
/// it ended the context ([`ended_by_limit`]). Change it in one place only.
pub const CONTEXT_LIMIT_MARKER: &str = "zooid context limit:";

/// What the zooid is told when its context is over, as the reason a tool call
/// is refused. Running out of context is not a goodbye: nothing is asked of
/// it, and its next context reads what this one did from the archive. A
/// summarised context is told so: the call it is told in already ran on the
/// summary. Both begin with [`CONTEXT_LIMIT_MARKER`]: the hook ended the
/// context either way, and settlement tells the two apart from the
/// transcript, not from this text.
pub fn context_over_reason(fill: &ContextFill) -> String {
    if fill.compacted {
        return format!(
            "{CONTEXT_LIMIT_MARKER} the provider summarised this conversation (your context now \
             holds {} of {} tokens, less than the call before it read): this context ends here, \
             because a context is never summarised. No more tool calls will run, and nothing more \
             is asked of you. Your next context starts fresh, with this conversation in the \
             Archive to read as much of as it needs.",
            fill.occupancy, fill.window
        );
    }
    format!(
        "{CONTEXT_LIMIT_MARKER} your context holds {} of {} tokens, and one more step could add {}: \
         this context ends here, before the window fills (it is never summarised). No more tool \
         calls will run, and nothing more is asked of you. Your next context starts fresh, with \
         this conversation in the Archive to read as much of as it needs.",
        fill.occupancy, fill.window, fill.growth
    )
}

/// Whether agy's own result says the context-limit hook ended the run: its
/// error begins with [`CONTEXT_LIMIT_MARKER`]. Only a result agy wrote counts;
/// any other error is the provider's or the zooid's, never the limit's. An
/// interrupted result is the stop's, not the hook's: agy stopped after the
/// hook ended a turn writes the hook's error again with `finished_reason`
/// `interrupted` (run e790ebeb, 2 Dec 2026), while the hook's own end says
/// `error` (agy 1.5.20, 29 Nov 2026).
pub fn ended_by_limit(result: &AgyResult) -> bool {
    result.status.as_deref() == Some("ERROR")
        && result.finished_reason.as_deref() != Some("interrupted")
        && result
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with(CONTEXT_LIMIT_MARKER))
}

/// The zooid's own MCP server, as agy's `mcp_config.json`: its unit script
/// run as `mcp`. A cold first call can take long; agy's timeout is per call.
pub fn mcp_config(script: &Path) -> String {
    let config = serde_json::json!({
        "mcpServers": {
            "faculties": {
                "command": "/bin/bash",
                "args": [script.display().to_string(), "mcp"],
                "timeoutSeconds": 3600,
            }
        }
    });
    format!("{config:#}\n")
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
/// `token`, so a refresh one agy writes is the one every agy here reads,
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
    if let Some(token) = token {
        if !token.is_file() {
            bail!(
                "agy is not logged in here: {} is not a file, so an agy zooid would be refused. \
                 Nothing was started",
                token.display()
            );
        }
        let link = home.join(TOKEN_FILE);
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        relink(&link, token)?;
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
/// it would end, unless it is `fed`. PreToolUse takes a matcher and nests
/// its handlers; the other events list their handlers directly.
pub fn hooks_config(script: &Path, fed: bool) -> String {
    let command = |hook: &str| {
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
        // turn's end.
        config["zooid-inbox"]
            .as_object_mut()
            .expect("an object")
            .remove("Stop");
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
}

impl AgyHook {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "agy-tool" => Some(Self::Tool),
            "agy-invocation" => Some(Self::Invocation),
            "agy-stop" => Some(Self::Stop),
            _ => None,
        }
    }
}

/// What agy told the hook: the conversation, and for Stop whether this stop
/// already follows a continue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookInput {
    pub conversation: Option<String>,
    pub continuation_active: bool,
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
    })
}

/// How full the conversation's context is, read from its transcript in the zooid's home;
/// `wake` is the directory of the context's wake parts. `Ok(None)` when no
/// model call has been recorded yet.
pub fn read_context_fill(
    home: &Path,
    conversation: Option<&str>,
    window: u64,
    wake: &Path,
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
    let calls = calls_reading(text.lines(), Some(wake));
    Ok((!calls.is_empty()).then(|| context_fill(&calls, window)))
}

/// A hook's answer: the JSON agy reads from stdout, if any.
///
/// `fill` is how full the conversation's context is (none before the first call, or when
/// it could not be read: then no limit is enforced and the caller logs
/// why). `inbox` answers the claude-shaped inbox hook it stands for:
/// PreInvocation is the post hook (new messages as context), Stop the stop
/// hook (a block becomes a continue).
pub fn hook_answer(
    hook: AgyHook,
    fill: Option<&ContextFill>,
    inbox: impl FnOnce() -> Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let over = fill.filter(|fill| fill.over);
    match hook {
        AgyHook::Tool => over.map(
            |fill| serde_json::json!({ "decision": "deny", "reason": context_over_reason(fill) }),
        ),
        AgyHook::Invocation => {
            if let Some(fill) = over {
                // The context ends before the next model call: no closing
                // reply is asked for, so none is spent, and the context is
                // never read to its end and compacted. The message is the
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
    }
}

fn system_step(text: &str) -> serde_json::Value {
    serde_json::json!({ "systemMessage": { "systemMessage": text } })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The twelve calls of that first hour (input, cache read, output).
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
                output: 613,
                wake_read: false,
            }
        );
        assert_eq!(calls[11].occupancy, 347_270);
        // Uncached input is smaller than the cache read on most calls, so
        // input_tokens cannot already include the cache reads.
        assert!(FIRST_HOUR.iter().filter(|(_, i, c, _)| i < c).count() >= 7);
    }

    #[test]
    fn the_first_hour_leaves_room_and_its_largest_step_sets_the_margin() {
        let calls = calls(first_hour());
        let fill = context_fill(&calls, DEFAULT_WINDOW);
        assert_eq!(fill.growth, 109_802);
        assert_eq!(fill.last_output, LAST_OUTPUT_FLOOR);
        assert_eq!(fill.limit, DEFAULT_WINDOW - 109_802 - LAST_OUTPUT_FLOOR);
        assert_eq!(fill.limit, 364_984);
        assert_eq!(fill.occupancy, 347_270);
        assert!(!fill.over);
        // One more step as large as its largest, and the context is over.
        let mut more = calls.clone();
        more.push(Call {
            step: 70,
            occupancy: 347_270 + 109_802,
            output: 0,
            wake_read: false,
        });
        let over = super::context_fill(&more, DEFAULT_WINDOW);
        assert!(over.over);
        assert!(over.occupancy + over.growth + over.last_output > DEFAULT_WINDOW);
    }

    #[test]
    fn a_step_larger_than_any_before_widens_the_margin() {
        let calls = [
            Call {
                step: 1,
                occupancy: 10_000,
                output: 0,
                wake_read: false,
            },
            Call {
                step: 2,
                occupancy: 210_000,
                output: 0,
                wake_read: false,
            },
        ];
        let fill = context_fill(&calls, DEFAULT_WINDOW);
        assert_eq!(fill.growth, 200_000);
        assert_eq!(fill.limit, DEFAULT_WINDOW - 200_000 - LAST_OUTPUT_FLOOR);
        // The boundary itself, for a conversation that has shown no step:
        // at the limit one more step still fits.
        assert_eq!(GROWTH_FLOOR, 86_616);
        let limit = DEFAULT_WINDOW - GROWTH_FLOOR - LAST_OUTPUT_FLOOR;
        assert_eq!(limit, 388_170);
        let at = [Call {
            step: 1,
            occupancy: limit,
            output: 0,
            wake_read: false,
        }];
        assert!(!super::context_fill(&at, DEFAULT_WINDOW).over);
        let past = [Call {
            step: 1,
            occupancy: limit + 1,
            output: 0,
            wake_read: false,
        }];
        assert!(super::context_fill(&past, DEFAULT_WINDOW).over);
    }

    /// A planner record with its tool calls, each a (name, Path) pair, in
    /// the shape of an agy resident's transcript (conversation 69131eef, 26 Nov 2026).
    fn planner_with(step: u64, occupancy: u64, tools: &[(&str, &str)]) -> String {
        let tools: Vec<_> = tools
            .iter()
            .map(|(name, path)| serde_json::json!({"name": name, "args": {"Path": path}}))
            .collect();
        serde_json::json!({
            "step_index": step, "type": "PLANNER_RESPONSE", "input_tokens": 1000,
            "cache_read_tokens": occupancy - 1000, "output_tokens": 5, "tool_calls": tools,
        })
        .to_string()
    }

    #[test]
    fn a_step_that_only_reads_the_wake_is_not_the_contexts_margin() {
        let wake = Path::new("/s/n.wake");
        let read = |part: u64| ("read_file", format!("/s/n.wake/part-{part:02}-of-20.md"));
        let all: Vec<(&str, String)> = (1..=20).map(read).collect();
        let all: Vec<(&str, &str)> = all.iter().map(|(n, p)| (*n, p.as_str())).collect();
        let lines = [
            planner_with(1, 20_000, &all),
            planner_with(2, 320_000, &[("read_file", "/s/n.wake/part-01-of-20.md")]),
            planner_with(3, 330_000, &[]),
        ];
        let calls = calls_reading(&lines, Some(wake));
        assert_eq!(
            calls.iter().map(|call| call.wake_read).collect::<Vec<_>>(),
            [true, true, false]
        );
        let fill = context_fill(&calls, DEFAULT_WINDOW);
        assert_eq!(fill.growth, GROWTH_FLOOR);
        assert!(!fill.over, "{fill:?}");
        // Without the wake named, the same step is the margin and the context
        // is over as it wakes.
        assert!(super::context_fill(&super::calls(&lines), DEFAULT_WINDOW).over);
        // A step that reads anything else besides counts whole; so does a
        // read that leaves the directory, or one by another tool.
        for other in [
            ("read_file", "/work/CLAUDE.md"),
            ("read_file", "/s/n.wake/../n.prompt"),
            ("run_command", "/s/n.wake/part-01-of-20.md"),
            // Inside the directory but not one of its parts.
            ("read_file", "/s/n.wake/notes.txt"),
            ("read_file", "/s/n.wake/sub/part-01-of-20.md"),
            ("read_file", "/s/n.wake/part-21-of-20.md"),
            ("read_file", "/s/n.wake"),
        ] {
            let mut mixed = all.clone();
            mixed.push(other);
            let lines = [
                planner_with(1, 20_000, &mixed),
                planner_with(2, 320_000, &[]),
            ];
            let calls = calls_reading(&lines, Some(wake));
            assert!(!calls[0].wake_read, "{other:?}");
            assert_eq!(super::context_fill(&calls, DEFAULT_WINDOW).growth, 300_000);
        }
        // A call with no tool calls read nothing.
        assert!(!calls_reading(&[planner_with(1, 2_000, &[])], Some(wake))[0].wake_read);
    }

    /// One call, as the guard reads it.
    fn call(step: u64, occupancy: u64, output: u64) -> Call {
        Call {
            step,
            occupancy,
            output,
            wake_read: false,
        }
    }

    #[test]
    fn the_limit_keeps_room_for_the_largest_step_and_the_last_calls_output() {
        // Measured on sky, 27 to 30 Nov 2026 (every agy transcript after
        // news turns were bounded): the largest step that read no wake was
        // 86,616 tokens, and the largest output of one call 37,214. Nothing
        // else is spent after the limit: the hook refuses the last call's
        // tools and ends the run before another model call.
        let fill = context_fill(&[call(1, 10_000, 500)], DEFAULT_WINDOW);
        assert_eq!(fill.growth, 86_616);
        assert_eq!(fill.limit, DEFAULT_WINDOW - 86_616 - 37_214);
        assert_eq!(fill.limit, 388_170);
        // At the limit, the largest step and then the largest output still
        // fit the window; one token past it, the context is over.
        let at = context_fill(&[call(1, fill.limit, 500)], DEFAULT_WINDOW);
        assert!(!at.over);
        assert!(at.occupancy + 86_616 + 37_214 <= DEFAULT_WINDOW);
        let past = context_fill(&[call(1, fill.limit + 1, 500)], DEFAULT_WINDOW);
        assert!(past.over);
        // The hook ends the run exactly there: at the limit the next model
        // call happens, one token past it the run ends before that call.
        assert_eq!(hook_answer(AgyHook::Invocation, Some(&at), || None), None);
        let stopped = hook_answer(AgyHook::Invocation, Some(&past), || None).unwrap();
        assert_eq!(stopped["terminationBehavior"], "terminate");
    }

    /// Calls replayed from agy transcripts on sky (step, occupancy, output),
    /// 29 and 30 Nov 2026: the last calls of the two contexts that ended at
    /// their limit on the current hooks (27bef7d6, 955b78c1), the largest
    /// step that read no wake (79c25254, step 23 to 31), and the largest
    /// output of one call (bde70843, step 85, read back whole in step 87's
    /// input).
    const REPLAYED: [&[(u64, u64, u64)]; 4] = [
        &[
            (91, 352_014, 1_624),
            (94, 375_101, 539),
            (98, 380_519, 2_676),
            (100, 386_171, 611),
            (102, 387_137, 281),
            (104, 388_690, 1_797),
            (106, 391_994, 1_881),
            (110, 401_859, 148),
        ],
        &[
            (67, 365_174, 724),
            (72, 366_901, 678),
            (76, 378_853, 1_170),
            (79, 388_890, 3_182),
            (81, 394_003, 265),
            (83, 395_507, 334),
            (86, 398_029, 5_299),
            (91, 413_311, 3_099),
        ],
        &[(23, 230_364, 325), (31, 316_980, 253), (35, 342_271, 659)],
        &[
            (79, 283_504, 5_550),
            (81, 289_193, 910),
            (85, 290_512, 37_214),
            (87, 327_809, 3_131),
            (90, 331_219, 437),
        ],
    ];

    #[test]
    fn the_forecast_covers_every_replayed_step_and_the_output_after_it() {
        for calls in REPLAYED {
            let calls: Vec<Call> = calls
                .iter()
                .map(|&(step, occupancy, output)| call(step, occupancy, output))
                .collect();
            for seen in 1..calls.len() {
                let fill = context_fill(&calls[..seen], DEFAULT_WINDOW);
                let next = calls[seen];
                // What the step and the next call actually used, against
                // what the guard kept for them.
                let observed = next.occupancy - fill.occupancy + next.output;
                assert!(
                    observed <= fill.growth + fill.last_output,
                    "step {}: {observed} > {} + {}",
                    next.step,
                    fill.growth,
                    fill.last_output
                );
                // A call the guard allows ends inside the window.
                if !fill.over {
                    assert!(next.occupancy + next.output <= DEFAULT_WINDOW);
                }
            }
        }
        // The ends replayed. The old limit (399,314) ended these contexts at
        // 401,859 and 413,311; the new one (388,170) ends each at its first
        // call past it, step 104 and step 79, a few calls earlier.
        // Its tools are refused and the run ends before another model call.
        for (calls, ends_at) in REPLAYED[..2].iter().zip([104, 79]) {
            let calls: Vec<Call> = calls.iter().map(|&(s, o, out)| call(s, o, out)).collect();
            let end = (1..=calls.len())
                .find(|&seen| context_fill(&calls[..seen], DEFAULT_WINDOW).over)
                .unwrap();
            assert_eq!(calls[end - 1].step, ends_at);
            let fill = context_fill(&calls[..end], DEFAULT_WINDOW);
            assert_eq!(fill.limit, 388_170, "{fill:?}");
            let stopped = hook_answer(AgyHook::Invocation, Some(&fill), || None).unwrap();
            assert_eq!(stopped["terminationBehavior"], "terminate");
        }
    }

    #[test]
    fn a_larger_output_than_any_before_widens_the_room_kept_for_it() {
        let calls = [call(1, 10_000, 60_000), call(2, 80_000, 100)];
        let fill = context_fill(&calls, DEFAULT_WINDOW);
        assert_eq!(fill.growth, 86_616);
        assert_eq!(fill.limit, DEFAULT_WINDOW - 86_616 - 60_000);
    }

    fn over_fill() -> ContextFill {
        context_fill(
            &[Call {
                step: 1,
                occupancy: 400_000,
                output: 0,
                wake_read: false,
            }],
            DEFAULT_WINDOW,
        )
    }

    #[test]
    fn hooks_refuse_tools_and_say_so_once_the_context_is_over() {
        let ok = context_fill(
            &[Call {
                step: 1,
                occupancy: 10_000,
                output: 0,
                wake_read: false,
            }],
            DEFAULT_WINDOW,
        );
        let never = || -> Option<serde_json::Value> { panic!("inbox read") };
        assert_eq!(hook_answer(AgyHook::Tool, Some(&ok), never), None);
        assert_eq!(hook_answer(AgyHook::Tool, None, never), None);
        let over = over_fill();
        let denied = hook_answer(AgyHook::Tool, Some(&over), never).unwrap();
        assert_eq!(denied["decision"], "deny");
        assert!(denied["reason"]
            .as_str()
            .unwrap()
            .contains("400000 of 512000"));
        // Running out of context is not a goodbye: nothing asks for a
        // report or a closing reply, and the context ends before the next
        // model call, with the fixed marker settlement reads.
        let reason = denied["reason"].as_str().unwrap();
        assert!(!reason.to_lowercase().contains("report"), "{reason}");
        assert!(!reason.contains("closing reply"), "{reason}");
        let full = context_fill(
            &[Call {
                step: 1,
                occupancy: 490_000,
                output: 0,
                wake_read: false,
            }],
            DEFAULT_WINDOW,
        );
        for fill in [&over, &full] {
            let stopped = hook_answer(AgyHook::Invocation, Some(fill), || None).unwrap();
            assert_eq!(stopped["terminationBehavior"], "terminate", "{stopped}");
            let steps = stopped["injectSteps"].as_array().unwrap();
            assert_eq!(steps.len(), 1, "{stopped}");
            let said = steps[0]["errorMessage"]["userMessage"].as_str().unwrap();
            assert!(said.starts_with("zooid context limit:"), "{said}");
            assert!(!said.to_lowercase().contains("report"), "{said}");
            // Unread news is not read for a context that ends here.
            let never = || -> Option<serde_json::Value> { panic!("inbox read") };
            assert_eq!(
                hook_answer(AgyHook::Invocation, Some(fill), never),
                Some(stopped)
            );
        }
        // A context that is over ends even with messages unread.
        let unread = || Some(serde_json::json!({"decision": "block", "reason": "unread"}));
        assert_eq!(hook_answer(AgyHook::Stop, Some(&over), unread), None);
    }

    /// A synthetic conversation that agy compacted between steps 40 and 44:
    /// the call after the summary reads less context than the call before
    /// it. No real agy compaction has been observed on sky, so the
    /// checkpoint's own record is left out; only the planner calls' usage is
    /// read, as the guard reads it.
    fn compacted_hour() -> Vec<String> {
        vec![
            planner(1, 12_000, 0, 600),
            planner(10, 4_000, 120_000, 900),
            planner(40, 3_000, 197_000, 1_200),
            // The first call that runs on the summary.
            planner(44, 30_000, 20_000, 700),
        ]
    }

    #[test]
    fn a_context_the_provider_summarised_is_over_below_its_limit() {
        let fill = context_fill(&calls(compacted_hour()), DEFAULT_WINDOW);
        assert_eq!(fill.occupancy, 50_000);
        assert!(fill.occupancy < fill.limit, "{fill:?}");
        assert!(fill.over, "a summarised context is over: {fill:?}");
        // Only the first call on the summary is seen; its tools are refused
        // and the run ends before the next model call.
        let never = || -> Option<serde_json::Value> { panic!("inbox read") };
        let denied = hook_answer(AgyHook::Tool, Some(&fill), never).unwrap();
        assert_eq!(denied["decision"], "deny");
        let reason = denied["reason"].as_str().unwrap();
        assert!(reason.starts_with(CONTEXT_LIMIT_MARKER), "{reason}");
        assert!(reason.contains("summarised"), "{reason}");
        assert!(!reason.to_lowercase().contains("report"), "{reason}");
        let stopped = hook_answer(AgyHook::Invocation, Some(&fill), never).unwrap();
        assert_eq!(stopped["terminationBehavior"], "terminate");
        let said = stopped["injectSteps"][0]["errorMessage"]["userMessage"]
            .as_str()
            .unwrap();
        assert_eq!(said, reason);
        // agy writes it as its result's error, and settlement reads it as
        // the enforcer's end.
        assert!(ended_by_limit(&AgyResult {
            status: Some("ERROR".to_owned()),
            error: Some(said.to_owned()),
            ..AgyResult::default()
        }));
        let unread = || Some(serde_json::json!({"decision": "block", "reason": "unread"}));
        assert_eq!(hook_answer(AgyHook::Stop, Some(&fill), unread), None);
        // Before the summary the same conversation had room.
        let before = context_fill(&calls(&compacted_hour()[..3]), DEFAULT_WINDOW);
        assert!(!before.over, "{before:?}");
        assert_eq!(hook_answer(AgyHook::Tool, Some(&before), never), None);
    }

    #[test]
    fn a_context_that_only_grows_or_holds_is_not_summarised() {
        // A call that reads exactly as much as the one before is no drop.
        let held = [call(1, 10_000, 5), call(2, 10_000, 5), call(3, 12_000, 5)];
        assert!(!context_fill(&held, DEFAULT_WINDOW).over);
        // No prefix of the replayed sky conversations reads as summarised:
        // each is over only where it passed its limit.
        for calls in REPLAYED {
            let calls: Vec<Call> = calls.iter().map(|&(s, o, out)| call(s, o, out)).collect();
            for seen in 1..=calls.len() {
                let fill = context_fill(&calls[..seen], DEFAULT_WINDOW);
                assert_eq!(fill.over, fill.occupancy > fill.limit, "{fill:?}");
            }
        }
        let hour = context_fill(&calls(first_hour()), DEFAULT_WINDOW);
        assert!(!hour.over, "{hour:?}");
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
            serde_json::from_str(&hooks_config(Path::new("/s/n.sh"), false)).unwrap();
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
        let mcp: serde_json::Value =
            serde_json::from_str(&mcp_config(Path::new("/s/n.sh"))).unwrap();
        assert_eq!(mcp["mcpServers"]["faculties"]["args"][1], "mcp");
        assert_eq!(
            hook_input(r#"{"conversationId":"c-1","continuation_active":true}"#).unwrap(),
            HookInput {
                conversation: Some("c-1".to_owned()),
                continuation_active: true
            }
        );
        // agy's hook payloads are protojson, camelCase (docs/hooks.md).
        assert_eq!(
            hook_input(r#"{"conversationId":"c-1","continuationActive":true}"#).unwrap(),
            HookInput {
                conversation: Some("c-1".to_owned()),
                continuation_active: true
            }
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

    #[test]
    fn context_fill_is_read_from_the_conversation_in_the_zooids_home() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path();
        assert_eq!(
            read_context_fill(home, None, DEFAULT_WINDOW, Path::new("/s/n.wake")).unwrap(),
            None
        );
        let path = transcript(home, "c-1").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, first_hour().join("\n")).unwrap();
        let fill = read_context_fill(home, None, DEFAULT_WINDOW, Path::new("/s/n.wake"))
            .unwrap()
            .unwrap();
        assert_eq!(fill.occupancy, 347_270);
        assert_eq!(
            read_context_fill(home, Some("c-1"), DEFAULT_WINDOW, Path::new("/s/n.wake")).unwrap(),
            Some(fill)
        );
        assert_eq!(
            read_context_fill(home, Some("c-2"), DEFAULT_WINDOW, Path::new("/s/n.wake")).unwrap(),
            None
        );
        assert!(transcript(home, "../c").is_err());
    }
}
