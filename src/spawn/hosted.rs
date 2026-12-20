//! End evidence and archive sources from the hosted CLI adapters.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use triblespace::core::id::Id;

use super::Exit;

/// Claude Code 2.1.330 reports a hard input limit in its terminal result,
/// even when the result subtype is "success". The rejected call need not
/// have usage. A model reply, account quota, or a signal is not this event.
/// The bound terminal result is the evidence, not the exit code: an unfed
/// Claude exits 1 after it, and a fed one exits when its feeder closes its
/// input after the error result, with whatever code the CLI then chooses.
///
/// The limit has two names. `prompt_too_long` is the API's refusal. With
/// `blocking_limit` the CLI stops before it asks (2.1.353, seen 20 Dec 2026).
/// That name alone doesn't say which limit, so it counts only with the text
/// the CLI gives a full context.
pub(super) fn claude_context_limit(
    result: &[u8],
    launch_session: &str,
    exit: &Exit,
    stopped: bool,
) -> bool {
    if !its_result_stands(exit, stopped) {
        return false;
    }
    // A fed run's report is a stream of events: its last result is read.
    let Some(value) = std::str::from_utf8(result)
        .ok()
        .and_then(super::claude_feed::last_result)
    else {
        return false;
    };
    value["type"] == "result"
        && value["is_error"] == true
        && match value["terminal_reason"].as_str() {
            Some("prompt_too_long") => true,
            Some("blocking_limit") => value["result"] == "Prompt is too long",
            _ => false,
        }
        && value["session_id"].as_str() == Some(launch_session)
}

/// The process exited of itself, with any code: no signal ended it, and not
/// its runtime limit. Its last result then says how its last turn ended.
pub(super) fn ended_by_itself(exit: &Exit) -> bool {
    exit.code.is_some()
        && exit.signal.is_none()
        && exit.result.as_deref() != Some(super::TIMEOUT_RESULT)
}

/// Its last result says how its last turn ended: it exited of itself
/// ([`ended_by_itself`]), or its feeder had it stopped (`stopped`,
/// [`super::TAG_STOPPED_UNEXITED_RUN`]) because it had not exited after its
/// input closed. A feeder closes a Claude's input only after a turn's
/// result, so that result came before the stop, and the stop's signal or
/// code is the stop's, not the agent's. Never its runtime limit.
pub(super) fn its_result_stands(exit: &Exit, stopped: bool) -> bool {
    ended_by_itself(exit) || (stopped && exit.result.as_deref() != Some(super::TIMEOUT_RESULT))
}

/// Typed provider-level error from Claude Code's bound JSON terminal result
/// (quota/rate limit, login/auth expired, API/service outage). Never matches
/// `prompt_too_long` (context limit) or local/hook/task failures.
pub(super) fn claude_provider_error(
    result: &[u8],
    launch_session: &str,
    exit: &Exit,
    stopped: bool,
) -> Option<String> {
    if !its_result_stands(exit, stopped) {
        return None;
    }
    let value = super::claude_feed::last_result(std::str::from_utf8(result).ok()?)?;
    if value["type"] != "result"
        || value["is_error"] != true
        || value["session_id"].as_str() != Some(launch_session)
    {
        return None;
    }
    if let Some(reason) = value["terminal_reason"].as_str() {
        return match reason {
            "rate_limit"
            | "rate_limit_exceeded"
            | "api_error"
            | "overloaded"
            | "overloaded_error"
            | "authentication_failed"
            | "authentication_error"
            | "billing_error"
            | "service_unavailable" => Some(format!("claude {reason}")),
            _ => None,
        };
    }
    let text = value["result"]
        .as_str()
        .or_else(|| value["error"].as_str())?;
    classify_provider_error_text("claude", text)
}

