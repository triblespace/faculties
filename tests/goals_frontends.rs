//! Library-first Goals actions, CLI/MCP parity, and transport-specific input.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::PathBuf;
use std::process::{Command, Output};

use anybytes::Bytes;
use anyhow::{bail, Result};
use faculties::collection_names::open_configured;
use faculties::goals::{self, AddOptions, Goals, ListOptions, NoteOptions};
use faculties::mcp::{Faculty, InvalidArguments, Server};
use faculties::out::{Out, Part};
use faculties::schemas::compass::{board, KIND_NOTE_ID, KIND_STATUS_ID};
use faculties::storage::{
    carry_facts, initialize_signer, load_signer, open_pile_strict_as, publish_fragment,
};
use triblespace::core::collection::CollectionSnapshotExt;
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;

struct Fixture {
    directory: tempfile::TempDir,
    pile: PathBuf,
    key: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("compass.pile");
        let key = directory.path().join("compass.key");
        File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            directory,
            pile,
            key,
        }
    }

    fn operations(&self) -> Goals {
        Goals::new(self.pile.clone(), Some(self.key.clone()))
    }

    fn mcp(&self) -> goals::mcp::Goals {
        goals::mcp::Goals::new(self.pile.clone(), Some(self.key.clone()))
    }

    fn snapshot(&self) -> (TribleSet, PileSnapshot) {
        let signer = load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile = Pile::open_as(&self.pile, signer.verifying_key()).unwrap();
        // The whole collection, as the test wrote it: a test may union it;
        // the faculty reads through its stored indexes.
        let collection = open_configured(
            &mut pile,
            faculties::schemas::compass::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let reader = pile.snapshot().unwrap();
        let facts = reader
            .collection(collection)
            .unwrap()
            .view::<TribleSet>()
            .unwrap();
        pile.close().unwrap();
        (facts, reader)
    }

    /// What the maintenance worker does between a write and a read: carry
    /// the Goals and Relations sources through their fact chains and the
    /// Goals status register. Reads see what the worker carried; the test
    /// is the worker here.
    fn carry(&self) {
        let signer = load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile = open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        for scope in [
            faculties::schemas::compass::DEFAULT_SCOPE_ID,
            faculties::schemas::relations::DEFAULT_SCOPE_ID,
        ] {
            let source = open_configured(&mut pile, scope, signer.verifying_key()).unwrap();
            carry_facts(&mut pile, source, &signer);
        }
        let status = goals::status_register_collection(&mut pile, signer.verifying_key()).unwrap();
        pollster::block_on(async { drop(pile.maintain_attached(status, &signer).await.unwrap()) });
        pile.close().unwrap();
    }
}

#[test]
fn goals_source_writer_child_helper() {
    let Ok(pile) = std::env::var("FACULTIES_GOALS_SW_PILE") else {
        return;
    };
    let key = std::env::var("FACULTIES_GOALS_SW_KEY").unwrap();
    let tool = std::env::var("FACULTIES_GOALS_SW_TOOL").unwrap();
    let args = std::env::var("FACULTIES_GOALS_SW_ARGS").unwrap();
    let adapter = goals::mcp::Goals::new(PathBuf::from(pile), Some(PathBuf::from(key)));
    let mut out_text = String::new();
    let mut notes = String::new();
    match adapter.call(
        &tool,
        args.into_bytes().into(),
        &mut Out::new(&mut |part| {
            match part {
                Part::Text { text } => out_text.push_str(&text),
                Part::Note { text } => {
                    notes.push_str(&text);
                    notes.push('\n');
                }
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        }),
    ) {
        Ok(()) => {
            print!("{out_text}");
            eprint!("{notes}");
        }
        Err(error) => {
            eprint!("{notes}{error:#}");
            std::process::exit(1);
        }
    }
}

fn clean_child(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        if name_text.starts_with("TRIBLESPACE_")
            || name_text.starts_with("DRIVE_")
            || matches!(name_text.as_ref(), "PILE" | "PERSONA")
        {
            command.env_remove(name);
        }
    }
}

