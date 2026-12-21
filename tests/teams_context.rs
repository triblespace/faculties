use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use faculties::mcp::Faculty;
use faculties::out::{Out, Part};
use faculties::teams::mcp::Teams;
use serde_json::{json, Value};

static NEXT_TEST_PILE: AtomicU64 = AtomicU64::new(0);

const TENANT: &str = "tenant.example";

struct TestPile {
    dir: PathBuf,
    path: PathBuf,
    key: PathBuf,
}

impl TestPile {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_TEST_PILE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "faculties-teams-context-mcp-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.pile");
        let key = dir.join("test.key");
        fs::File::create(&path).unwrap();
        faculties::storage::initialize_signer(&path, Some(&key)).unwrap();
        Self { dir, path, key }
    }

    fn mcp(&self) -> Teams {
        Teams::new(self.path.clone(), Some(self.key.clone()))
    }
}

impl Drop for TestPile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn call(pile: &TestPile, tool: &str, args: Value) -> anyhow::Result<(String, String)> {
    let mut text = String::new();
    let mut notes = String::new();
    pile.mcp().call(
        tool,
        serde_json::to_vec(&args).unwrap().into(),
        &mut Out::new(&mut |part| {
            match part {
                Part::Text { text: chunk } => text.push_str(&chunk),
                Part::Note { text: chunk } => {
                    notes.push_str(&chunk);
                    notes.push('\n');
                }
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        }),
    )?;
    Ok((text, notes))
}

#[test]
fn context_roundtrips_and_auth_status_stays_credential_safe() {
    let pile = TestPile::new();
    let boundary = "Work-only context; keep private conversation out of workplace communication.";
    let (set_stdout, _) = call(
        &pile,
        "teams_context_set",
        json!({"tenant": TENANT, "present_as": "Bulti", "boundary": boundary}),
    )
    .unwrap();
    assert!(set_stdout.contains("present_as: Bulti"));
    assert!(set_stdout.contains(boundary));

    let (show_stdout, _) = call(&pile, "teams_context_show", json!({"tenant": TENANT})).unwrap();
    assert!(show_stdout.contains("present_as: Bulti"));
    assert!(show_stdout.contains("context: professional/work-only"));
    assert!(show_stdout.contains(boundary));

    let (status_stdout, _) =
        call(&pile, "teams_auth_status", json!({"tenant": TENANT})).unwrap();
    assert!(status_stdout.contains("PRESENT AS Bulti"), "{status_stdout}");
    assert!(status_stdout.contains(boundary), "{status_stdout}");
    assert!(status_stdout.contains("tenant: tenant.example"));
    assert!(status_stdout.contains("auth_profile: (unset)"));
}

#[test]
fn outward_mutation_identity_gate_runs_before_auth_or_network() {
    let pile = TestPile::new();
    call(
        &pile,
        "teams_context_set",
        json!({"tenant": TENANT, "present_as": "Bulti", "boundary": "Work-only boundary"}),
    )
    .unwrap();

    for (tool, args) in [
        (
            "teams_send",
            json!({"tenant": TENANT, "present_as": "OtherPersona", "chat_id": "chat-id", "text": "hello"}),
        ),
        (
            "teams_presence_set",
            json!({"tenant": TENANT, "present_as": "OtherPersona", "availability": "Available"}),
        ),
        (
            "teams_chat_invite",
            json!({"tenant": TENANT, "present_as": "OtherPersona", "chat_id": "chat-id", "user_id": "user-id"}),
        ),
        (
            "teams_chat_create",
            json!({"tenant": TENANT, "present_as": "OtherPersona", "user_ids": ["user-id"]}),
        ),
    ] {
        let error = format!("{:#}", call(&pile, tool, args).unwrap_err());
        assert!(error.contains("presentation mismatch"), "{tool}: {error}");
        assert!(!error.contains("graph.microsoft.com"), "{tool}: {error}");
    }
}