/// Classify explicit provider-level error messages (quota, auth/login,
/// service outage). Never matches generic task/tool errors.
pub(super) fn classify_provider_error_text(provider: &str, text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("prompt_too_long")
        || lower.contains("context_window_exceeded")
        || lower.contains("context length")
        || lower.contains("context window")
    {
        return None;
    }
    if lower.contains("usage limit")
        || lower.contains("hit your limit")
        || lower.contains("weekly limit")
        || lower.contains("usage credits")
        || lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("resource_exhausted")
        || lower.contains("credit balance")
        || lower.contains("too many requests")
        || lower.contains("429")
    {
        return Some(format!("{provider} quota/rate limit"));
    }
    if lower.contains("not logged in")
        || lower.contains("login expired")
        || lower.contains("authentication")
        || lower.contains("unauthenticated")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("oauth")
        || lower.contains("token expired")
        || lower.contains("401")
        || lower.contains("403")
    {
        return Some(format!("{provider} auth/login error"));
    }
    if lower.contains("overloaded")
        || lower.contains("service unavailable")
        || lower.contains("server unavailable")
        || lower.contains("internal server error")
        || lower.contains("bad gateway")
        || lower.contains("gateway timeout")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("529")
    {
        return Some(format!("{provider} service unavailable"));
    }
    None
}

/// Extract the last completed turn's typed error. Earlier failures do not
/// survive a later turn; an unfinished, aborted or mismatched final turn
/// supplies no terminal evidence. Works for exec and app-server rollouts.
fn codex_terminal_error(rollout: &[u8]) -> Option<serde_json::Value> {
    if !rollout.ends_with(b"\n") {
        return None;
    }
    let mut started = None;
    let mut ended = None;
    for line in rollout.split(|&byte| byte == b'\n') {
        // Long tool and media records do not need to be deserialized here.
        if ![
            b"task_started".as_slice(),
            b"task_complete",
            b"turn_aborted",
        ]
        .iter()
        .any(|needle| memchr::memmem::find(line, needle).is_some())
        {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            return None;
        };
        if value["type"] != "event_msg" {
            continue;
        }
        let payload = &value["payload"];
        match payload["type"].as_str() {
            Some("task_started") if started.is_none() || ended.is_some() => {
                ended = None;
                let turn = payload["turn_id"].as_str().filter(|id| is_uuid(id))?;
                started = Some(turn.to_owned());
            }
            Some("task_complete") if ended.is_none() && started.is_some() => {
                if payload["turn_id"].as_str() != started.as_deref() {
                    return None;
                }
                ended = Some(payload["error"].clone());
            }
            Some("task_started" | "task_complete" | "turn_aborted") => return None,
            _ => {}
        }
    }
    ended.filter(|err| !err.is_null())
}

/// Codex 0.171's `exec --json` flattens the error to prose, but the rollout
/// retains the typed terminal error on `task_complete`. Read the exact byte
/// prefix admitted to Archive. Spawn's fresh `exec` runs one top-level turn.
pub(super) fn codex_context_limit(rollout: &[u8]) -> bool {
    codex_terminal_error(rollout)
        .is_some_and(|err| err["codex_error_info"] == "context_window_exceeded")
}

/// Typed provider-level error from the last completed Codex rollout turn
/// (`usage_limit_exceeded`, `unauthorized`, HTTP 401/403/429/5xx, transport
/// or server failures). Never matches `context_window_exceeded` or `"other"`.
pub(super) fn codex_provider_error(rollout: &[u8]) -> Option<String> {
    let err = codex_terminal_error(rollout)?;
    let info = &err["codex_error_info"];
    if let Some(code) = info.as_str() {
        return match code {
            "usage_limit_exceeded"
            | "rate_limit_exceeded"
            | "unauthorized"
            | "http_connection_failed"
            | "response_stream_disconnected"
            | "internal_server_error"
            | "service_unavailable" => Some(format!("codex {code}")),
            _ => None,
        };
    }
    if let Some(map) = info.as_object() {
        for (variant, inner) in map {
            if let Some(status) = inner["http_status_code"].as_u64() {
                if matches!(status, 401 | 403 | 429 | 500 | 502 | 503 | 504 | 529) {
                    return Some(format!("codex {variant} (http {status})"));
                }
            }
        }
        if let Some(status) = info["http_status_code"].as_u64() {
            if matches!(status, 401 | 403 | 429 | 500 | 502 | 503 | 504 | 529) {
                return Some(format!("codex http {status}"));
            }
        }
    }
    None
}

