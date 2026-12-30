//! Multi-faculty single-collection workspace verification (`d2078513`).
//!
//! Verifies that sharing one ML-DSA-44 keyed collection across Goals,
//! Relations, Knowledge, Files, Decisions, Message, and Posture keeps each
//! faculty's queries, tags, and open-world reads cleanly isolated — in
//! particular preventing Knowledge's tag resolution/listing from colliding with
//! Goals' `KIND_GOAL_ID @ metadata::name: "goal"` (which would otherwise tag a
//! Knowledge revision with `KIND_GOAL_ID` and turn it into a phantom Goal),
//! Relations group snapshots, or Files media types, while preserving legacy
//! pre-intrinsic Knowledge tags.

use anybytes::Bytes;
use faculties::decisions::{Decisions, ListOptions as DecisionListOptions};
use faculties::files::Files;
use faculties::goals::{
    AddOptions as GoalAddOptions, Goals, ListOptions as GoalListOptions, NoteOptions,
};
use faculties::knowledge::{self as knowledge_model, Knowledge};
use faculties::message::{ListOptions as MessageListOptions, Message, MessageText, SendOptions};
use faculties::out::{Out, Part};
use faculties::posture::{ListOptions as PostureListOptions, Posture};
use faculties::relations::{PeopleFilter, ProfileInput, Relations};
use faculties::schemas::{
    compass::{self, KIND_GOAL_ID},
    decide, files, message, posture, relations,
    wiki::{self, revision_fragment},
};
use faculties::storage::{CollectionRoutes, Storage};
use std::path::PathBuf;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::encodings::utf8string::UTF8String;
use triblespace::core::capability::capability_action;
use triblespace::core::collection::successor::quorum_binding;
use triblespace::core::collection::{
    descriptor, Collection, CollectionStoreExt, ACTION_READ, ACTION_WRITE,
};
use triblespace::core::id::ExclusiveId;
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileFile;
use triblespace::core::repo::BlobStorePut;
use triblespace::core::signing::{Signer, SigningPublicKey, SCHEME_ML_DSA_44};
use triblespace::core::signing_key_file;
use triblespace::prelude::{entity, genid, Fragment};

