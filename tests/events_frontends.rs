//! Typed Events operations and resident frontend contracts. No network, model,
//! device, process-global timezone, or environment changes are used.
use anybytes::Bytes;
use anyhow::{anyhow, Result};
use faculties::collection_names::open_configured;
use faculties::events::{
    self, mcp, AddOptions, CalendarInput, Events, IngestOptions, STATUS_CANCELLED,
    STATUS_CONFIRMED,
};
use faculties::mcp::{Faculty, InvalidArguments};
use faculties::out::{Out, Part};
use faculties::schemas::planner::DEFAULT_SCOPE_ID;
use faculties::storage::{initialize_signer, load_signer, open_pile_strict};
use std::fs;
use std::path::PathBuf;
use triblespace::prelude::*;

struct Fixture {
    directory: tempfile::TempDir,
    pile: PathBuf,
    key: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("planner.pile");
        let key = directory.path().join("planner.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            directory,
            pile,
            key,
        }
    }
    fn operations(&self) -> Events {
        Events::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn adapter(&self) -> mcp::Events {
        mcp::Events::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn commits(&self) -> usize {
        let signer = load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile = open_pile_strict(&self.pile).unwrap();
        let source = open_configured(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key()).unwrap();
        let count = source.admitted(&pile.snapshot().unwrap()).unwrap().len();
        pile.close().unwrap();
        count
    }
}
fn collect(operation: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<String> {
    let mut text = String::new();
    operation(&mut Out::new(&mut |part| {
        let Part::Text { text: part } = part else {
            panic!("Events emits text");
        };
        text.push_str(&part);
        Ok(())
    }))?;
    Ok(text)
}
fn json(value: serde_json::Value) -> Bytes {
    Bytes::from(serde_json::to_vec(&value).unwrap())
}
fn calendar(uid: &str, title: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:{title}\r\nDTSTART:20260809T120000Z\r\nDTEND:20260809T130000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
}
fn window() -> events::Window {
    events::event_window("2026-08-09", Some("2026-08-10")).unwrap()
}

#[test]
fn direct_add_and_initial_note_are_one_publication_and_cancel_is_monotone() {
    let fixture = Fixture::new();
    let events = fixture.operations();
    let mut input = AddOptions::new(
        "meeting",
        events::event_window("2026-08-09T12:00", None).unwrap(),
    );
    input.description = Some("@/literal-description".into());
    input.note = Some("@-".into());
    let receipt = events.add(&input).unwrap();
    assert!(receipt.note.is_some());
    assert_eq!(fixture.commits(), 1);
    let id = format!("{:x}", receipt.event);
    let detail = events.show(&id).unwrap();
    assert_eq!(detail.uid, receipt.uid);
    assert_eq!(detail.description.as_deref(), Some("@/literal-description"));
    assert_eq!(detail.value.notes[0].row.id, receipt.note.unwrap());
    assert_eq!(detail.value.notes[0].text, "@-");
    assert_eq!(events.list(window(), false).unwrap().len(), 1);
    assert!(!events.cancel(&id).unwrap().already_cancelled);
    assert!(events.cancel(&id).unwrap().already_cancelled);
    assert_eq!(fixture.commits(), 2);
    let detail = events.show(&id).unwrap();
    assert_eq!(detail.status, STATUS_CONFIRMED);
    assert!(detail.cancelled);
    assert!(events.list(window(), false).unwrap().is_empty());
    assert_eq!(
        events.list(window(), true).unwrap()[0].status,
        STATUS_CANCELLED
    );
}

#[test]
fn resident_ingest_stages_full_batch_and_keeps_changed_definitions_as_versions() {
    let fixture = Fixture::new();
    let events = fixture.operations();
    let a = calendar("a@example", "first");
    let b = calendar("b@example", "second");
    let receipt = events
        .ingest(
            &[
                CalendarInput {
                    name: "first.ics",
                    text: &a,
                },
                CalendarInput {
                    name: "same-again.ics",
                    text: &a,
                },
                CalendarInput {
                    name: "second.ics",
                    text: &b,
                },
            ],
            IngestOptions::default(),
        )
        .unwrap();
    assert_eq!(
        (receipt.imported.len(), receipt.total, receipt.duplicates),
        (2, 3, 1)
    );
    assert_eq!(fixture.commits(), 1);
    let with_sequence = a.replace("SUMMARY:first", "SUMMARY:first\r\nSEQUENCE:99");
    let again = events
        .ingest(
            &[CalendarInput {
                name: "later-sequence.ics",
                text: &with_sequence,
            }],
            IngestOptions::default(),
        )
        .unwrap();
    // A later SEQUENCE is a new definition of the same event: a new version,
    // published beside the first, never a refused conflict.
    assert_eq!(
        (again.imported.len(), again.total, again.duplicates),
        (1, 1, 0)
    );
    assert_eq!(fixture.commits(), 2);
    assert_eq!(events.list(window(), false).unwrap().len(), 2);
    let new = calendar("not-published@example", "staged only");
    let conflict = calendar("a@example", "changed");
    let both = events
        .ingest(
            &[
                CalendarInput {
                    name: "new-first.ics",
                    text: &new,
                },
                CalendarInput {
                    name: "conflict-later.ics",
                    text: &conflict,
                },
            ],
            IngestOptions::default(),
        )
        .unwrap();
    // A changed definition under a known UID is another version, not an error;
    // the SEQUENCE:99 version stays current, so a@example still lists once.
    assert_eq!(
        (both.imported.len(), both.total, both.duplicates),
        (2, 2, 0)
    );
    assert_eq!(fixture.commits(), 3);
    assert_eq!(events.list(window(), false).unwrap().len(), 3);
    let malformed = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:missing uid\r\nDTSTART:20260809T120000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    assert!(events
        .ingest(
            &[
                CalendarInput {
                    name: "new-first.ics",
                    text: &new
                },
                CalendarInput {
                    name: "invalid-later.ics",
                    text: malformed
                },
            ],
            IngestOptions::default()
        )
        .is_err());
    // A malformed document still refuses the whole batch: nothing published.
    assert_eq!(fixture.commits(), 3);
}

#[test]
fn mcp_resident_names_and_notes_are_literal_and_reports_match_cli() {
    let fixture = Fixture::new();
    let sentinel = fixture.directory.path().join("untouched.ics");
    fs::write(&sentinel, "not the calendar supplied to MCP").unwrap();
    let ics = calendar("resident@example", "resident");
    collect(|out| {
        fixture.adapter().call(
            "events_ingest",
            json(serde_json::json!({
                "documents":[{"name":sentinel.to_str().unwrap(),"text":ics}]
            })),
            out,
        )
    })
    .unwrap();
    assert_eq!(
        fs::read_to_string(&sentinel).unwrap(),
        "not the calendar supplied to MCP"
    );
    let events = fixture.operations();
    let event = events.list(window(), false).unwrap()[0].event_id;
    let id = format!("{event:x}");
    collect(|out| {
        fixture.adapter().call(
            "events_note",
            json(serde_json::json!({"id":id,"text":"@-"})),
            out,
        )
    })
    .unwrap();
    assert_eq!(events.show(&id).unwrap().value.notes[0].text, "@-");
    for (tool, args) in [
        ("events_show", serde_json::json!({"id":id})),
        (
            "events_list",
            serde_json::json!({"from":"2026-08-09","to":"2026-08-10"}),
        ),
        ("events_resolve", serde_json::json!({"prefix":id})),
    ] {
        let mcp = collect(|out| fixture.adapter().call(tool, json(args), out)).unwrap();
        assert!(!mcp.is_empty(), "{tool}");
    }
    let after = events::chrono_to_epoch(events::parse_iso8601("2026-08-09T11:00:00Z").unwrap());
    let next = events.next(Some(after)).unwrap();
    let direct = collect(|out| {
        events::presentation::occurrences(next.as_ref().map_or(&[], std::slice::from_ref), out)
    })
    .unwrap();
    let mcp = collect(|out| {
        fixture.adapter().call(
            "events_next",
            json(serde_json::json!({"after":"2026-08-09T11:00:00Z"})),
            out,
        )
    })
    .unwrap();
    assert_eq!(direct, mcp);
}

#[test]
fn explicit_utc_and_typed_argument_constraints_hold_before_storage() {
    let date = events::event_window("2026-08-09", None).unwrap();
    let explicit =
        events::event_window("2026-08-09T00:00:00Z", Some("2026-08-10T00:00:00Z")).unwrap();
    assert_eq!(date, explicit);
    let naive = events::event_window("2026-08-09T12:00", None).unwrap();
    let zoned = events::event_window(
        "2026-08-09T14:00:00+02:00",
        Some("2026-08-09T15:00:00+02:00"),
    )
    .unwrap();
    assert_eq!(naive, zoned);
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing.pile");
    let adapter = mcp::Events::new(missing.clone(), None);
    for (tool, args) in [
        (
            "events_add",
            r#"{"summary":"x","from":"2026-08-09","status":"maybe"}"#,
        ),
        (
            "events_add",
            r#"{"summary":"x","from":"2026-08-10","to":"2026-08-09"}"#,
        ),
        (
            "events_add",
            r#"{"summary":"x","summary":"duplicate","from":"2026-08-09"}"#,
        ),
        (
            "events_list",
            r#"{"from":"2026-08-09","to":"2026-08-10","timezone":"host"}"#,
        ),
        (
            "events_note",
            r#"{"id":"ab","text":"literal","file":"/host"}"#,
        ),
        ("events_show", r#"{"id":"@-"}"#),
        ("events_add", r#"{"summary":"x","from":"2026-09-10","tags":["   "]}"#),
        ("events_list", r##"{"from":"2026-09-01","to":"2026-09-30","tags":["#"]}"##),
        ("events_next", r#"{"tags":["   "]}"#),
        ("events_cancel", r#"{"id":""}"#),
        (
            "events_ingest",
            r#"{"documents":[{"name":"x","text":"literal","path":"/host"}]}"#,
        ),
        ("events_ingest", r#"{"documents":[]}"#),
        ("events_resolve", r#"{"prefix":"ab","pile":"/host"}"#),
    ] {
        let error = adapter
            .call(
                tool,
                Bytes::from(args.as_bytes().to_vec()),
                &mut Out::new(&mut |_| panic!("invalid args must not emit")),
            )
            .unwrap_err();
        assert!(
            error.downcast_ref::<InvalidArguments>().is_some(),
            "{tool}: {error:#}"
        );
    }
    assert_eq!(adapter.tools().len(), 8);
    assert!(!missing.exists());
}

#[test]
fn output_failure_does_not_repeat_calendar_publication() {
    let fixture = Fixture::new();
    let mut emissions = 0;
    let error = fixture
        .adapter()
        .call(
            "events_ingest",
            json(serde_json::json!({
                "documents":[{"name":"one.ics","text":calendar("once@example","once")}]
            })),
            &mut Out::new(&mut |_| {
                emissions += 1;
                Err(anyhow!("closed emitter"))
            }),
        )
        .unwrap_err();
    assert!(error.to_string().contains("closed emitter"));
    assert_eq!(emissions, 1);
    assert_eq!(fixture.commits(), 1);
    assert_eq!(fixture.operations().list(window(), false).unwrap().len(), 1);
}

#[test]
fn events_mcp_tags_add_show_list_and_next_filter() {
    let fixture = Fixture::new();
    let adapter = fixture.adapter();
    let invoke = |tool: &str, args: serde_json::Value| -> String {
        collect(|out| {
            adapter.call(
                tool,
                Bytes::from_source(args.to_string().into_bytes()),
                out,
            )
        })
        .unwrap()
    };

    let added = invoke(
        "events_add",
        serde_json::json!({
            "summary": "Bremen Startup Pitch",
            "from": "2026-10-12T16:00:00Z",
            "to": "2026-10-12T18:00:00Z",
            "tags": ["#Bremen", "Funding", "bremen"],
        }),
    );
    let id = added.trim().strip_prefix("Added event ").unwrap().to_owned();
    let _other = invoke(
        "events_add",
        serde_json::json!({
            "summary": "Hamburg Design Fair",
            "from": "2026-10-11T10:00:00Z",
            "to": "2026-10-11T12:00:00Z",
            "tags": ["hamburg"],
        }),
    );

    let shown = invoke("events_show", serde_json::json!({ "id": id }));
    assert!(shown.contains("tags:     #bremen #funding"), "{shown}");

    let filtered = invoke(
        "events_list",
        serde_json::json!({
            "from": "2026-10-01T00:00:00Z",
            "to": "2026-10-31T00:00:00Z",
            "tags": ["bremen", "#funding"],
        }),
    );
    assert!(filtered.contains("Bremen Startup Pitch"), "{filtered}");
    assert!(filtered.contains("#bremen #funding"), "{filtered}");
    assert!(!filtered.contains("Hamburg Design Fair"), "{filtered}");

    let next = invoke(
        "events_next",
        serde_json::json!({
            "after": "2026-10-01T00:00:00Z",
            "tags": ["funding"],
        }),
    );
    assert!(next.contains("Bremen Startup Pitch"), "{next}");
    assert!(!next.contains("Hamburg Design Fair"), "{next}");
}
