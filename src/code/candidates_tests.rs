use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::code::operations::{IngestOptions, Revision};
use crate::schemas::code::DEFAULT_SCOPE_ID;
use crate::storage::initialize_signer;
use triblespace::core::collection::CollectionStoreExt;

#[path = "../../tests/support/code_git.rs"]
mod code_git;

struct Fixture {
    directory: tempfile::TempDir,
    code: Code,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("code.pile");
        let key = directory.path().join("code.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            directory,
            code: Code::new(pile, Some(key)),
        }
    }

    fn repo(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.directory.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            fs::write(dir.join(name), text).unwrap();
        }
        code_git::initialize(&dir);
        self.code
            .ingest(&[dir.clone()], &IngestOptions::default())
            .unwrap();
        dir
    }

    fn item(&self, name: &str) -> Id {
        self.code.find(name, &Filter::default()).unwrap().hits[0].item
    }
}

fn commit(dir: &Path) -> String {
    let repo = git2::Repository::open(dir).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all(["."], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let parent = repo.head().unwrap().peel_to_commit().unwrap();
    let signature = git2::Signature::new(
        "fixture",
        "fixture@example.invalid",
        &git2::Time::new(7200, 0),
    )
    .unwrap();
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        "second",
        &tree,
        &[&parent],
    )
    .unwrap()
    .to_string()
}

const SEED: &str = "pub fn seed() { sensor::pulse(\"stellar telemetry pulse\"); }\n";

#[test]
fn candidates_keep_independent_reasons_exact_places_and_literal_source() {
    let fixture = Fixture::new();
    fixture.repo("consumer", &[("seed.rs", SEED), ("copy.rs", SEED)]);
    fixture.repo(
        "helpers",
        &[
            (
                "prose.rs",
                "/// Stellar telemetry pulse.\npub fn describe() {}\n",
            ),
            ("calls.rs", "pub fn emit() { sensor::pulse(); }\n"),
        ],
    );
    fixture.code.index().unwrap();
    let seed = fixture.item("seed");
    let report = fixture
        .code
        .candidates(seed, 20, true, &Filter::default())
        .unwrap();
    assert_eq!(report.exact_placements.len(), 2);
    assert!(report.candidates.iter().all(|row| row.item != seed));
    let prose = report
        .candidates
        .iter()
        .find(|row| row.places[0].name.as_deref() == Some("describe"))
        .unwrap();
    assert!(prose.lexical.doc > 0.0);
    assert!(prose.shared_mentions.is_empty(), "{prose:?}");
    let calls = report
        .candidates
        .iter()
        .find(|row| row.places[0].name.as_deref() == Some("emit"))
        .unwrap();
    assert!(calls.lexical.source_tokens > 0.0);
    assert!(calls
        .shared_mentions
        .iter()
        .any(|reason| reason.spelling.as_deref() == Some("sensor::pulse")));
    assert!(calls.source.as_ref().unwrap().contains("sensor::pulse();"));
    assert_eq!(calls.places[0].line, 1);
    assert_eq!(calls.places[0].end_line, 1);
    assert!(report.candidates.len() <= 40);
}

#[test]
fn stored_mentions_drive_retrieval_even_when_not_in_the_source_tokens() {
    let fixture = Fixture::new();
    fixture.repo(
        "consumer",
        &[("seed.rs", SEED), ("other.rs", "pub fn annotated() {}\n")],
    );
    let seed = fixture.item("seed");
    let other = fixture.item("annotated");
    let mention = super::super::text_handle("later_extractor_annotation");
    fixture
        .code
        .storage()
        .with_store(|store, signer, runtime| {
            let collection = fixture.code.storage().open_collection_write(
                store,
                DEFAULT_SCOPE_ID,
                signer.verifying_key(),
                runtime,
            )?;
            let mut fragment = Fragment::empty();
            fragment += entity! { ExclusiveId::force_ref(&seed) @ attrs::mentions: mention };
            fragment += entity! { ExclusiveId::force_ref(&other) @ attrs::mentions: mention };
            store.commit(collection, signer, fragment)?;
            // What a writer does after its commit; reads never attach.
            drop(runtime.block_on(crate::storage::ensure_downstream(store, collection, signer))?);
            Ok(())
        })
        .unwrap();
    fixture.code.index().unwrap();
    let report = fixture
        .code
        .candidates(seed, 1, false, &Filter::default())
        .unwrap();
    let row = report
        .candidates
        .iter()
        .find(|row| row.item == other)
        .unwrap();
    let reason = row
        .shared_mentions
        .iter()
        .find(|reason| reason.handle == mention)
        .unwrap();
    assert_eq!(reason.spelling, None);
    assert_eq!(reason.items, 1);
}

