//! Real local collections exercising typed operations and their two frontends.
//! No process-global environment mutation, model execution, or network fixture.

use faculties::storage::FactView;
use std::fs;
use std::path::PathBuf;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use anybytes::Bytes;
use anyhow::Result;
use faculties::collection_names::open_configured;
use faculties::mcp::{Faculty, InvalidArguments};
use faculties::message::{
    mcp, AckAllOptions, ListOptions, Message, MessageStatus, MessageText, Recipient, SendOptions,
};
use faculties::out::{Out, Part};
use faculties::relations::{self, ProfileInput};
use faculties::schemas::message::{local, DEFAULT_SCOPE_ID, KIND_MESSAGE_ID, KIND_READ_ID};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
use faculties::storage::{
    initialize_signer, load_signer, open_pile_strict, open_pile_strict_as, publish_fragment,
    FactArchive,
};
use triblespace::core::metadata;
use triblespace::macros::{find, pattern};
use triblespace::prelude::*;

struct Fixture {
    directory: tempfile::TempDir,
    pile: PathBuf,
    key: PathBuf,
    alice: Id,
    bob: Id,
    cara: Id,
    group: Id,
    group_snapshot: Id,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("messages.pile");
        let key = directory.path().join("messages.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let [alice, bob, cara, group] = std::array::from_fn(|_| fucid().id);
        let mut fragment = Fragment::empty();
        for (person, label) in [(alice, "Alice"), (bob, "Bob"), (cara, "Cara")] {
            fragment += relations::person_fragment(
                person,
                ProfileInput {
                    label: label.into(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
        }
        let (created, predecessor) =
            relations::group_create_fragment(group, "Original group").unwrap();
        fragment += created;
        let members = relations::group_snapshot_fragment(
            group,
            "Original group",
            &[alice, bob],
            &[predecessor],
        )
        .unwrap();
        let group_snapshot = members.root().unwrap();
        fragment += members;
        publish_fragment(&pile, Some(&key), RELATIONS_SCOPE, fragment).unwrap();
        Self {
            directory,
            pile,
            key,
            alice,
            bob,
            cara,
            group,
            group_snapshot,
        }
    }

    fn messages(&self) -> Message {
        Message::new(self.pile.clone(), Some(self.key.clone()))
    }

    fn mcp(&self) -> mcp::Message {
        mcp::Message::new(self.pile.clone(), Some(self.key.clone()))
    }

    /// Inspect the resident projection without maintenance, so an incomplete
    /// action cannot be repaired by the assertion that is meant to catch it.
    fn message_facts(&self) -> FactArchive {
        let before = fs::metadata(&self.pile).unwrap().len();
        let signer = load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile = open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        let source = open_configured(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key()).unwrap();
        let succinct = pile.attach(source, simple_to_succinct()).unwrap();
        let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let selected = snapshot.attached(rank9).unwrap();
        let facts = selected.facts().unwrap();
        pile.close().unwrap();
        assert_eq!(fs::metadata(&self.pile).unwrap().len(), before);
        facts
    }

    fn assert_projected_message(&self, id: Id) {
        let facts = self.message_facts();
        assert!(find!(
            message: Id,
            pattern!(&facts, [{ ?message @ metadata::tag: &KIND_MESSAGE_ID }])
        )
        .any(|message| message == id));
    }

    fn assert_projected_receipt(&self, id: Id, by: Id) {
        let facts = self.message_facts();
        assert!(find!(
            (message: Id, reader: Id),
            pattern!(&facts, [{
                metadata::tag: &KIND_READ_ID,
                local::about_message: ?message,
                local::reader: ?reader,
            }])
        )
        .any(|receipt| receipt == (id, by)));
    }

    fn message_commits(&self) -> usize {
        let signer = load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile = open_pile_strict(&self.pile).unwrap();
        let collection =
            open_configured(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key()).unwrap();
        let count = collection
            .admitted(&pile.snapshot().unwrap())
            .unwrap()
            .len();
        pile.close().unwrap();
        count
    }
}

fn text(operation: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<String> {
    let mut result = String::new();
    operation(&mut Out::new(&mut |part| {
        let Part::Text { text } = part else {
            panic!("Message must emit text")
        };
        result.push_str(&text);
        Ok(())
    }))?;
    Ok(result)
}

fn call(fixture: &Fixture, name: &str, arguments: serde_json::Value) -> String {
    text(|out| {
        fixture
            .mcp()
            .call(name, serde_json::to_vec(&arguments).unwrap().into(), out)
    })
    .unwrap()
}

#[test]
fn direct_operations_keep_frozen_group_delivery_and_idempotent_receipts() {
    let fixture = Fixture::new();
    let messages = fixture.messages();
    let sent = messages
        .send(&SendOptions {
            from: "Alice",
            to: "Original group",
            text: "The original recipients.\nStill literal.",
        })
        .unwrap();
    assert_eq!(sent.from, fixture.alice);
    assert_eq!(
        sent.recipient,
        Recipient::Group {
            anchor: fixture.group,
            snapshot: fixture.group_snapshot,
            basis: faculties::schemas::message::GROUP_SNAPSHOT_BASIS_WITNESSED,
        }
    );
    // The send itself carries the raw Relations setup and its new Message.
    fixture.assert_projected_message(sent.id);
    let original = messages.list(&ListOptions::new("Bob")).unwrap();
    assert_eq!(original.reader, fixture.bob);
    assert_eq!(original.entries.len(), 1);
    assert_eq!(original.entries[0].id, sent.id);
    assert_eq!(original.entries[0].from, fixture.alice);
    assert_eq!(original.entries[0].status, MessageStatus::Unread);
    assert!(original.entries[0].incoming);
    assert!(!original.entries[0].outgoing);
    assert_eq!(original.entries[0].to_label, "Original group");

    let successor = relations::group_snapshot_fragment(
        fixture.group,
        "Changed group",
        &[fixture.cara],
        &[fixture.group_snapshot],
    )
    .unwrap();
    publish_fragment(
        &fixture.pile,
        Some(&fixture.key),
        RELATIONS_SCOPE,
        successor,
    )
    .unwrap();
    assert!(messages
        .list(&ListOptions::new("Cara"))
        .unwrap()
        .entries
        .is_empty());
    let still_bob = messages.list(&ListOptions::new("Bob")).unwrap();
    assert_eq!(still_bob.entries, original.entries);
    assert_eq!(
        messages
            .list(&ListOptions {
                reader: "Bob",
                unread: true,
                limit: 20
            })
            .unwrap()
            .entries
            .len(),
        1
    );
    assert!(messages.ack(&format!("{:x}", sent.id), "Alice").is_err());

    let ack = messages.ack(&format!("{:x}", sent.id), "Bob").unwrap();
    fixture.assert_projected_receipt(sent.id, fixture.bob);
    assert_eq!(
        (ack.message, ack.reader, ack.already_read),
        (sent.id, fixture.bob, false)
    );
    let committed = fixture.message_commits();
    assert!(
        messages
            .ack(&format!("{:x}", sent.id), "Bob")
            .unwrap()
            .already_read
    );
    assert_eq!(
        fixture.message_commits(),
        committed,
        "repeat ack must not publish"
    );
    assert!(messages
        .ack_all(&AckAllOptions {
            by: "Bob",
            from: None
        })
        .unwrap()
        .message_ids
        .is_empty());
    assert_eq!(fixture.message_commits(), committed);
    // Repeat edits maintained the earlier receipt before checking it. This
    // explicit worker boundary also makes it available to ordinary reads.
    assert!(messages
        .list(&ListOptions {
            reader: "Bob",
            unread: true,
            limit: 20
        })
        .unwrap()
        .entries
        .is_empty());
    assert_eq!(
        original.entries[0].status,
        MessageStatus::Unread,
        "an earlier observation stays unchanged"
    );
}

#[test]
fn a_direct_reminder_wakes_once_and_stays_unread_until_acknowledged() {
    let fixture = Fixture::new();
    let messages = fixture.messages();
    let orient = faculties::orient::Orient::new(fixture.pile.clone(), Some(fixture.key.clone()));
    let send = |to, text| {
        messages
            .send(&SendOptions {
                from: "Alice",
                to,
                text,
            })
            .unwrap()
            .id
    };
    let broadcast = send("Original group", "announcement");
    let direct = send("Alice", "build finished");
    let poll = || text(|out| orient.poll("Alice", false, out)).unwrap();
    let first = poll();
    assert_eq!(first.matches("build finished").count(), 1, "{first}");
    assert!(!first.contains("announcement"));
    assert!(!poll().contains("build finished"));

    let all = messages.list(&ListOptions::new("Alice")).unwrap().entries;
    assert_eq!(all.len(), 2);
    let reminder = all.iter().find(|row| row.id == direct).unwrap();
    assert!(reminder.incoming && reminder.outgoing);
    assert_eq!(reminder.status, MessageStatus::Unread);
    let unread = ListOptions {
        unread: true,
        ..ListOptions::new("Alice")
    };
    assert_eq!(messages.list(&unread).unwrap().entries, [reminder.clone()]);
    assert!(messages.ack(&format!("{broadcast:x}"), "Alice").is_err());
    let ack = messages.ack(&format!("{direct:x}"), "Alice").unwrap();
    assert!(!ack.already_read);
    assert!(messages.list(&unread).unwrap().entries.is_empty());
    assert!(!poll().contains("build finished"));

    let second = send("Alice", "another build");
    let bulk = messages
        .ack_all(&AckAllOptions {
            by: "Alice",
            from: Some("Alice"),
        })
        .unwrap();
    assert_eq!(bulk.message_ids, [second]);
    assert!(!poll().contains("another build"));
}

#[test]
fn bulk_ack_filters_sender_and_outbox_reports_direct_receipts() {
    let fixture = Fixture::new();
    let messages = fixture.messages();
    let alice = messages
        .send(&SendOptions {
            from: "Alice",
            to: "Bob",
            text: "A",
        })
        .unwrap();
    let cara = messages
        .send(&SendOptions {
            from: "Cara",
            to: "Bob",
            text: "C",
        })
        .unwrap();
    let capped = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: false,
            limit: 1,
        })
        .unwrap();
    assert_eq!(capped.entries.len(), 1);
    assert!(capped.truncated);
    let capped_mcp = call(
        &fixture,
        "message_list",
        serde_json::json!({"reader": "Bob", "unread": false, "limit": 1}),
    );
    assert_eq!(capped_mcp.lines().count(), 2, "{capped_mcp}");
    assert!(
        capped_mcp.ends_with(
            "(showing newest 1 matching message(s); more exist — pass a larger limit or limit=0 for all)\n"
        ),
        "{capped_mcp}"
    );
    let exact = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: false,
            limit: 2,
        })
        .unwrap();
    assert_eq!(exact.entries.len(), 2);
    assert!(!exact.truncated);
    let unlimited = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: false,
            limit: 0,
        })
        .unwrap();
    assert_eq!(unlimited.entries.len(), 2);
    assert!(!unlimited.truncated);
    let unlimited_mcp = call(
        &fixture,
        "message_list",
        serde_json::json!({"reader": "Bob", "unread": false, "limit": 0}),
    );
    assert_eq!(unlimited_mcp.lines().count(), 2, "{unlimited_mcp}");
    assert!(!unlimited_mcp.contains("(showing "), "{unlimited_mcp}");
    let before = fixture.message_commits();
    let acknowledged = messages
        .ack_all(&AckAllOptions {
            by: "Bob",
            from: Some("Alice"),
        })
        .unwrap();
    assert_eq!(acknowledged.reader, fixture.bob);
    assert_eq!(acknowledged.message_ids, [alice.id]);
    assert_eq!(fixture.message_commits(), before + 1);
    fixture.assert_projected_receipt(alice.id, fixture.bob);
    // Exact fit on unread=true must not set truncated even though an older read
    // message still sits in Bob's inbox.
    let remaining_one = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: true,
            limit: 1,
        })
        .unwrap();
    assert_eq!(remaining_one.entries.len(), 1);
    assert!(!remaining_one.truncated);
    let remaining = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: true,
            limit: 20,
        })
        .unwrap();
    assert_eq!(
        remaining
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [cara.id]
    );
    let outbox = messages.list(&ListOptions::new("Alice")).unwrap();
    assert_eq!(outbox.entries[0].status, MessageStatus::ReadByRecipient);
    assert!(outbox.entries[0].outgoing);
    assert!(!outbox.entries[0].incoming);
    assert_eq!(
        messages
            .ack_all(&AckAllOptions {
                by: "Bob",
                from: None
            })
            .unwrap()
            .message_ids,
        [cara.id]
    );
}