/// A writer with source WRITE and nothing else appends, and every command
/// succeeds. The CLI opens the store as the writer's key, so the writer is
/// the host of that store: its write attaches what it wrote under its own
/// key -- ATTACHes no other key believes -- and its own reads see it at once,
/// prefixes included. The owner's reads see the same actions from their
/// bytes before its worker attaches them, and after. The attached fact pair
/// and status register name no policy, so there is no grant to give.
#[test]
fn source_writer_appends_actions_and_reads_them_without_view_grants() {
    use faculties::storage::FactRead;
    use triblespace::core::collection::{grant_collection_write, CollectionRecord};

    let fixture = Fixture::new();
    let first = fixture
        .operations()
        .add("resident goal", AddOptions::default())
        .unwrap();
    let first_id = format!("{:x}", first.goal);
    let person = genid().id;
    let (fragment, _, _) = faculties::relations::person_fragment(
        person,
        faculties::relations::ProfileInput {
            label: "source-writer".into(),
            ..Default::default()
        },
    )
    .unwrap();
    publish_fragment(
        &fixture.pile,
        Some(&fixture.key),
        faculties::schemas::relations::DEFAULT_SCOPE_ID,
        fragment,
    )
    .unwrap();
    fixture
        .operations()
        .note(
            &first_id,
            "warm both input chains",
            NoteOptions {
                persona: Some("source-writer"),
                ..Default::default()
            },
        )
        .unwrap();
    // The worker carries both input chains; the owner's next add is ensured
    // by the write itself, so it is readable without a carry.
    fixture.carry();
    fixture.operations().list(ListOptions::default()).unwrap();
    let pending = fixture
        .operations()
        .add("projected at once", AddOptions::default())
        .unwrap();

    let owner = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
    let writer_key = fixture.directory.path().join("source-writer.key");
    initialize_signer(&fixture.pile, Some(&writer_key)).unwrap();
    let writer = load_signer(&fixture.pile, Some(&writer_key)).unwrap();
    let denied_key = fixture.directory.path().join("ungranted.key");
    initialize_signer(&fixture.pile, Some(&denied_key)).unwrap();
    let mut pile = Pile::open_as(&fixture.pile, owner.verifying_key()).unwrap();
    let source = faculties::collection_names::open_configured(
        &mut pile,
        faculties::schemas::compass::DEFAULT_SCOPE_ID,
        owner.verifying_key(),
    )
    .unwrap();
    let relations = faculties::collection_names::open_configured(
        &mut pile,
        faculties::schemas::relations::DEFAULT_SCOPE_ID,
        owner.verifying_key(),
    )
    .unwrap();
    grant_collection_write(&mut pile, source.handle(), &owner, writer.verifying_key()).unwrap();
    let (succinct, rank9) = faculties::storage::attach_fact_indexes(&mut pile, source).unwrap();
    let status = goals::status_register_collection(&mut pile, owner.verifying_key()).unwrap();
    let snapshot = pile.snapshot().unwrap();
    assert!(succinct.policy(&snapshot).is_err());
    assert!(rank9.policy(&snapshot).is_err());
    assert!(status.policy(&snapshot).is_err());
    let facts = snapshot.read_facts(rank9).unwrap();
    assert!(goals::goal_ids(&facts).contains(&first.goal));
    assert!(goals::goal_ids(&facts).contains(&pending.goal));
    drop(snapshot);
    pile.close().unwrap();

    // This command uses a different local host key. Its existing input
    // must be maintained under that host; the owner's ATTACHes are not cover.
    let mut writer_pile = Pile::open_as(&fixture.pile, writer.verifying_key()).unwrap();
    carry_facts(&mut writer_pile, relations, &writer);
    carry_facts(&mut writer_pile, source, &writer);
    pollster::block_on(writer_pile.maintain_attached(status, &writer)).unwrap();
    writer_pile.close().unwrap();

    // The denied command must reach the source-WRITE check, not fail
    // earlier because this third host cannot resolve its persona. Local
    // attachment upkeep grants no source publication authority.
    let denied_signer = load_signer(&fixture.pile, Some(&denied_key)).unwrap();
    let mut denied_pile = Pile::open_as(&fixture.pile, denied_signer.verifying_key()).unwrap();
    carry_facts(&mut denied_pile, relations, &denied_signer);
    denied_pile.close().unwrap();

    let records = || {
        let mut pile = Pile::open(&fixture.pile).unwrap();
        let records = pile
            .snapshot()
            .unwrap()
            .records()
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect::<BTreeSet<_>>();
        pile.close().unwrap();
        records
    };
    let call_as = |key: &std::path::Path, tool: &str, args: serde_json::Value| -> Output {
        let mut command = Command::new(std::env::current_exe().unwrap());
        clean_child(&mut command);
        command
            .args(["--exact", "goals_source_writer_child_helper", "--nocapture"])
            .env("FACULTIES_GOALS_SW_PILE", &fixture.pile)
            .env("FACULTIES_GOALS_SW_KEY", key)
            .env("FACULTIES_GOALS_SW_TOOL", tool)
            .env(
                "FACULTIES_GOALS_SW_ARGS",
                serde_json::to_string(&args).unwrap(),
            )
            .env(
                "TRIBLESPACE_COLLECTION_COMPASS",
                hex::encode(source.handle().raw),
            )
            .env(
                "TRIBLESPACE_COLLECTION_RELATIONS",
                hex::encode(relations.handle().raw),
            )
            .output()
            .unwrap()
    };
    // Each append succeeds and adds one COMMIT by the writer into the source;
    // anything else it adds is an attachment the writer's own store made.
    let check = |before: &BTreeSet<CollectionRecord>, output: &Output| {
        assert!(output.status.success(), "{output:?}");
        let after = records();
        let added: Vec<_> = after.difference(before).copied().collect();
        assert_eq!(
            added
                .iter()
                .filter(|record| matches!(record, CollectionRecord::Commit(_)))
                .count(),
            1,
            "{added:?}"
        );
        assert!(
            added.iter().all(|record| match record {
                CollectionRecord::Commit(commit) =>
                    commit.collection() == source.handle()
                        && commit.public_key().raw == writer.verifying_key().to_bytes(),
                CollectionRecord::Attach(map) =>
                    map.public_key().raw == writer.verifying_key().to_bytes(),
                _ => false,
            }),
            "an append publishes no merge and nothing signed by another key: {added:?}"
        );
        after
    };
    // The goals the root holds.
    let root_goals = || {
        let mut pile = Pile::open(&fixture.pile).unwrap();
        let goals = goals::goal_ids(
            &pile
                .snapshot()
                .unwrap()
                .collection(source)
                .unwrap()
                .view::<TribleSet>()
                .unwrap(),
        );
        pile.close().unwrap();
        goals
    };
    let goals_before = root_goals();
    let before = records();
    let added = call_as(
        &writer_key,
        "goals_add",
        serde_json::json!({
            "persona": "source-writer",
            "title": "appended child",
            "parent": first_id,
            "note": "initial child note",
        }),
    );
    let before = check(&before, &added);
    let child = root_goals()
        .difference(&goals_before)
        .map(|goal| format!("{goal:x}"))
        .collect::<Vec<_>>();
    let [child] = child.as_slice() else {
        panic!("one appended goal, got {child:?}");
    };
    let child = child.as_str();
    let moved = call_as(
        &writer_key,
        "goals_move",
        serde_json::json!({
            "persona": "source-writer",
            "id": first_id,
            "status": "doing",
        }),
    );
    let before = check(&before, &moved);
    let noted = call_as(
        &writer_key,
        "goals_note",
        serde_json::json!({
            "persona": "source-writer",
            "id": first_id,
            "note": "source-only research note",
        }),
    );
    let before = check(&before, &noted);

    let unknown = format!("{:x}", genid().id);
    let missing_goal = call_as(
        &writer_key,
        "goals_move",
        serde_json::json!({
            "persona": "source-writer",
            "id": &unknown[..16],
            "status": "doing",
        }),
    );
    assert!(!missing_goal.status.success());
    let missing_note = call_as(
        &writer_key,
        "goals_note",
        serde_json::json!({
            "persona": "source-writer",
            "id": first_id,
            "note": "invalid supersession",
            "supersedes": [unknown],
        }),
    );
    assert!(!missing_note.status.success());
    let denied = call_as(
        &denied_key,
        "goals_add",
        serde_json::json!({
            "persona": "source-writer",
            "title": "no source grant",
        }),
    );
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr)
            .contains("is not admitted to write the Goals collection"),
        "{denied:?}"
    );
    assert_eq!(records(), before, "a refused command publishes nothing");

    // A prefix resolves against what the writer's store reads, which holds
    // its own writes already; so does a complete id.
    let child_prefix = &child[..16];
    let prefixed = call_as(
        &writer_key,
        "goals_note",
        serde_json::json!({
            "persona": "source-writer",
            "id": child_prefix,
            "note": "found by its prefix",
        }),
    );
    let before = check(&before, &prefixed);
    let forward_reference = call_as(
        &writer_key,
        "goals_note",
        serde_json::json!({
            "persona": "source-writer",
            "id": child,
            "note": "explicit full-ID reference",
        }),
    );
    let before = check(&before, &forward_reference);

    // A priority change reads the frontier this node can see and publishes
    // over it. No read refuses for being behind: there is no globally
    // consistent state to be behind of.
    let priority = call_as(
        &writer_key,
        "goals_prioritize",
        serde_json::json!({
            "persona": "source-writer",
            "higher": first_id,
            "over": format!("{:x}", pending.goal),
        }),
    );
    check(&before, &priority);

    // The owner's stored view remains pending until its maintenance carries
    // the other host's actions. The writer's ATTACHes are not a substitute.
    for carried in [false, true] {
        if carried {
            fixture.carry();
        }
        let listing = fixture
            .operations()
            .list(ListOptions {
                all: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(listing.contains("appended child"), carried, "{listing}");
        assert_eq!(
            fixture
                .operations()
                .show(&first_id)
                .unwrap()
                .text
                .contains("source-only research note"),
            carried
        );
    }
}

fn collect(operation: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<String> {
    let mut text = String::new();
    operation(&mut Out::new(&mut |part| {
        match part {
            Part::Text { text: part } => text.push_str(&part),
            other => panic!("Goals emitted non-text output: {other:?}"),
        }
        Ok(())
    }))?;
    Ok(text)
}

fn call(faculty: &goals::mcp::Goals, name: &str, arguments: serde_json::Value) -> String {
    collect(|output| {
        faculty.call(
            name,
            Bytes::from(serde_json::to_vec(&arguments).unwrap()),
            output,
        )
    })
    .unwrap()
}

#[test]
fn direct_operations_return_action_ids_and_preserve_additive_semantics() {
    let fixture = Fixture::new();
    let operations = fixture.operations();
    let tags = vec!["test".into()];
    let parent = operations
        .add(
            "Parent",
            AddOptions {
                tags: &tags,
                note: Some("initial note"),
                ..AddOptions::default()
            },
        )
        .unwrap();
    let parent_id = format!("{:x}", parent.goal);
    let child = operations
        .add(
            "Child",
            AddOptions {
                parent: Some(&parent_id),
                ..AddOptions::default()
            },
        )
        .unwrap();
    let child_id = format!("{:x}", child.goal);
    assert_eq!(operations.resolve(&parent_id[..12]).unwrap(), parent.goal);
    let moved = operations.move_goal(&child_id, " DOING ", None).unwrap();
    assert_eq!(moved.goal, child.goal);
    assert_eq!(moved.status, "doing");
    assert_ne!(moved.event, child.status_event);

    let supersedes = vec![format!("{:x}", parent.note.unwrap())];
    let references = vec!["git:DEADBEEF".into()];
    let noted = operations
        .note(
            &parent_id,
            "replacement [wiki](wiki:ABCD)",
            NoteOptions {
                supersedes: &supersedes,
                references: &references,
                tags: &tags,
                ..NoteOptions::default()
            },
        )
        .unwrap();
    assert_eq!(noted.goal, parent.goal);
    assert_ne!(Some(noted.note), parent.note);
    assert!(operations.prioritize(&parent_id, &child_id, None).is_err());

    let other = operations.add("Other", AddOptions::default()).unwrap();
    let other_id = format!("{:x}", other.goal);
    let priority = operations.prioritize(&child_id, &other_id, None).unwrap();
    assert_eq!(
        (priority.higher, priority.lower, priority.active),
        (child.goal, other.goal, true)
    );
    let removed = operations.deprioritize(&child_id, &other_id, None).unwrap();
    assert!(!removed.active);
    assert_ne!(priority.event, removed.event);
    assert!(operations.deprioritize(&child_id, &other_id, None).is_err());

    let show = operations.show(&parent_id).unwrap().text;
    assert!(show.contains("initial note"));
    assert!(show.contains("replacement"));
    assert!(show.contains(&format!("supersedes: {}", supersedes[0])));
    let listed = operations
        .list(ListOptions {
            tags: &tags,
            all: true,
            ..ListOptions::default()
        })
        .unwrap();
    assert!(listed.contains("Parent"));
    assert!(!listed.contains("Other"));

    let (facts, _) = fixture.snapshot();
    assert_eq!(goals::goal_ids(&facts).len(), 3);
    assert_eq!(goals::note_ids(&facts).len(), 2);
    assert!(exists!(
        pattern!(&facts, [{ moved.event @ metadata::tag: &KIND_STATUS_ID, board::status_of: &child.goal }])
    ));
    assert!(exists!(
        pattern!(&facts, [{ noted.note @ metadata::tag: &KIND_NOTE_ID, board::task: &parent.goal }])
    ));
    assert!(!goals::active_priority_edges(&facts).contains(&(child.goal, other.goal)));
}

#[test]
fn cli_mcp_and_direct_reads_agree() {
    let fixture = Fixture::new();
    let operations = fixture.operations();
    let goal = operations
        .add(
            "Same projection",
            AddOptions {
                note: Some("one note"),
                ..AddOptions::default()
            },
        )
        .unwrap();
    let id = format!("{:x}", goal.goal);
    let faculty = fixture.mcp();
    assert_eq!(
        call(&faculty, "goals_show", serde_json::json!({"id":id})),
        operations.show(&id).unwrap().text
    );
    assert_eq!(
        call(&faculty, "goals_list", serde_json::json!({})),
        operations.list(ListOptions::default()).unwrap()
    );
    assert_eq!(
        call(&faculty, "goals_priorities", serde_json::json!({})),
        operations.priorities(ListOptions::default()).unwrap().text
    );
    assert_eq!(
        call(
            &faculty,
            "goals_resolve",
            serde_json::json!({"prefix":&id[..12]})
        ),
        format!("{id}\n")
    );
}

#[test]
fn priority_layers_preserve_hidden_paths_and_distinguish_structural_edges() {
    let fixture = Fixture::new();
    let operations = fixture.operations();
    let tags = vec!["selected".to_owned()];
    let first = operations
        .add(
            "first",
            AddOptions {
                tags: &tags,
                status: "doing",
                ..AddOptions::default()
            },
        )
        .unwrap();
    let hidden = operations
        .add(
            "hidden",
            AddOptions {
                status: "done",
                ..AddOptions::default()
            },
        )
        .unwrap();
    let last = operations
        .add(
            "last",
            AddOptions {
                tags: &tags,
                ..AddOptions::default()
            },
        )
        .unwrap();
    let unrelated = operations
        .add(
            "unrelated",
            AddOptions {
                tags: &tags,
                ..AddOptions::default()
            },
        )
        .unwrap();
    let parent_id = format!("{:x}", first.goal);
    let child = operations
        .add(
            "child",
            AddOptions {
                tags: &tags,
                parent: Some(&parent_id),
                ..AddOptions::default()
            },
        )
        .unwrap();
    let hidden_id = format!("{:x}", hidden.goal);
    let last_id = format!("{:x}", last.goal);
    operations.prioritize(&parent_id, &hidden_id, None).unwrap();
    operations.prioritize(&hidden_id, &last_id, None).unwrap();
    operations
        .prioritize(&format!("{:x}", child.goal), &parent_id, None)
        .unwrap();
    let before = fixture.snapshot().0;
    let view = operations
        .priorities(ListOptions {
            tags: &tags,
            ..ListOptions::default()
        })
        .unwrap();
    assert!(view.notes.is_empty());
    let layer1 = view
        .text
        .split("== LAYER 1 ==")
        .nth(1)
        .unwrap()
        .split("== LAYER 2 ==")
        .next()
        .unwrap();
    assert!(layer1.contains(&format!("[{:x}] child", child.goal)));
    assert!(layer1.contains(&format!("[{:x}] unrelated", unrelated.goal)));
    assert!(view
        .text
        .contains(&format!("== LAYER 2 ==\n- [{parent_id}] first (doing)")));
    assert!(!view.text.contains("== LAYER 3 =="));
    assert!(view
        .text
        .contains(&format!("== LAYER 4 ==\n- [{last_id}] last (todo)")));
    assert!(!view.text.contains("] hidden (done)"));
    assert!(view
        .text
        .contains(&format!("[{parent_id}] first > [{hidden_id}]* (explicit)")));
    assert!(view
        .text
        .contains(&format!("[{hidden_id}]* > [{last_id}] last (explicit)")));
    assert!(view.text.contains("(explicit + child-before-parent)"));
    assert!(view
        .text
        .contains("different layers can also be incomparable"));
    assert_eq!(
        call(
            &fixture.mcp(),
            "goals_priorities",
            serde_json::json!({"tags":["selected"]})
        ),
        view.text
    );
    assert_eq!(
        before,
        fixture.snapshot().0,
        "priority reads append no source facts"
    );
    assert!(operations
        .priorities(ListOptions {
            all: true,
            ..ListOptions::default()
        })
        .unwrap()
        .text
        .contains("] hidden (done)"));
    let done = vec![" DONE ".to_owned()];
    let view = operations
        .priorities(ListOptions {
            statuses: &done,
            ..ListOptions::default()
        })
        .unwrap();
    assert!(view.text.contains("] hidden (done)"));
    assert!(!view.text.contains("] first (doing)"));
}

#[test]
fn mcp_and_cli_priority_actions_share_native_state_and_presentation() {
    let fixture = Fixture::new();
    let operations = fixture.operations();
    let higher = operations.add("Higher", AddOptions::default()).unwrap();
    let lower = operations.add("Lower", AddOptions::default()).unwrap();
    let higher_id = format!("{:x}", higher.goal);
    let lower_id = format!("{:x}", lower.goal);
    let faculty = fixture.mcp();
    assert_eq!(
        call(
            &faculty,
            "goals_prioritize",
            serde_json::json!({"higher":higher_id,"over":lower_id}),
        ),
        "Higher > Lower\n"
    );
    let (facts, _) = fixture.snapshot();
    assert!(goals::active_priority_edges(&facts).contains(&(higher.goal, lower.goal)));
    assert_eq!(
        call(
            &faculty,
            "goals_deprioritize",
            serde_json::json!({"higher":higher_id,"over":lower_id}),
        ),
        "Removed: Higher > Lower\n"
    );
    let (facts, _) = fixture.snapshot();
    assert!(!goals::active_priority_edges(&facts).contains(&(higher.goal, lower.goal)));
}

#[test]
fn mcp_title_and_notes_are_literal_even_when_a_matching_host_file_exists() {
    let fixture = Fixture::new();
    let source = fixture.directory.path().join("must-not-read.txt");
    std::fs::write(&source, "HOST CONTENT MUST NOT BE INGESTED").unwrap();
    let literal = format!("@{}", source.display());
    let faculty = fixture.mcp();
    call(
        &faculty,
        "goals_add",
        serde_json::json!({"title":literal,"note":"@-"}),
    );
    let (facts, _) = fixture.snapshot();
    let goal = *goals::goal_ids(&facts).iter().next().unwrap();
    let id = format!("{goal:x}");
    call(
        &faculty,
        "goals_note",
        serde_json::json!({"id":id,"note":literal}),
    );
    let shown = fixture.operations().show(&id).unwrap().text;
    assert!(shown.contains(&format!("Title: {literal}")));
    assert!(shown.contains("  @-"));
    assert!(!shown.contains("HOST CONTENT"));
    assert_eq!(shown.matches(&literal).count(), 2);
}

#[test]
fn discovery_and_invalid_arguments_do_not_open_the_pile() {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("must-not-exist.pile");
    let faculty = goals::mcp::Goals::new(pile.clone(), None);
    let _server = Server::new(&[&faculty]).unwrap();
    let names: Vec<_> = faculty.tools().iter().map(|tool| tool.name).collect();
    assert_eq!(
        names,
        [
            "goals_add",
            "goals_list",
            "goals_priorities",
            "goals_priority_pair",
            "goals_move",
            "goals_tag",
            "goals_note",
            "goals_show",
            "goals_prioritize",
            "goals_deprioritize",
            "goals_resolve",
        ]
    );
    for (tool, raw) in [
        ("goals_add", r#"{"title":"first","title":"second"}"#),
        ("goals_add", r#"{"title":"ok","pile":"/elsewhere"}"#),
        ("goals_add", r#"{"title":"ok","persona":true}"#),
        ("goals_tag", r#"{"id":"abc","tags":["t"],"persona":"x"}"#),
        ("goals_list", r#"{"all":"true"}"#),
        ("goals_list", r#"{"tags":[1]}"#),
        ("goals_priorities", r#"{"tags":[1]}"#),
        ("goals_priority_pair", r#"{"skip":[["only one"]]}"#),
        ("goals_priority_pair", r#"{"seed":-1}"#),
        ("goals_move", r#"{"id":"x","status":1}"#),
        ("goals_note", r#"{"id":"x","note":"first","note":"second"}"#),
        ("goals_note", r#"{"id":"x","note":"ok","supersedes":true}"#),
        ("goals_show", r#"{"id":"x","key":"wrong"}"#),
        ("goals_prioritize", r#"{"higher":"x","over":[]}"#),
        (
            "goals_prioritize",
            r#"{"higher":"x","over":"y","persona":true}"#,
        ),
        ("goals_deprioritize", r#"{"higher":"x"}"#),
        ("goals_resolve", r#"{"prefix":"x","output":"/tmp/target"}"#),
    ] {
        let error = collect(|out| faculty.call(tool, Bytes::from(raw.as_bytes().to_vec()), out))
            .unwrap_err();
        assert!(error.is::<InvalidArguments>(), "{tool}: {error:#}");
    }
    assert!(!pile.exists());
}

#[test]
fn explicit_mcp_persona_attributes_add_move_and_note_events() {
    let fixture = Fixture::new();
    let person = genid().id;
    let (fragment, _, _) = faculties::relations::person_fragment(
        person,
        faculties::relations::ProfileInput {
            label: "explicit-tester".into(),
            ..Default::default()
        },
    )
    .unwrap();
    publish_fragment(
        &fixture.pile,
        Some(&fixture.key),
        faculties::schemas::relations::DEFAULT_SCOPE_ID,
        fragment,
    )
    .unwrap();
    let faculty = fixture.mcp();
    call(
        &faculty,
        "goals_add",
        serde_json::json!({
            "title":"attributed", "note":"initial", "persona":"explicit-tester"
        }),
    );
    let (facts, _) = fixture.snapshot();
    let goal = *goals::goal_ids(&facts).iter().next().unwrap();
    let id = format!("{goal:x}");
    call(
        &faculty,
        "goals_move",
        serde_json::json!({"id":id,"status":"doing","persona":format!("{person:x}")}),
    );
    call(
        &faculty,
        "goals_note",
        serde_json::json!({"id":id,"note":"attributed too","persona":"explicit-tester"}),
    );
    let (facts, _) = fixture.snapshot();
    let by: Vec<Id> =
        find!(actor: Id, pattern!(&facts, [{ _?event @ board::by: ?actor }])).collect();
    assert_eq!(by.len(), 4);
    assert_eq!(
        by.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([person])
    );
}

#[test]
fn priority_writes_attribute_cli_and_mcp_snapshots() {
    let fixture = Fixture::new();
    let (actor, _, _, _) = mention_roster(&fixture);
    let operations = fixture.operations();
    let higher = operations.add("higher", AddOptions::default()).unwrap();
    let lower = operations.add("lower", AddOptions::default()).unwrap();
    let higher_id = format!("{:x}", higher.goal);
    let lower_id = format!("{:x}", lower.goal);
    call(
        &fixture.mcp(),
        "goals_prioritize",
        serde_json::json!({
            "higher": higher_id, "over": lower_id, "persona": "ada"
        }),
    );
    let (facts, _) = fixture.snapshot();
    let first = goals::priority_reading(&facts);
    for snapshots in first.current.values() {
        for &snapshot in snapshots {
            assert!(exists!(
                pattern!(&facts, [{ snapshot @ board::by: &actor }])
            ));
        }
    }
    call(
        &fixture.mcp(),
        "goals_deprioritize",
        serde_json::json!({
            "higher": higher_id, "over": lower_id, "persona": "ada"
        }),
    );
    let (facts, _) = fixture.snapshot();
    let removed = goals::priority_reading(&facts);
    assert!(removed.edges.is_empty());
    assert_ne!(first.current[&higher.goal], removed.current[&higher.goal]);
    for &snapshot in &removed.current[&higher.goal] {
        assert!(exists!(
            pattern!(&facts, [{ snapshot @ board::by: &actor }])
        ));
    }
    call(
        &fixture.mcp(),
        "goals_prioritize",
        serde_json::json!({
            "higher": higher_id, "over": lower_id, "persona": format!("{actor:x}")
        }),
    );
    let (facts, _) = fixture.snapshot();
    for &snapshot in &goals::priority_reading(&facts).current[&higher.goal] {
        assert!(exists!(
            pattern!(&facts, [{ snapshot @ board::by: &actor }])
        ));
    }
}

#[test]
fn mcp_never_uses_ambient_persona_for_attribution() {
    if std::env::var_os("FACULTIES_COMPASS_PERSONA_CHILD").is_none() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        clean_child(&mut command);
        let output = command
            .args([
                "--exact",
                "mcp_never_uses_ambient_persona_for_attribution",
                "--nocapture",
            ])
            .env("FACULTIES_COMPASS_PERSONA_CHILD", "1")
            .env("PERSONA", "this-persona-does-not-exist")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let fixture = Fixture::new();
    let faculty = fixture.mcp();
    call(
        &faculty,
        "goals_add",
        serde_json::json!({"title":"unattributed","note":"literal"}),
    );
    let higher = *goals::goal_ids(&fixture.snapshot().0)
        .iter()
        .next()
        .unwrap();
    let lower = fixture
        .operations()
        .add("other", AddOptions::default())
        .unwrap()
        .goal;
    call(
        &faculty,
        "goals_prioritize",
        serde_json::json!({
            "higher": format!("{higher:x}"), "over": format!("{lower:x}")
        }),
    );
    call(
        &faculty,
        "goals_deprioritize",
        serde_json::json!({
            "higher": format!("{higher:x}"), "over": format!("{lower:x}")
        }),
    );
    let (facts, _) = fixture.snapshot();
    assert_eq!(goals::goal_ids(&facts).len(), 2);
    assert!(!exists!(
        pattern!(&facts, [{ _?event @ board::by: _?actor }])
    ));
}

#[test]
fn output_failure_does_not_retry_or_erase_an_already_published_action() {
    let fixture = Fixture::new();
    let faculty = fixture.mcp();
    let error = faculty
        .call(
            "goals_add",
            Bytes::from(br#"{"title":"exactly one action"}"#.to_vec()),
            &mut Out::new(&mut |_| bail!("recipient closed")),
        )
        .unwrap_err();
    assert!(error.to_string().contains("recipient closed"));
    let (facts, _) = fixture.snapshot();
    assert_eq!(goals::goal_ids(&facts).len(), 1);
}

/// Publish `ada`, `bea`, a person whose label looks like an email domain,
/// and a `crew` group, the people `@` tokens resolve against.
fn mention_roster(fixture: &Fixture) -> (Id, Id, Id, Id) {
    let (ada, bea, domain, crew) = (genid().id, genid().id, genid().id, genid().id);
    let mut fragment = Fragment::empty();
    for (person, label) in [(ada, "ada"), (bea, "bea"), (domain, "example.org")] {
        fragment += faculties::relations::person_fragment(
            person,
            faculties::relations::ProfileInput {
                label: label.into(),
                ..Default::default()
            },
        )
        .unwrap()
        .0;
    }
    let (group, snapshot) = faculties::relations::group_create_fragment(crew, "crew").unwrap();
    fragment += group;
    fragment +=
        faculties::relations::group_snapshot_fragment(crew, "crew", &[ada, bea], &[snapshot])
            .unwrap();
    publish_fragment(
        &fixture.pile,
        Some(&fixture.key),
        faculties::schemas::relations::DEFAULT_SCOPE_ID,
        fragment,
    )
    .unwrap();
    (ada, bea, domain, crew)
}

fn mentions_of(facts: &TribleSet, entity: Id) -> BTreeSet<Id> {
    find!(target: Id, pattern!(facts, [{ entity @ board::mention: ?target }])).collect()
}

/// `@label` tokens in a title or note resolve, case-insensitively, to the
/// person or group they name and are recorded on that entity. An address
/// inside a word (`ada@example.org`) is not a mention, and the mention facts
/// leave the note's derived identity exactly what its core alone derives.
#[test]
fn mentions_resolve_to_people_and_groups_beside_the_entity_identity() {
    let fixture = Fixture::new();
    let (ada, bea, domain, crew) = mention_roster(&fixture);
    let operations = fixture.operations();
    let added = operations
        .add(
            "Plan the release with @crew",
            AddOptions {
                note: Some("@ADA, mail ada@example.org and ping @ada."),
                ..AddOptions::default()
            },
        )
        .unwrap();
    let goal = format!("{:x}", added.goal);
    let body = "(@bea) over to you";
    let noted = operations
        .note(&goal, body, NoteOptions::default())
        .unwrap();

    let (facts, _) = fixture.snapshot();
    assert_eq!(mentions_of(&facts, added.goal), BTreeSet::from([crew]));
    assert_eq!(
        mentions_of(&facts, added.note.unwrap()),
        BTreeSet::from([ada])
    );
    assert_eq!(mentions_of(&facts, noted.note), BTreeSet::from([bea]));
    assert!(!find!(
        entity: Id,
        pattern!(&facts, [{ ?entity @ board::mention: &domain }])
    )
    .any(|_| true));

    let created_at = find!(
        at: Inline<inlineencodings::NsTAIInterval>,
        pattern!(&facts, [{ noted.note @ metadata::created_at: ?at }])
    )
    .next()
    .unwrap();
    let (_, derived) =
        goals::note_fragment(added.goal, body, vec![], vec![], vec![], None, created_at).unwrap();
    assert_eq!(derived, noted.note);
}

/// An `@label` that names nobody is reported on stderr, and the note is
/// written all the same.
#[test]
fn an_unknown_mention_warns_and_still_writes() {
    let fixture = Fixture::new();
    mention_roster(&fixture);
    let added = fixture
        .operations()
        .add("A goal", AddOptions::default())
        .unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    clean_child(&mut command);
    let output = command
        .args(["--exact", "goals_source_writer_child_helper", "--nocapture"])
        .env("FACULTIES_GOALS_SW_PILE", &fixture.pile)
        .env("FACULTIES_GOALS_SW_KEY", &fixture.key)
        .env("FACULTIES_GOALS_SW_TOOL", "goals_note")
        .env(
            "FACULTIES_GOALS_SW_ARGS",
            serde_json::to_string(&serde_json::json!({
                "id": format!("{:x}", added.goal),
                "note": "hello @nobody and @ada",
            }))
            .unwrap(),
        )
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let warnings: Vec<&str> = stderr.lines().filter(|line| line.contains('@')).collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].contains("@nobody"), "{stderr}");
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("Added note"));
    let (facts, _) = fixture.snapshot();
    assert_eq!(goals::note_ids(&facts).len(), 1);
}

#[test]
fn tagging_an_existing_goal_adds_the_same_tag_fact_and_never_mints_a_goal() {
    let fixture = Fixture::new();
    let operations = fixture.operations();
    let faculty = fixture.mcp();
    let goal = operations
        .add("Tagged later", AddOptions::default())
        .unwrap();
    let id = format!("{:x}", goal.goal);
    let topic = vec!["topic".to_owned()];
    let listed = |tags: &[String]| {
        operations
            .list(ListOptions {
                tags,
                ..ListOptions::default()
            })
            .unwrap()
    };
    assert!(!listed(&topic).contains("Tagged later"));

    let tagged = operations
        .tag(&id[..12], &[" topic ".to_owned(), "topic".to_owned()])
        .unwrap();
    assert_eq!(tagged.goal, goal.goal);
    assert_eq!(tagged.added, topic);
    assert!(tagged.held.is_empty());
    let list = listed(&topic);
    assert!(list.contains("Tagged later #topic"), "{list}");

    // A held tag is reported and not written again; a new one is added.
    assert_eq!(
        call(
            &faculty,
            "goals_tag",
            serde_json::json!({"id": id, "tags": ["topic", "second"]})
        ),
        format!("Tagged goal {id}: second\nGoal {id} already has: topic\n")
    );
    assert_eq!(
        call(
            &faculty,
            "goals_tag",
            serde_json::json!({"id": id, "tags": ["third"]})
        ),
        format!("Tagged goal {id}: third\n")
    );
    let all = operations.list(ListOptions::default()).unwrap();
    assert!(all.contains("Tagged later #second #third #topic"), "{all}");
    assert_eq!(
        operations.tag(&id, &["topic".to_owned()]).unwrap().added,
        Vec::<String>::new()
    );

    // An id that names no goal is refused rather than minting one, and an
    // empty request is refused before anything is read.
    let absent = "0123456789abcdef0123456789abcdef";
    assert!(operations.tag(absent, &topic).is_err());
    assert!(operations.tag(&id, &[]).is_err());
    let (facts, _) = fixture.snapshot();
    assert_eq!(goals::goal_ids(&facts).len(), 1);
    let tags: BTreeSet<_> = find!(
        tag: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
        pattern!(&facts, [{ goal.goal @ board::tag: ?tag }])
    )
    .collect();
    assert_eq!(tags.len(), 3, "{tags:?}");
}

#[test]
fn priority_pair_uses_the_board_and_keeps_skips_local() {
    let fixture = Fixture::new();
    let ops = fixture.operations();
    let add = |title: &str, status: &str| {
        let options = AddOptions {
            status,
            ..AddOptions::default()
        };
        format!("{:x}", ops.add(title, options).unwrap().goal)
    };
    let a = add("First choice", "doing");
    let b = add("Second choice", "blocked");
    let unclear = add("Explain me", "todo");
    ops.mark_unclear(&unclear, None).unwrap();
    let review = add("Review me", "todo");
    ops.mark_recheck(&review, None).unwrap();
    add("Finished", "done");

    let faculty = fixture.mcp();
    let offer = |args| call(&faculty, "goals_priority_pair", args);
    let initial = offer(serde_json::json!({"seed": 7}));
    assert_eq!(initial, ops.priority_pair(7, &[]).unwrap().text);
    assert_eq!(initial.lines().count(), 2);
    assert!(initial.contains(&format!("[{a}] (doing) First choice")));
    assert!(initial.contains(&format!("[{b}] (blocked) Second choice")));
    for pair in [[&a, &b], [&b, &a]] {
        assert!(offer(serde_json::json!({"skip": [pair]})).contains("among 2 playable goals"));
    }
    assert_eq!(offer(serde_json::json!({"seed": 7})), initial);
    call(
        &faculty,
        "goals_prioritize",
        serde_json::json!({"higher": a, "over": b}),
    );
    assert!(offer(serde_json::json!({})).contains("among 2 playable goals"));
}
