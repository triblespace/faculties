use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use faculties::goals::mcp::Goals;
use faculties::mcp::Faculty;
use faculties::orient::mcp::Orient;
use faculties::out::{Out, Part};
use faculties::relations::mcp::Relations;
use serde_json::{json, Value};
use triblespace::core::blob::encodings::entity_id_set::genid_attribute_values;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::collection::CollectionStoreExt;

static NEXT_TEST_PILE: AtomicU64 = AtomicU64::new(0);

fn short(id: &str) -> &str {
    &id[..8]
}

struct TestPile {
    dir: PathBuf,
    path: PathBuf,
}

impl TestPile {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_TEST_PILE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "faculties-goals-ledger-mcp-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.pile");
        fs::File::create(&path).unwrap();
        faculties::storage::initialize_signer(&path, None).unwrap();
        Self { dir, path }
    }

    /// Model the independent projection worker, never an Orient read.
    fn maintain_attention(&self) {
        let signer = faculties::storage::load_signer(&self.path, None).unwrap();
        let mut pile =
            faculties::storage::open_pile_strict_as(&self.path, signer.verifying_key()).unwrap();
        pollster::block_on(async {
            for scope in [
                faculties::schemas::relations::DEFAULT_SCOPE_ID,
                faculties::schemas::compass::DEFAULT_SCOPE_ID,
            ] {
                let source = faculties::collection_names::open_configured(
                    &mut pile,
                    scope,
                    signer.verifying_key(),
                )
                .unwrap();
                let succinct = pile.attach(source, simple_to_succinct()).unwrap();
                let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
                drop(pile.maintain_attached(succinct, &signer).await.unwrap());
                drop(pile.maintain_attached(rank9, &signer).await.unwrap());
            }
            let status =
                faculties::goals::status_register_collection(&mut pile, signer.verifying_key())
                    .unwrap();
            drop(pile.maintain_attached(status, &signer).await.unwrap());

            let policy = faculties::collection_names::private_policy(signer.verifying_key());
            let receipts = pile
                .collection(
                    faculties::schemas::orient::RECEIPT_COLLECTION_NAME,
                    policy.clone(),
                )
                .unwrap();
            let ids = pile
                .attach(
                    receipts,
                    genid_attribute_values(faculties::schemas::orient::presentation::event.id()),
                )
                .unwrap();
            drop(pile.maintain_attached(ids, &signer).await.unwrap());
        });
        pile.close().unwrap();
    }
}

impl Drop for TestPile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn call_faculty(faculty: &dyn Faculty, tool: &str, args: Value) -> anyhow::Result<String> {
    let mut out = String::new();
    faculty.call(
        tool,
        serde_json::to_vec(&args).unwrap().into(),
        &mut Out::new(&mut |part| {
            if let Part::Text { text } = part {
                out.push_str(&text);
            }
            Ok(())
        }),
    )?;
    Ok(out)
}

fn rel(pile: &Path, tool: &str, args: Value) -> String {
    call_faculty(&Relations::new(pile.to_path_buf(), None), tool, args).unwrap()
}

fn goal_try(pile: &Path, tool: &str, args: Value) -> anyhow::Result<String> {
    call_faculty(&Goals::new(pile.to_path_buf(), None), tool, args)
}

fn goal(pile: &Path, tool: &str, args: Value) -> String {
    goal_try(pile, tool, args).unwrap()
}

fn orient_poll(pile: &Path, persona: &str) -> String {
    call_faculty(
        &Orient::new(pile.to_path_buf(), None),
        "orient_poll",
        json!({"persona": persona, "peek": false}),
    )
    .unwrap()
}

fn id_after(line_prefix: &str, output: &str) -> String {
    output
        .lines()
        .find_map(|line| line.strip_prefix(line_prefix))
        .and_then(|tail| tail.split_whitespace().next())
        .unwrap()
        .to_owned()
}

