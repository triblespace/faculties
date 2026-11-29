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
pub(super) fn claude_context_limit(result: &[u8], launch_session: &str, exit: &Exit) -> bool {
    if !failed_provider_call(exit) {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(result) else {
        return false;
    };
    value["type"] == "result"
        && value["is_error"] == true
        && value["terminal_reason"] == "prompt_too_long"
        && value["session_id"].as_str() == Some(launch_session)
}

pub(super) fn failed_provider_call(exit: &Exit) -> bool {
    exit.code == Some(1) && exit.signal.is_none() && exit.result.as_deref() == Some("exit-code")
}

/// Codex 0.171's `exec --json` flattens the error to prose, but the rollout
/// retains the typed terminal error on `task_complete`. Read the exact byte
/// prefix admitted to Archive. Spawn's fresh `exec` runs one top-level turn.
pub(super) fn codex_context_limit(rollout: &[u8]) -> bool {
    if !rollout.ends_with(b"\n") {
        return false;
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
            return false;
        };
        if value["type"] != "event_msg" {
            continue;
        }
        let payload = &value["payload"];
        match payload["type"].as_str() {
            Some("task_started") if started.is_none() && ended.is_none() => {
                let Some(turn) = payload["turn_id"].as_str().filter(|id| is_uuid(id)) else {
                    return false;
                };
                started = Some(turn.to_owned());
            }
            Some("task_complete") if ended.is_none() && started.is_some() => {
                if payload["turn_id"].as_str() != started.as_deref() {
                    return false;
                }
                ended = Some(payload["error"]["codex_error_info"] == "context_window_exceeded");
            }
            Some("task_started" | "task_complete" | "turn_aborted") => return false,
            _ => {}
        }
    }
    ended == Some(true)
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
            if payload.source != "exec" || payload.forked_from_id.is_some() {
                continue;
            }
            let session = payload.session_id.unwrap_or_else(|| payload.id.clone());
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
    fn terminal_claude_capacity_requires_the_bound_result_and_provider_exit() {
        let mut result = json!({
            "type": "result", "subtype": "success", "is_error": true,
            "terminal_reason": "prompt_too_long", "session_id": SESSION,
            "usage": {}, "modelUsage": {}
        });
        let exit = Exit::from_systemd("exited", "1", "exit-code");
        let qualifies = |value: &serde_json::Value, exit: &Exit| {
            claude_context_limit(value.to_string().as_bytes(), SESSION, exit)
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
        assert!(!qualifies(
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
        assert!(!claude_context_limit(b"prompt is too long", SESSION, &exit));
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
}