#[test]
fn settled_identity_shares_receipts_without_rewriting_attribution() {
    let fixture = Fixture::new();
    let messages = fixture.messages();
    let sent = messages
        .send(&SendOptions {
            from: "Alice",
            to: "Bob",
            text: "@- is literal in the library too",
        })
        .unwrap();
    let id = format!("{:x}", sent.id);
    assert!(!messages.ack(&id, "Bob").unwrap().already_read);
    let committed = fixture.message_commits();
    let identity =
        relations::identity_verdict_fragment(fixture.bob, fixture.cara, true, &[]).unwrap();
    publish_fragment(&fixture.pile, Some(&fixture.key), RELATIONS_SCOPE, identity).unwrap();
    let receipt = messages.ack(&id, "Cara").unwrap();
    assert_eq!(receipt.reader, fixture.cara);
    assert!(receipt.already_read);
    assert_eq!(fixture.message_commits(), committed);
    // The maintained identity shares receipt visibility without rewriting the
    // original message's attribution or publishing a second receipt.
    let observed = messages.list(&ListOptions::new("Cara")).unwrap();
    assert_eq!(observed.entries.len(), 1);
    assert_eq!(
        (observed.entries[0].from, observed.entries[0].to),
        (fixture.alice, fixture.bob)
    );
    assert_eq!(observed.entries[0].status, MessageStatus::Read);
    assert_eq!(
        observed.entries[0].body,
        MessageText::Text("@- is literal in the library too".to_owned())
    );
}