#[test]
fn note_metadata_is_stored_and_rendered_without_hiding_history() {
    let pile = TestPile::new();

    let person = rel(&pile.path, "relations_add", json!({"label": "ledger-author"}));
    let person_id = id_after("person: ", &person);
    // Reads see what the worker carried; the test is the worker here, and
    // each action's preparation reads what the one before it wrote.
    pile.maintain_attention();

    let added = goal(
        &pile.path,
        "goals_add",
        json!({
            "persona": "ledger-author",
            "title": "Ledger goal",
            "note": "seed [source](wiki:ABCD1234)",
        }),
    );
    let goal_id = id_after("Added goal ", &added);
    let first_note = id_after("Added note ", &added);
    assert_eq!(goal_id.len(), 32);
    assert_eq!(first_note.len(), 32);
    pile.maintain_attention();

    let added_note = goal(
        &pile.path,
        "goals_note",
        json!({
            "persona": "ledger-author",
            "id": goal_id,
            "note": "follow-up [code](git:DEADBEEF)",
            "tags": ["reviewer"],
            "references": [" exact ref "],
            "supersedes": [first_note],
        }),
    );
    let second_note = id_after("Added note ", &added_note);
    pile.maintain_attention();

    let shown = goal(&pile.path, "goals_show", json!({"id": goal_id}));
    assert!(shown.contains(&format!("[{first_note}]")));
    assert!(shown.contains(&format!("[{second_note}]")));
    assert!(shown.contains(&format!("by {person_id}")));
    assert!(shown.contains("tags: #reviewer"));
    assert!(shown.contains("refs:  exact ref , git:DEADBEEF"));
    assert!(shown.contains(&format!("supersedes: {first_note}")));
    assert!(shown.contains("refs: wiki:ABCD1234"));
    assert!(shown.contains("⇢ git:DEADBEEF"));
    assert!(shown.contains("⇢ wiki:ABCD1234"));
}

#[test]
fn empty_refs_and_supersedes_prefixes_are_rejected() {
    let pile = TestPile::new();
    let added = goal(
        &pile.path,
        "goals_add",
        json!({"title": "Ledger goal", "note": "seed"}),
    );
    let goal_id = id_after("Added goal ", &added);
    let first_note = id_after("Added note ", &added);

    let empty_ref = goal_try(
        &pile.path,
        "goals_note",
        json!({"id": goal_id, "note": "bad ref", "references": ["   "]}),
    )
    .unwrap_err();
    assert!(
        format!("{empty_ref:#}").contains("reference must not be empty"),
        "{empty_ref:#}"
    );

    let short_id = &first_note[..8];
    let prefix = goal_try(
        &pile.path,
        "goals_note",
        json!({"id": goal_id, "note": "bad edge", "supersedes": [short_id]}),
    )
    .unwrap_err();
    assert!(
        format!("{prefix:#}").contains("full 32-char note id"),
        "{prefix:#}"
    );
}