#[test]
fn repo_and_historical_scope_precede_both_channel_limits() {
    let fixture = Fixture::new();
    fixture.repo("consumer", &[("seed.rs", SEED)]);
    let seed = fixture.item("seed");
    let noise: String = (0..120)
        .map(|n| {
            format!("/// Stellar telemetry pulse.\npub fn noise_{n}() {{ sensor::pulse(); }}\n")
        })
        .collect();
    fixture.repo("noise", &[("noise.rs", &noise)]);
    let target = fixture.repo(
        "target",
        &[("helper.rs", "pub fn previous() { sensor::pulse(); }\n")],
    );
    let old = git2::Repository::open(&target)
        .unwrap()
        .head()
        .unwrap()
        .target()
        .unwrap()
        .to_string();
    let previous = fixture.item("previous");
    fs::write(
        target.join("helper.rs"),
        "pub fn current() { sensor::pulse(); }\n",
    )
    .unwrap();
    let new = commit(&target);
    fixture
        .code
        .ingest(&[target], &IngestOptions::default())
        .unwrap();
    fixture.code.index().unwrap();
    for (revision, name, item) in [
        (old, "previous", previous),
        (new, "current", fixture.item("current")),
    ] {
        let filter = Filter {
            repo: Some("target".to_owned()),
            kind: Some("fn".to_owned()),
            revision: Revision::Selector(revision.clone()),
        };
        let report = fixture.code.candidates(seed, 1, false, &filter).unwrap();
        assert_eq!(report.lexical_items, 1, "{report:?}");
        assert_eq!(report.mention_items, 1);
        assert!(report.exact_placements.is_empty());
        assert_eq!(report.candidates.len(), 1);
        let row = &report.candidates[0];
        assert_eq!(row.item, item);
        assert_eq!(row.lexical_rank, Some(1));
        assert_eq!(row.mention_rank, Some(1));
        assert_eq!(row.places[0].name.as_deref(), Some(name));
        assert!(row
            .places
            .iter()
            .all(|place| place.repo == "target" && place.scan.contains(&revision[..8])));
        assert!(row.shared_mentions.iter().all(|reason| reason.items == 1));
    }
}