#[test]
fn mcp_text_is_literal_and_sender_and_host_configuration_are_never_implicit() {
    let fixture = Fixture::new();
    let source = fixture.directory.path().join("not-message-content.txt");
    fs::write(&source, "must not be read by MCP").unwrap();
    let literal_path = format!("@{}", source.display());
    for literal in ["@-", literal_path.as_str()] {
        call(
            &fixture,
            "message_send",
            serde_json::json!({"from":"Alice","to":"Bob","text":literal}),
        );
    }
    let received = fixture.messages().list(&ListOptions::new("Bob")).unwrap();
    assert_eq!(received.entries.len(), 2);
    for literal in ["@-", literal_path.as_str()] {
        assert!(received
            .entries
            .iter()
            .any(|entry| entry.body == MessageText::Text(literal.to_owned())));
    }
    assert!(received
        .entries
        .iter()
        .all(|entry| entry.from == fixture.alice));

    let missing = fixture.directory.path().join("never-open.pile");
    let adapter = mcp::Message::new(missing.clone(), None);
    assert_eq!(
        adapter
            .tools()
            .iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>(),
        [
            "message_send",
            "message_list",
            "message_ack",
            "message_ack_all"
        ]
    );
    let send_schema: serde_json::Value =
        serde_json::from_str(adapter.tools()[0].input_schema).unwrap();
    assert!(send_schema["required"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("from")));
    for (tool, arguments) in [
        (
            "message_send",
            r#"{"to":"Bob","text":"no implicit sender"}"#,
        ),
        (
            "message_send",
            r#"{"from":"Alice","from":"Cara","to":"Bob","text":"x"}"#,
        ),
        ("message_send", r#"{"from":"Alice","to":"Bob","text":7}"#),
        ("message_send", r#"{"from":"Alice","to":"Bob","text":" "}"#),
        (
            "message_send",
            r#"{"from":"Alice","to":"Bob","path":"/etc/passwd"}"#,
        ),
        ("message_list", r#"{"reader":"Bob","unread":"true"}"#),
        ("message_list", r#"{"reader":"Bob","limit":-1}"#),
        ("message_list", r#"{"reader":"Bob","pile":"other.pile"}"#),
        ("message_ack", r#"{"id":"x","by":"Bob","key":"other.key"}"#),
        ("message_ack_all", r#"{"by":"Bob","from":9}"#),
    ] {
        let error = text(|out| adapter.call(tool, Bytes::from(arguments.as_bytes().to_vec()), out))
            .unwrap_err();
        assert!(
            error.chain().any(|cause| cause.is::<InvalidArguments>()),
            "{tool}: {error:#}"
        );
        assert!(!missing.exists());
    }
}

#[test]
fn explicit_mcp_renders_list_and_receipts() {
    let fixture = Fixture::new();
    let sent = fixture
        .messages()
        .send(&SendOptions {
            from: "Alice",
            to: "Bob",
            text: "first\nsecond\r\nGrüße",
        })
        .unwrap();
    let mcp_list = call(
        &fixture,
        "message_list",
        serde_json::json!({"reader":"Bob"}),
    );
    assert!(mcp_list.contains("(unread) first\\nsecond\\nGrüße"));
    let id = format!("{:x}", sent.id);
    let ack = call(
        &fixture,
        "message_ack",
        serde_json::json!({"id":id,"by":"Bob"}),
    );
    assert_eq!(ack, format!("Marked {id} as read by {:x}.\n", fixture.bob));
    let mcp_ack = call(
        &fixture,
        "message_ack",
        serde_json::json!({"id":id,"by":"Bob"}),
    );
    assert!(mcp_ack.contains("was already read"));
    let ack_all = call(&fixture, "message_ack_all", serde_json::json!({"by":"Bob"}));
    assert!(ack_all.contains("No unread messages"), "{ack_all}");
}

#[test]
fn emission_failure_does_not_retry_a_completed_send() {
    let fixture = Fixture::new();
    let before = fixture.message_commits();
    let mut emissions = 0;
    let error = fixture
        .mcp()
        .call(
            "message_send",
            Bytes::from(br#"{"from":"Alice","to":"Bob","text":"one publication"}"#.to_vec()),
            &mut Out::new(&mut |_| {
                emissions += 1;
                anyhow::bail!("closed output")
            }),
        )
        .unwrap_err();
    assert_eq!(emissions, 1);
    assert!(error.to_string().contains("closed output"));
    assert_eq!(fixture.message_commits(), before + 1);
    let received = fixture.messages().list(&ListOptions::new("Bob")).unwrap();
    assert_eq!(received.entries.len(), 1);
    assert_eq!(
        received.entries[0].body,
        MessageText::Text("one publication".to_owned())
    );
}

#[test]
fn list_truncation_lookahead_ignores_duplicates_and_bodyless_envelopes_but_counts_unavailable_blobs(
) {
    use faculties::message as message_mod;
    use triblespace::macros::entity;
    use triblespace::prelude::blobencodings::UTF8String;
    use triblespace::prelude::inlineencodings::Handle;
    use triblespace::prelude::{Inline, IntoBlob, TryToInline};

    let point = |secs: f64| -> message_mod::IntervalValue {
        let epoch = hifitime::Epoch::from_unix_seconds(secs);
        (epoch, epoch).try_to_inline().unwrap()
    };

    let fixture = Fixture::new();
    let messages = fixture.messages();

    // 1. Single direct self-mail: two raw witnesses (inbox + outbox), exact fit at limit=1.
    let (self_frag, _) = message_mod::message_fragment(
        fixture.bob,
        &Recipient::Person(fixture.bob),
        "only self-mail",
        point(1_700_000_300.0),
    );
    publish_fragment(
        &fixture.pile,
        Some(&fixture.key),
        DEFAULT_SCOPE_ID,
        self_frag,
    )
    .unwrap();
    let solo = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: false,
            limit: 1,
        })
        .unwrap();
    assert_eq!(solo.entries.len(), 1);
    assert!(!solo.truncated);
    assert!(!call(
        &fixture,
        "message_list",
        serde_json::json!({"reader": "Bob", "unread": false, "limit": 1})
    )
    .contains("(showing "));

    // 2. Older envelope without a typed `body` fact must leave truncated=false.
    let bodyless_id = fucid().id;
    let bodyless = entity! { ExclusiveId::force_ref(&bodyless_id) @
        metadata::tag: &KIND_MESSAGE_ID,
        local::from: fixture.alice,
        local::to: fixture.bob,
        metadata::created_at: point(1_700_000_250.0),
    };
    publish_fragment(
        &fixture.pile,
        Some(&fixture.key),
        DEFAULT_SCOPE_ID,
        bodyless,
    )
    .unwrap();
    let with_bodyless = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: false,
            limit: 1,
        })
        .unwrap();
    assert_eq!(with_bodyless.entries.len(), 1);
    assert!(!with_bodyless.truncated);

    // 3. Older qualifying envelope whose body handle's bytes are unavailable sets truncated=true.
    let missing_handle: Inline<Handle<UTF8String>> =
        "never arrived".to_owned().to_blob().get_handle();
    let missing_frag = message_mod::envelope_fragment(
        fixture.alice,
        fixture.bob,
        missing_handle,
        point(1_700_000_200.0),
        None,
        None,
    );
    let older_id = missing_frag.root().unwrap();
    publish_fragment(
        &fixture.pile,
        Some(&fixture.key),
        DEFAULT_SCOPE_ID,
        missing_frag,
    )
    .unwrap();
    for unread in [false, true] {
        let listed = messages
            .list(&ListOptions {
                reader: "Bob",
                unread,
                limit: 1,
            })
            .unwrap();
        assert_eq!(listed.entries.len(), 1);
        assert!(listed.truncated, "unread={unread}");
    }

    // 4. Acknowledging only the older message clears truncated on unread=true, limit=1.
    messages.ack(&format!("{older_id:x}"), "Bob").unwrap();
    let unread_after = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: true,
            limit: 1,
        })
        .unwrap();
    assert_eq!(unread_after.entries.len(), 1);
    assert!(!unread_after.truncated);
    let all_after = messages
        .list(&ListOptions {
            reader: "Bob",
            unread: false,
            limit: 1,
        })
        .unwrap();
    assert_eq!(all_after.entries.len(), 1);
    assert!(all_after.truncated);
}