#[test]
fn orient_wakes_once_for_visible_notes_and_keeps_own_notes_quiet() {
    let pile = TestPile::new();

    rel(&pile.path, "relations_add", json!({"label": "me"}));
    rel(&pile.path, "relations_add", json!({"label": "peer"}));
    rel(
        &pile.path,
        "relations_group_create",
        json!({"name": "reviewers"}),
    );
    rel(
        &pile.path,
        "relations_group_add",
        json!({"group": "reviewers", "person": "me"}),
    );
    // Tagged with the persona's own label: assigned to it.
    let added = goal(
        &pile.path,
        "goals_add",
        json!({"persona": "me", "title": "Shared goal", "tags": ["me"]}),
    );
    let goal_id = id_after("Added goal ", &added);

    pile.maintain_attention();
    let baseline = orient_poll(&pile.path, "me");
    assert!(baseline.is_empty());

    // A group name as a tag is a topic: it addresses nobody.
    goal(
        &pile.path,
        "goals_add",
        json!({"persona": "peer", "title": "Group-tagged goal", "tags": ["reviewers"]}),
    );
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());

    let addressed = goal(
        &pile.path,
        "goals_add",
        json!({"persona": "peer", "title": "Group-addressed goal for @Reviewers"}),
    );
    let addressed_goal = id_after("Added goal ", &addressed);
    pile.maintain_attention();
    let news = orient_poll(&pile.path, "me");
    assert!(
        news.contains(&format!(
            "goal [{}] \"Group-addressed goal for @Reviewers\" by peer mentions you",
            short(&addressed_goal)
        )),
        "unexpected news: {news}"
    );
    // Accepted output appends a receipt; suppression begins once its
    // independent projection has caught up.
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());

    let foreign = goal(
        &pile.path,
        "goals_note",
        json!({"persona": "peer", "id": goal_id, "note": "foreign observation"}),
    );
    let foreign_id = id_after("Added note ", &foreign);
    pile.maintain_attention();
    let news = orient_poll(&pile.path, "me");
    assert!(
        news.contains(&format!(
            "note on [{}] \"Shared goal\" by peer: foreign observation",
            short(&goal_id)
        )),
        "unexpected news: {news}"
    );
    let _ = &foreign_id;
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());

    goal(
        &pile.path,
        "goals_note",
        json!({"persona": "me", "id": goal_id, "note": "my own note"}),
    );
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());

    let unattributed = goal(
        &pile.path,
        "goals_note",
        json!({"id": goal_id, "note": "unattributed observation"}),
    );
    let unattributed_id = id_after("Added note ", &unattributed);
    pile.maintain_attention();
    let news = orient_poll(&pile.path, "me");
    // Open world: a note with no acting persona simply drops the clause.
    assert!(
        news.contains(&format!(
            "note on [{}] \"Shared goal\": unattributed observation",
            short(&goal_id)
        )),
        "unexpected news: {news}"
    );
    let _ = &unattributed_id;

    let unrelated = goal(
        &pile.path,
        "goals_add",
        json!({"persona": "peer", "title": "Unrelated goal"}),
    );
    let unrelated_goal = id_after("Added goal ", &unrelated);
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());
    goal(
        &pile.path,
        "goals_note",
        json!({
            "persona": "peer",
            "id": unrelated_goal,
            "note": "group-tagged aside",
            "tags": ["reviewers"],
        }),
    );
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());
    let direct = goal(
        &pile.path,
        "goals_note",
        json!({
            "persona": "peer",
            "id": unrelated_goal,
            "note": "@reviewers direct ping",
        }),
    );
    let direct_id = id_after("Added note ", &direct);
    pile.maintain_attention();
    let news = orient_poll(&pile.path, "me");
    assert!(
        news.contains(&format!(
            "note on [{}] \"Unrelated goal\" by peer mentions you: @reviewers direct ping",
            short(&unrelated_goal)
        )),
        "unexpected news: {news}"
    );
    let _ = &direct_id;

    let participated = goal(
        &pile.path,
        "goals_add",
        json!({"persona": "peer", "title": "Participated goal"}),
    );
    let participated_goal = id_after("Added goal ", &participated);
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());
    let joining = goal(
        &pile.path,
        "goals_note",
        json!({
            "persona": "me",
            "id": participated_goal,
            "note": "joining the discussion",
        }),
    );
    let joining_id = id_after("Added note ", &joining);
    pile.maintain_attention();
    // Writing on a goal subscribes nobody: neither the own note nor the
    // goal's earlier status is news, and a later reply is not either.
    assert!(orient_poll(&pile.path, "me").is_empty());
    let _ = &joining_id;
    goal(
        &pile.path,
        "goals_note",
        json!({
            "persona": "peer",
            "id": participated_goal,
            "note": "peer response",
        }),
    );
    pile.maintain_attention();
    assert!(orient_poll(&pile.path, "me").is_empty());
}