#[test]
fn cli_and_mcp_share_candidate_scope_and_source_output() {
    use crate::code::{cli, mcp};
    use crate::mcp::Faculty;
    use crate::out::{Out, Part};
    use anybytes::Bytes;
    use clap::Parser;
    let fixture = Fixture::new();
    fixture.repo(
        "consumer",
        &[
            ("seed.rs", SEED),
            ("calls.rs", "pub fn emit() { sensor::pulse(); }\n"),
        ],
    );
    fixture.code.index().unwrap();
    let item = format!("{:x}", fixture.item("seed"));
    let pile = fixture.directory.path().join("code.pile");
    let key = fixture.directory.path().join("code.key");
    let cli = cli::Cli::try_parse_from([
        "code",
        "--pile",
        pile.to_str().unwrap(),
        "--key",
        key.to_str().unwrap(),
        "candidates",
        &item,
        "--top",
        "2",
        "--source",
        "--kind",
        "fn",
    ])
    .unwrap();
    let mut cli_text = String::new();
    cli::execute(
        cli,
        &mut Out::new(&mut |part| {
            if let Part::Text { text } = part {
                cli_text.push_str(&text);
            }
            Ok(())
        }),
    )
    .unwrap();
    let args = serde_json::to_vec(&serde_json::json!({
        "item": item, "top": 2, "source": true, "kind": "fn",
    }))
    .unwrap();
    let mut mcp_text = String::new();
    mcp::Code::new(pile, Some(key))
        .call(
            "code_candidates",
            Bytes::from_source(args),
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    mcp_text.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
    assert_eq!(cli_text, mcp_text);
    assert!(cli_text.contains("source from first placement"));
    assert!(cli_text.contains("sensor::pulse();"));
    assert!(cli_text.contains("Candidate evidence only"));
}

/// A foundation of the Code collection is stranded on another host: the
/// questions answer over what is here and name it in their provenance, a
/// miss carries the note, and the operations that decide from what they do
/// not see refuse: an ingest skips what it believes already catalogued and
/// a share sends only an unambiguous match.
#[test]
fn questions_answer_while_a_code_foundation_is_away() {
    use crate::code::share::ShareRequest;
    use crate::storage::residual_fixture::{
        refuses_incomplete, storage, strand_in, unrelated_fragment,
    };
    let directory = tempfile::tempdir().unwrap();
    let storage = storage(directory.path());
    let code = Code::with_storage(storage.clone());
    let dir = directory.path().join("repo");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("lib.rs"), SEED).unwrap();
    code_git::initialize(&dir);
    code.ingest(&[dir.clone()], &IngestOptions::default())
        .unwrap();
    code.index().unwrap();
    let away = strand_in(&storage, DEFAULT_SCOPE_ID, unrelated_fragment());
    let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));

    let found = code.find("seed", &Filter::default()).unwrap();
    assert_eq!(found.hits.len(), 1);
    assert!(
        named(&found.provenance.notes),
        "{:?}",
        found.provenance.notes
    );
    let seed = found.hits[0].item;
    assert!(named(
        &code
            .uses("sensor", &Filter::default())
            .unwrap()
            .provenance
            .notes
    ));
    assert!(named(
        &code.stats(&Filter::default()).unwrap().provenance.notes
    ));
    assert!(named(
        &code
            .duplicates(1, false, &Filter::default())
            .unwrap()
            .provenance
            .notes
    ));
    assert!(named(&code.show("seed", false).unwrap().provenance.notes));
    let error = code.show("nowhere_defined", false).unwrap_err();
    assert!(format!("{error:#}").contains(&away), "{error:#}");
    let searched = code
        .search("stellar telemetry", Tier::Both, 5, &Filter::default())
        .unwrap();
    assert!(named(&searched.provenance.notes));
    assert!(named(
        &code
            .candidates(seed, 5, false, &Filter::default())
            .unwrap()
            .provenance
            .notes
    ));

    let refused = |error: anyhow::Error| assert!(refuses_incomplete(&error, &away), "{error:#}");
    fs::write(dir.join("more.rs"), "pub fn more() {}\n").unwrap();
    refused(
        code.ingest(&[dir.clone()], &IngestOptions::default())
            .unwrap_err(),
    );
    refused(
        code.share_plan(&ShareRequest {
            selector: "seed".to_owned(),
            filter: Filter::default(),
            path: None,
            lines: None,
            note: None,
        })
        .unwrap_err(),
    );
    storage.close().unwrap();
}

/// A malformed raw foundation is upkeep's to refuse: a read, which takes the
/// stored attachments only, leaves it pending and names it. A malformed
/// attachment the read actually selects fails loudly.
#[test]
fn code_names_a_raw_pending_foundation_but_rejects_a_malformed_attachment() {
    use crate::storage::residual_fixture::{
        is_fault, malformed_attachment_in, malformed_in, storage,
    };
    let directory = tempfile::tempdir().unwrap();
    let storage = storage(directory.path());
    let code = Code::with_storage(storage.clone());
    let pending = malformed_in(&storage, DEFAULT_SCOPE_ID);
    let found = code.find("seed", &Filter::default()).unwrap();
    assert!(found.hits.is_empty());
    assert!(
        found
            .provenance
            .notes
            .iter()
            .any(|note| note.contains(&pending)),
        "{:?}",
        found.provenance.notes
    );
    malformed_attachment_in(&storage, DEFAULT_SCOPE_ID);
    let error = code.find("seed", &Filter::default()).unwrap_err();
    assert!(is_fault(&error), "{error:#}");
    storage.close().unwrap();
}