fn collect_text(run: impl FnOnce(&mut Out<'_>) -> anyhow::Result<()>) -> String {
    let mut text = String::new();
    let mut sink = |part: Part| {
        if let Part::Text { text: chunk } = part {
            text.push_str(&chunk);
        }
        Ok(())
    };
    let mut out = Out::new(&mut sink);
    run(&mut out).unwrap();
    text
}

fn empty_profile(label: &str) -> ProfileInput {
    ProfileInput {
        label: label.to_owned(),
        aliases: Vec::new(),
        affinities: Vec::new(),
        first_name: None,
        last_name: None,
        display_name: None,
        note: None,
        teams_user_ids: Vec::new(),
        emails: Vec::new(),
        phones: Vec::new(),
        company: None,
        position: None,
        profile_urls: Vec::new(),
    }
}

fn init_single_keyed_workspace() -> (
    tempfile::TempDir,
    PathBuf,
    Signer,
    Storage,
    Collection<SimpleArchive>,
) {
    let dir = tempfile::tempdir().unwrap();
    let pile_path = dir.path().join("workspace.pile");
    let key_path = dir.path().join("workspace.key");
    std::fs::File::create(&pile_path).unwrap();

    let signer = signing_key_file::init_typed(&key_path, SCHEME_ML_DSA_44).unwrap();

    let mut store = PileFile::open(&pile_path).unwrap();
    let bindings = quorum_binding(
        entity! { capability_action: ACTION_WRITE },
        [signer.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_READ },
            [signer.public_key()],
            1,
        )
        .unwrap();
    let collection = store
        .register_collection::<SimpleArchive>(descriptor::named_with_policies::<SimpleArchive>(
            "project-shared",
            bindings,
        ))
        .unwrap();
    store
        .put::<SigningPublicKey, _>(signer.public_key())
        .unwrap();
    store.close().unwrap();

    let shared = collection.handle();
    let routes = CollectionRoutes::from([
        (compass::DEFAULT_SCOPE_ID, shared),
        (relations::DEFAULT_SCOPE_ID, shared),
        (wiki::DEFAULT_SCOPE_ID, shared),
        (files::DEFAULT_SCOPE_ID, shared),
        (decide::DEFAULT_SCOPE_ID, shared),
        (message::DEFAULT_SCOPE_ID, shared),
        (posture::DEFAULT_POLICY_SCOPE_ID, shared),
        (posture::DEFAULT_SCAN_SCOPE_ID, shared),
    ]);
    let storage = Storage::shared_local(pile_path.clone(), Some(key_path)).with_collections(routes);
    (dir, pile_path, signer, storage, collection)
}

#[test]
fn single_keyed_collection_shared_by_project_faculties_stays_isolated() {
    let (_dir, _pile_path, _signer, storage, _collection) = init_single_keyed_workspace();

    let relations = Relations::with_storage(storage.clone());
    let goals = Goals::with_storage(storage.clone());
    let knowledge = Knowledge::with_storage(storage.clone());
    let files = Files::with_storage(storage.clone());
    let decisions = Decisions::with_storage(storage.clone());
    let message = Message::with_storage(storage.clone());
    let posture = Posture::with_storage(storage.clone());

    // 1. Relations: person + group named "research" (writes metadata::name: "research" on snapshot).
    let _added_person = relations
        .add(empty_profile("alice"), None, &[])
        .unwrap()
        .value;
    let added_group = relations.group_create("research").unwrap();
    relations.group_add("research", "alice").unwrap();

    // 2. Goals: writes KIND_GOAL_ID @ metadata::name: "goal", plus note/status/priority kinds.
    let added_goal = goals
        .add(
            "Ship single-collection workspace",
            GoalAddOptions {
                status: "committed",
                persona: Some("alice"),
                ..GoalAddOptions::default()
            },
        )
        .unwrap();
    goals
        .note(
            &format!("{:x}", added_goal.goal),
            "Coordinating with @alice on the shared collection.",
            NoteOptions {
                persona: Some("alice"),
                ..NoteOptions::default()
            },
        )
        .unwrap();

    // 3. Files: writes KIND_MEDIA_TYPE @ metadata::name: "text/plain".
    let file_id = files
        .add_bytes(
            Bytes::from_source(b"hello single collection".to_vec()),
            "notes.txt",
            "text/plain",
            &[],
        )
        .unwrap();

    // 4. Decisions: writes KIND_DECISION_GENESIS @ metadata::name: title.
    decisions
        .propose(
            "Keep one collection per audience",
            Some("Avoid multiplying per-faculty collections."),
            None,
        )
        .unwrap();

    // 5. Message: sends through the shared collection using Relations group resolution.
    message
        .send(&SendOptions {
            from: "alice",
            to: "research",
            text: "hello from shared collection",
        })
        .unwrap();

    // 6. Posture: writes a policy term and reads back alongside foreign entities.
    posture
        .vocab_add("canary-secret-token", "public", Some("audit fixture"))
        .unwrap();
    assert!(posture.list(PostureListOptions::default()).is_ok());
    assert!(posture.scans().is_ok());

    // 7. Knowledge: mint & attach tags whose names collide with Goals' "goal",
    //    Relations' group "research", and Files' media type "text/plain".
    let goal_tag_id = knowledge.mint_tag("goal").unwrap();
    let (_, expected_goal_tag_id, _) = knowledge_model::tag_record("goal").unwrap();
    assert_eq!(goal_tag_id, expected_goal_tag_id);
    assert_ne!(
        goal_tag_id, KIND_GOAL_ID,
        "Knowledge must not resolve 'goal' to Goals' KIND_GOAL_ID"
    );

    let group_tag_id = knowledge.mint_tag("research").unwrap();
    let (_, expected_group_tag_id, _) = knowledge_model::tag_record("research").unwrap();
    assert_eq!(group_tag_id, expected_group_tag_id);
    assert_ne!(
        group_tag_id, added_group.snapshot,
        "Knowledge must not resolve 'research' to a Relations group snapshot"
    );

    let goal_kind_hex = format!("{KIND_GOAL_ID:x}");
    let rev = knowledge
        .create(
            "Workspace design",
            &format!(
                "= Workspace design\n\nOne shared collection per Erlkonig workspace. Ref #link(\"wiki:{goal_kind_hex}\")[not a tag]."
            ),
            &[
                "goal".to_owned(),
                "research".to_owned(),
                "text/plain".to_owned(),
            ],
            true,
        )
        .unwrap();

    // Goals list must NOT contain the Knowledge revision as a phantom Goal.
    let goals_out = goals
        .list(GoalListOptions {
            statuses: &[],
            tags: &[],
            all: true,
        })
        .unwrap();
    assert!(goals_out.contains("Ship single-collection workspace"));
    assert!(
        !goals_out.contains(&format!("{:x}", rev)[..8]),
        "Knowledge revision tagged 'goal' leaked into goals_list:\n{goals_out}"
    );
    assert_eq!(
        goals_out.matches("- [").count(),
        1,
        "Expected exactly 1 goal in goals_list, got:\n{goals_out}"
    );

    // Knowledge tag list must contain ONLY Knowledge tags, never foreign metadata::name entities.
    let tags_out = collect_text(|out| knowledge.tags(out));
    assert!(
        tags_out.contains(&format!("{goal_tag_id:x}  goal  (1)")),
        "{tags_out}"
    );
    assert!(
        tags_out.contains(&format!("{group_tag_id:x}  research  (1)")),
        "{tags_out}"
    );
    assert!(tags_out.contains("text/plain  (1)"), "{tags_out}");
    for foreign in [
        "note  (",
        "status  (",
        "priority  (",
        "Keep one collection per audience",
        "alice",
    ] {
        assert!(
            !tags_out.contains(foreign),
            "Foreign entity {foreign:?} leaked into knowledge_tag_list:\n{tags_out}"
        );
    }

    // Knowledge lint must NOT misclassify Goals' KIND_GOAL_ID as a Knowledge Tag.
    let lint_out = collect_text(|out| knowledge.lint(false, false, out));
    assert!(
        !lint_out.contains("points to a tag"),
        "Goals KIND_GOAL_ID was misclassified as OtherKind::Tag in knowledge lint:\n{lint_out}"
    );

    // Verify all other faculties read cleanly on the same collection.
    let rel_out = relations.list(20, PeopleFilter::All).unwrap().value;
    assert!(rel_out.contains("alice"), "{rel_out}");
    let files_out = files.list(&[], None).unwrap().value;
    assert!(files_out.contains("notes.txt"), "{files_out}");
    let _ = file_id;
    let decs = decisions
        .list(DecisionListOptions::default())
        .unwrap()
        .value;
    assert_eq!(decs.len(), 1);
    assert_eq!(decs[0].title, "Keep one collection per audience");
    let msgs = message.list(&MessageListOptions::new("alice")).unwrap();
    assert_eq!(msgs.entries.len(), 1);
    assert_eq!(
        msgs.entries[0].body,
        MessageText::Text("hello from shared collection".to_owned())
    );

    storage.close().unwrap();
}

#[test]
fn legacy_random_id_knowledge_tag_is_preserved_alongside_foreign_named_entities() {
    let (_dir, pile_path, signer, storage, collection) = init_single_keyed_workspace();
    let goals = Goals::with_storage(storage.clone());

    // Foreign Goals write introduces KIND_GOAL_ID @ metadata::name: "goal".
    goals
        .add("Foreign goal", GoalAddOptions::default())
        .unwrap();
    storage.close().unwrap();

    // Commit a legacy random-ID Knowledge tag attached to a Knowledge revision.
    let legacy_tag = genid().id;
    let author = genid().id;
    let mut frag = Fragment::empty();
    let tag_name = frag.put::<UTF8String, _>("legacy-tag".to_owned());
    frag += entity! { ExclusiveId::force_ref(&legacy_tag) @ metadata::name: tag_name };
    frag += revision_fragment(
        author,
        "Legacy tagged page",
        "= Legacy tagged page\n\nBody.",
        &[legacy_tag],
        &[],
    );
    let mut store = PileFile::open(&pile_path).unwrap();
    store.commit_keyed(collection, &signer, frag).unwrap();
    store.close().unwrap();

    let key_path = pile_path.with_file_name("workspace.key");
    let shared = collection.handle();
    let storage =
        Storage::new(pile_path, Some(key_path)).with_collections(CollectionRoutes::from([
            (compass::DEFAULT_SCOPE_ID, shared),
            (wiki::DEFAULT_SCOPE_ID, shared),
        ]));
    let knowledge = Knowledge::with_storage(storage.clone());
    knowledge.maintain_keyed().unwrap();

    let tags_out = collect_text(|out| knowledge.tags(out));
    assert!(
        tags_out.contains(&format!("{legacy_tag:x}  legacy-tag  (1)")),
        "Legacy random-ID Knowledge tag must remain visible:\n{tags_out}"
    );
    assert!(
        !tags_out.contains("goal  ("),
        "Foreign Goals KIND_GOAL_ID must not appear in knowledge_tag_list:\n{tags_out}"
    );
    assert_eq!(
        knowledge.mint_tag("legacy-tag").unwrap(),
        legacy_tag,
        "mint_tag must still reuse an existing legacy random-ID Knowledge tag"
    );

    storage.close().unwrap();
}