/// Spawn calls plain `codex exec` in this home for exactly one run. The
/// preceding run's home remains available for a settlement retry.
pub(super) fn codex_home(state: &Path, name: &str, run: Id) -> PathBuf {
    state.join(format!("{name}.{run:x}.codex"))
}

pub(super) struct CodexRollout {
    pub session: String,
    pub path: PathBuf,
}

#[derive(Deserialize)]
struct CodexHeader {
    #[serde(rename = "type")]
    kind: String,
    payload: CodexSession,
}

#[derive(Deserialize)]
struct CodexSession {
    id: String,
    session_id: Option<String>,
    source: serde_json::Value,
    forked_from_id: Option<String>,
}

/// Find the run's single top-level exec rollout. Child threads can write
/// beside it. Several top-level candidates are ambiguous, even if one is
/// newer. The archive uses the conversation ID and the filename uses the
/// rollout ID. They are distinct when the provider writes both.
pub(super) fn codex_rollout(home: &Path) -> Result<Option<CodexRollout>> {
    codex_rollout_for(home, None)
}

/// app-server binds its exact conversation before settlement. Its client
/// source label is analytics, not identity. Unbound legacy exec still uses
/// the sole top-level exec rollout in its isolated home.
pub(super) fn codex_rollout_for(home: &Path, bound: Option<&str>) -> Result<Option<CodexRollout>> {
    let sessions = home.join("sessions");
    let mut directories = vec![sessions.clone()];
    for _ in 0..3 {
        let mut children = Vec::new();
        for directory in directories {
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if directory == sessions && error.kind() == ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => return Err(error).context("read Codex session directory"),
            };
            for entry in entries {
                let entry = entry.context("read Codex session directory entry")?;
                let name = entry.file_name();
                if name.as_encoded_bytes().iter().all(u8::is_ascii_digit)
                    && entry.file_type()?.is_dir()
                {
                    children.push(entry.path());
                }
            }
        }
        directories = children;
    }
    let mut found = None;
    for day in directories {
        for entry in fs::read_dir(day).context("read Codex rollout directory")? {
            let entry = entry.context("read Codex rollout directory entry")?;
            let filename = entry.file_name();
            let Some(name) = filename.to_str() else {
                continue;
            };
            if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                continue;
            }
            if !entry.file_type()?.is_file() {
                bail!("a Codex rollout is not an ordinary file");
            }
            let path = entry.path();
            let mut line = String::new();
            BufReader::new(File::open(&path).context("open Codex rollout header")?)
                .read_line(&mut line)
                .context("read Codex rollout header")?;
            if !line.ends_with('\n') {
                bail!("a Codex rollout header is incomplete");
            }
            let header: CodexHeader = serde_json::from_str(&line).map_err(|error| {
                anyhow::anyhow!(
                    "malformed Codex rollout header at column {}",
                    error.column()
                )
            })?;
            if header.kind != "session_meta" {
                bail!("a Codex rollout does not open with session metadata");
            }
            let payload = header.payload;
            if payload.forked_from_id.is_some() {
                continue;
            }
            let session = payload.session_id.unwrap_or_else(|| payload.id.clone());
            if match bound {
                Some(bound) => session != bound,
                None => payload.source != "exec",
            } {
                continue;
            }
            if !is_uuid(&session)
                || !is_uuid(&payload.id)
                || !name.ends_with(&format!("-{}.jsonl", payload.id))
            {
                bail!("a Codex rollout header does not identify that rollout and session");
            }
            if found.is_some() {
                bail!("the Codex run has several top-level exec rollouts");
            }
            found = Some(CodexRollout { session, path });
        }
    }
    Ok(found)
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SESSION: &str = "019c3438-070a-7070-9080-000000000001";
    const ROLLOUT: &str = "019c3438-070a-7070-9080-000000000002";
    const PEER: &str = "019c3438-070a-7070-9080-000000000003";

    #[test]
    fn terminal_claude_capacity_requires_the_bound_result_and_an_exit_of_its_own() {
        let mut result = json!({
            "type": "result", "subtype": "success", "is_error": true,
            "terminal_reason": "prompt_too_long", "session_id": SESSION,
            "usage": {}, "modelUsage": {}
        });
        let exit = Exit::from_systemd("exited", "1", "exit-code");
        let qualifies = |value: &serde_json::Value, exit: &Exit| {
            claude_context_limit(value.to_string().as_bytes(), SESSION, exit, false)
        };
        assert!(qualifies(&result, &exit));
        assert!(!qualifies(
            &result,
            &Exit::from_systemd("killed", "TERM", "signal")
        ));
        assert!(!qualifies(
            &result,
            &Exit::from_systemd("exited", "1", "timeout")
        ));
        // A fed Claude's exit after its feeder closed its input on the
        // error result: the result is the evidence, not the code.
        assert!(qualifies(
            &result,
            &Exit::from_systemd("exited", "0", "success")
        ));
        for reason in [
            "completed",
            "api_error",
            "hook_stopped",
            "aborted_streaming",
            "blocking_limit",
        ] {
            result["terminal_reason"] = json!(reason);
            assert!(!qualifies(&result, &exit), "{reason}");
        }
        result["terminal_reason"] = json!("prompt_too_long");
        result["is_error"] = json!(false);
        assert!(!qualifies(&result, &exit));
        result["is_error"] = json!(true);
        result["session_id"] = json!(PEER);
        assert!(!qualifies(&result, &exit));
        result.as_object_mut().unwrap().remove("terminal_reason");
        assert!(!qualifies(&result, &exit));
        assert!(!claude_context_limit(
            b"prompt is too long",
            SESSION,
            &exit,
            false
        ));
    }

    /// The end of run bad8d5f6 on 20 Dec 2026: the CLI refused the next call
    /// itself, a background task outlived the closed input and reported after
    /// the result, and the feeder had the process stopped.
    #[test]
    fn a_claude_that_blocks_at_its_own_limit_ended_its_context() {
        let stopped = Exit::from_systemd("exited", "143", "exit-code");
        let ended = |reason: &str, text: &str| {
            let result = json!({"type": "result", "subtype": "success", "is_error": true,
                "terminal_reason": reason, "stop_reason": "stop_sequence",
                "result": text, "session_id": SESSION});
            let log = format!(
                "{result}\n{}\n{}\n",
                json!({"type": "keep_alive"}),
                json!({"type": "system", "subtype": "task_notification", "session_id": SESSION}),
            );
            claude_context_limit(log.as_bytes(), SESSION, &stopped, true)
        };
        assert!(ended("blocking_limit", "Prompt is too long"));
        assert!(!ended("blocking_limit", "Something else is blocked"));
        assert!(!ended("completed", "Prompt is too long"));
    }

    /// luzuv's open item: a Claude whose feeder closed its input after an
    /// error result, and had it stopped when it did not exit. The stop's
    /// signal is not the agent's end; the bound result before it is. Its
    /// runtime limit, or a signal no feeder asked for, still reads nothing.
    #[test]
    fn a_claude_its_feeder_stopped_is_judged_by_its_result() {
        let result = |reason: &str| {
            json!({"type": "result", "is_error": true, "terminal_reason": reason,
                "session_id": SESSION})
            .to_string()
        };
        let signal = Exit::from_systemd("killed", "TERM", "signal");
        let timeout = Exit::from_systemd("killed", "TERM", "timeout");
        let limit = result("prompt_too_long");
        let rate = result("rate_limit");
        assert!(claude_context_limit(
            limit.as_bytes(),
            SESSION,
            &signal,
            true
        ));
        assert!(!claude_context_limit(
            limit.as_bytes(),
            SESSION,
            &signal,
            false
        ));
        assert!(!claude_context_limit(
            limit.as_bytes(),
            SESSION,
            &timeout,
            true
        ));
        assert_eq!(
            claude_provider_error(rate.as_bytes(), SESSION, &signal, true).as_deref(),
            Some("claude rate_limit")
        );
        assert!(claude_provider_error(rate.as_bytes(), SESSION, &signal, false).is_none());
        assert!(claude_provider_error(rate.as_bytes(), SESSION, &timeout, true).is_none());
        // Still only its own session's result.
        let peer = json!({"type": "result", "is_error": true, "terminal_reason": "rate_limit",
            "session_id": PEER})
        .to_string();
        assert!(claude_provider_error(peer.as_bytes(), SESSION, &signal, true).is_none());
    }

    fn rollout(home: &Path, id: &str, session: &str, source: serde_json::Value) -> PathBuf {
        let day = home.join("sessions/2026/11/29");
        fs::create_dir_all(&day).unwrap();
        let path = day.join(format!("rollout-2026-11-29T12-00-00-{id}.jsonl"));
        let header = json!({
            "type": "session_meta", "timestamp": "2026-11-29T11:00:00Z",
            "payload": { "id": id, "session_id": session, "source": source }
        });
        fs::write(&path, format!("{header}\n")).unwrap();
        path
    }

    #[test]
    fn codex_binds_one_exec_rollout_to_its_conversation_id() {
        let home = tempfile::tempdir().unwrap();
        assert!(codex_rollout(home.path()).unwrap().is_none());
        let path = rollout(home.path(), ROLLOUT, SESSION, json!("exec"));
        rollout(home.path(), PEER, PEER, json!({"subagent": "review"}));
        let found = codex_rollout(home.path()).unwrap().unwrap();
        assert_eq!(found.path, path);
        assert_eq!(found.session, SESSION);
        rollout(home.path(), PEER, PEER, json!("exec"));
        assert!(codex_rollout(home.path()).is_err());
    }

    #[test]
    fn codex_never_selects_an_incomplete_or_misnamed_rollout() {
        let home = tempfile::tempdir().unwrap();
        let path = rollout(home.path(), ROLLOUT, SESSION, json!("exec"));
        let wrong = path.with_file_name(format!("rollout-2026-11-29T12-00-00-{PEER}.jsonl"));
        fs::rename(path, &wrong).unwrap();
        assert!(codex_rollout(home.path()).is_err());
        fs::write(wrong, b"{").unwrap();
        assert!(codex_rollout(home.path()).is_err());
    }

    #[test]
    fn codex_capacity_is_the_typed_terminal_reason_of_the_one_bound_turn() {
        let event = |payload| format!("{}\n", json!({"type": "event_msg", "payload": payload}));
        let started = event(json!({"type": "task_started", "turn_id": ROLLOUT}));
        let end = |turn, code: serde_json::Value| {
            event(json!({
                "type": "task_complete", "turn_id": turn, "error": {
                    "message": "fixture diagnostic", "codex_error_info": code
                }
            }))
        };
        let capacity = end(ROLLOUT, json!("context_window_exceeded"));
        let matches =
            |terminal: &str| codex_context_limit(format!("{started}{terminal}").as_bytes());
        assert!(matches(&capacity));
        assert!(!matches(&end(PEER, json!("context_window_exceeded"))));
        assert!(!matches(&end(
            ROLLOUT,
            json!({"response_too_many_failed_attempts": {"http_status_code": 429}})
        )));
        assert!(!matches(&end(ROLLOUT, json!("other"))));
        assert!(!matches(&event(
            json!({"type": "task_complete", "turn_id": ROLLOUT})
        )));
        assert!(!matches(&event(
            json!({"type": "turn_aborted", "turn_id": ROLLOUT})
        )));
        assert!(!matches(""));
        assert!(!matches(capacity.trim_end()));
        assert!(!matches(&format!("{capacity}{started}")));
        assert!(!matches(&format!("{capacity}{capacity}")));
        assert!(!codex_context_limit(capacity.as_bytes()));
        let later = event(json!({"type": "task_started", "turn_id": PEER}));
        for terminal in [
            String::new(),
            event(json!({"type": "task_complete", "turn_id": PEER})),
            event(json!({"type": "turn_aborted", "turn_id": PEER})),
        ] {
            assert!(!matches(&format!("{capacity}{later}{terminal}")));
        }
        let model_text = json!({"type": "response_item", "payload": {
            "type": "message", "role": "assistant", "content": capacity
        }});
        assert!(!matches(&format!("{model_text}\n")));
    }

    #[test]
    fn provider_error_detection_classifies_quota_auth_outage_and_ignores_limit_or_other() {
        let exit = Exit::from_systemd("exited", "1", "exit-code");
        let claude = |reason: &str, is_error: bool| {
            let v = json!({
                "type": "result", "subtype": "success", "is_error": is_error,
                "terminal_reason": reason, "session_id": SESSION
            });
            claude_provider_error(v.to_string().as_bytes(), SESSION, &exit, false)
        };
        assert_eq!(
            claude("rate_limit", true).as_deref(),
            Some("claude rate_limit")
        );
        assert_eq!(
            claude("authentication_failed", true).as_deref(),
            Some("claude authentication_failed")
        );
        assert_eq!(
            claude("api_error", true).as_deref(),
            Some("claude api_error")
        );
        assert!(claude("prompt_too_long", true).is_none());
        assert!(claude("completed", true).is_none());
        assert!(claude("hook_stopped", true).is_none());
        assert!(claude("rate_limit", false).is_none());
        let v = json!({"type": "result", "is_error": true, "terminal_reason": "overloaded",
            "session_id": SESSION});
        let clean = Exit::from_systemd("exited", "0", "success");
        assert_eq!(
            claude_provider_error(v.to_string().as_bytes(), SESSION, &clean, false).as_deref(),
            Some("claude overloaded")
        );
        let stopped = Exit::from_systemd("killed", "TERM", "signal");
        assert!(
            claude_provider_error(v.to_string().as_bytes(), SESSION, &stopped, false).is_none()
        );
        for text in [
            "You've hit your weekly limit — resets Monday",
            "You are out of usage credits for this billing period",
        ] {
            let v =
                json!({"type": "result", "is_error": true, "result": text, "session_id": SESSION});
            assert_eq!(
                claude_provider_error(v.to_string().as_bytes(), SESSION, &exit, false).as_deref(),
                Some("claude quota/rate limit"),
                "text: {text}"
            );
        }

        let event = |payload| format!("{}\n", json!({"type": "event_msg", "payload": payload}));
        let started = event(json!({"type": "task_started", "turn_id": ROLLOUT}));
        let end = |code: serde_json::Value| {
            let terminal = event(json!({
                "type": "task_complete", "turn_id": ROLLOUT, "error": {
                    "message": "fixture", "codex_error_info": code
                }
            }));
            codex_provider_error(format!("{started}{terminal}").as_bytes())
        };
        assert_eq!(
            end(json!("usage_limit_exceeded")).as_deref(),
            Some("codex usage_limit_exceeded")
        );
        assert_eq!(
            end(json!("unauthorized")).as_deref(),
            Some("codex unauthorized")
        );
        assert!(
            end(json!({"response_too_many_failed_attempts": {"http_status_code": 429}})).is_some()
        );
        assert!(end(json!("context_window_exceeded")).is_none());
        assert!(end(json!("other")).is_none());
    }
}