/// What the store holds, by kind: (commits, merges, maps).
fn published(storage: &crate::storage::Storage) -> (usize, usize, usize) {
    use triblespace::core::repo::SnapshotSource as _;
    storage
        .with_pile(|pile, _| {
            let found = crate::storage::discovered_records(&pile.snapshot()?)?;
            Ok((
                found.commits().len(),
                found.merges().len(),
                found.attaches().len(),
            ))
        })
        .unwrap()
}

/// The Code fact pair's lag as the store holds it, measured without reading
/// through it.
fn code_lag(storage: &crate::storage::Storage) -> crate::storage::FactLag {
    use triblespace::core::repo::SnapshotSource as _;
    storage
        .with_store(|store, signer, runtime| {
            let source = storage.open_collection_read(
                store,
                DEFAULT_SCOPE_ID,
                signer.verifying_key(),
                runtime,
            )?;
            let (succinct, rank9) = crate::storage::attach_fact_indexes(store, source)?;
            crate::storage::FactLag::of(&store.snapshot()?, source, succinct, rank9)
        })
        .unwrap()
}

/// The writer keeps the attachments current and the reads only read: after an
/// ingest the fact pair reaches every foundation before anyone asks, and two
/// reads afterwards publish no record at all.
#[test]
fn an_ingest_leaves_the_facts_attached_and_reads_publish_nothing() {
    use crate::storage::residual_fixture::storage;
    let directory = tempfile::tempdir().unwrap();
    let storage = storage(directory.path());
    let code = Code::with_storage(storage.clone());
    let dir = directory.path().join("repo");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("lib.rs"), SEED).unwrap();
    code_git::initialize(&dir);
    code.ingest(&[dir.clone()], &IngestOptions::default())
        .unwrap();

    let lag = code_lag(&storage);
    assert!(lag.is_current(), "after ingest: {lag}");

    let before = published(&storage);
    let found = code.find("seed", &Filter::default()).unwrap();
    assert_eq!(found.hits.len(), 1);
    assert!(
        found.provenance.notes.is_empty(),
        "{:?}",
        found.provenance.notes
    );
    let again = code.find("seed", &Filter::default()).unwrap();
    assert_eq!(again.hits.len(), 1);
    code.uses("sensor", &Filter::default()).unwrap();
    assert_eq!(published(&storage), before, "a read published records");
    storage.close().unwrap();
}

/// A commit nobody attached yet is lag, not loss, and a read neither hides it
/// nor repairs it: the answer comes from what is attached, the note names the
/// foundation, and only explicit upkeep makes it readable.
#[test]
fn a_lagging_attachment_is_named_by_the_read_not_rebuilt() {
    use crate::storage::residual_fixture::{storage, unrelated_fragment};
    let directory = tempfile::tempdir().unwrap();
    let storage = storage(directory.path());
    let code = Code::with_storage(storage.clone());
    let dir = directory.path().join("repo");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("lib.rs"), SEED).unwrap();
    code_git::initialize(&dir);
    code.ingest(&[dir.clone()], &IngestOptions::default())
        .unwrap();

    // A commit whose bytes are here but whose writer did not ensure its
    // attachments.
    let lagging = storage
        .with_pile(|pile, signer| {
            let source =
                storage.open_collection_local(pile, DEFAULT_SCOPE_ID, signer.verifying_key())?;
            let commit = pile.commit(source, signer, unrelated_fragment())?;
            Ok(hex::encode(commit.data().raw))
        })
        .unwrap();
    assert!(!code_lag(&storage).is_current());

    let before = published(&storage);
    let found = code.find("seed", &Filter::default()).unwrap();
    assert_eq!(found.hits.len(), 1);
    assert!(
        found
            .provenance
            .notes
            .iter()
            .any(|note| note.contains(&lagging)),
        "{:?}",
        found.provenance.notes
    );
    assert_eq!(published(&storage), before, "a read rebuilt the lag");
    assert!(!code_lag(&storage).is_current());

    storage
        .with_store(|store, signer, runtime| {
            let source = storage.open_collection_read(
                store,
                DEFAULT_SCOPE_ID,
                signer.verifying_key(),
                runtime,
            )?;
            drop(runtime.block_on(crate::storage::ensure_downstream(store, source, signer))?);
            Ok(())
        })
        .unwrap();
    let found = code.find("seed", &Filter::default()).unwrap();
    assert!(
        found.provenance.notes.is_empty(),
        "{:?}",
        found.provenance.notes
    );
    storage.close().unwrap();
}

#[test]
fn switched_code_ingest_indexes_and_replays_without_the_retired_key() -> anyhow::Result<()> {
    use crate::code::index::Tier;
    use triblespace::core::{
        collection::{attached_to, CollectionRead},
        repo::{KeyedCommitRead, SnapshotSource},
        signing::SCHEME_ML_DSA_44,
        signing_key_file,
    };
    let f = Fixture::new();
    let key = f.directory.path().join("code.key");
    let pile = f.directory.path().join("code.pile");
    let storage = f.code.storage();
    let old = storage.with_authored(|writer, runtime| {
        let id = writer.key().id();
        Ok(storage
            .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &id, runtime)?
            .handle())
    })?;
    let retired = key.with_file_name(signing_key_file::switch::RETIRED_NAME);
    fs::rename(&key, &retired)?;
    signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
    let (root, author) = storage.with_authored(|writer, runtime| {
        let crate::storage::NodeKey::Keyed(node) = writer.key() else {
            unreachable!()
        };
        let id = writer.key().id();
        let source =
            storage.open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &id, runtime)?;
        Ok((source.handle(), node.handle()))
    })?;
    let dir = f.repo(
        "garden",
        &[("lib.rs", "/// First bloom\npub fn freesia() {}\n")],
    );
    let stale = Code::with_storage(
        storage
            .clone()
            .with_collections([(DEFAULT_SCOPE_ID, old)].into_iter().collect()),
    );
    let error = stale
        .ingest(std::slice::from_ref(&dir), &IngestOptions::default())
        .unwrap_err();
    assert!(
        error
            .downcast_ref::<crate::storage::KeyedWriteRefused>()
            .is_some(),
        "{error:#}"
    );
    let report = f.code.index()?;
    assert!(report.doc_documents > 0 && report.text_documents > 0);
    fs::rename(retired, f.directory.path().join("put-away.key"))?;
    fs::write(
        dir.join("lib.rs"),
        "/// Second bloom\npub fn foxglove() {}\n",
    )?;
    commit(&dir);
    for _ in 0..2 {
        f.code
            .ingest(std::slice::from_ref(&dir), &IngestOptions::default())?;
    }
    assert_eq!(f.code.find("foxglove", &Filter::default())?.hits.len(), 1);
    let search = f
        .code
        .search("foxglove", Tier::Text, 5, &Filter::default())?;
    assert!(search.stale.is_none() && !search.groups.is_empty());
    let mut owned = crate::code::ingest::CodeImportWriter::open(&pile, Some(&key))?;
    assert!(owned.commit_unit()?.is_none());
    owned.close(Ok(()))?;
    let mut store = crate::storage::open_pile_strict_as_keyed(&pile, author)?;
    let snapshot = store.snapshot()?;
    assert_eq!(snapshot.records()?.count(), 0, "legacy records");
    let claims = snapshot.keyed_commits(root)?;
    assert_eq!(claims.len(), 2, "one per revision, none for replay");
    for claim in claims {
        assert_eq!(claim.public_key(), author);
        claim.verify(&snapshot)?;
    }
    let indexes = attached_to(&snapshot, root)?;
    assert_eq!(indexes.len(), 4, "Succinct, Rank9 and two lexical indexes");
    for target in indexes {
        let records = snapshot.inner().keyed_attaches(target.handle)?;
        assert_eq!(records.len(), 2);
        for record in records {
            assert_eq!(record.public_key(), author);
            record.verify(&snapshot)?;
        }
    }
    drop(snapshot);
    store.close()?;
    Ok(())
}
