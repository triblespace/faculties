//! Identity, coverage and resumption.

use super::hn::{Answer, Fetched};
use super::*;

fn story(id: u64, title: &str) -> MappedItem {
    MappedItem {
        external_id: id.to_string(),
        item_type: Some("story".into()),
        author: Some("pg".into()),
        created_unix: Some(1_200_000_000),
        title: Some(title.into()),
        ..MappedItem::default()
    }
}

#[test]
fn the_same_item_is_one_version_and_counters_only_change_the_sighting() {
    let (a, va) = version_fragment(HACKER_NEWS, &story(1, "t")).unwrap();
    let (b, vb) = version_fragment(HACKER_NEWS, &story(1, "t")).unwrap();
    assert_eq!(va, vb);
    assert_eq!(a.facts(), b.facts());
    let (_, edited) = version_fragment(HACKER_NEWS, &story(1, "t2")).unwrap();
    assert_ne!(va, edited);
    // The anchor is the same for both versions.
    let mut facts = TribleSet::new();
    facts += a.facts().clone();
    facts += version_fragment(HACKER_NEWS, &story(1, "t2"))
        .unwrap()
        .0
        .facts()
        .clone();
    let anchors = anchors_of(&facts, HACKER_NEWS.id, "1");
    assert_eq!(anchors.len(), 1);
    assert_eq!(versions_of(&facts, *anchors.first().unwrap()).len(), 2);
    let at = crate::clock::point(Epoch::from_unix_seconds(1.0)).unwrap();
    let s1 = sighting_fragment(va, at, Some(3), None, None);
    let s2 = sighting_fragment(va, at, Some(4), None, None);
    assert_ne!(s1.root(), s2.root());
}

#[test]
fn a_numbered_id_keys_its_anchor_by_number_and_another_by_text() {
    let numbered = item_anchor(HACKER_NEWS.id, "8863");
    let texted = item_anchor(HACKER_NEWS.id, "t3_abc");
    let padded = item_anchor(HACKER_NEWS.id, "08863");
    let mut facts = TribleSet::new();
    for fragment in [&numbered, &texted, &padded] {
        facts += fragment.facts().clone();
    }
    // No blob for a number: the anchor is two inline facts.
    assert_eq!(numbered.facts().len(), 2);
    assert_eq!(anchors_of(&facts, HACKER_NEWS.id, "8863").len(), 1);
    assert_eq!(anchors_of(&facts, HACKER_NEWS.id, "t3_abc").len(), 1);
    // A non-canonical decimal is a text id, not the number.
    assert_ne!(
        anchors_of(&facts, HACKER_NEWS.id, "08863"),
        anchors_of(&facts, HACKER_NEWS.id, "8863")
    );
}

#[test]
fn a_reply_links_its_parent_anchor_and_the_parent_lists_it() {
    let mut comment = story(2, "");
    comment.item_type = Some("comment".into());
    comment.title = None;
    comment.parent = Some("1".into());
    let mut facts = TribleSet::new();
    facts += version_fragment(HACKER_NEWS, &story(1, "t"))
        .unwrap()
        .0
        .facts()
        .clone();
    facts += version_fragment(HACKER_NEWS, &comment)
        .unwrap()
        .0
        .facts()
        .clone();
    let parent = *anchors_of(&facts, HACKER_NEWS.id, "1").first().unwrap();
    let child = *anchors_of(&facts, HACKER_NEWS.id, "2").first().unwrap();
    assert_eq!(children_of(&facts, parent), BTreeSet::from([child]));
    let version = *versions_of(&facts, child).first().unwrap();
    assert_eq!(parents_of(&facts, version), BTreeSet::from([parent]));
}

#[test]
fn coverage_algebra() {
    let covered = merge_intervals([(0, 3), (3, 5), (7, 9), (20, 25)]);
    assert_eq!(covered, vec![(1, 5), (8, 9), (21, 25)]);
    assert_eq!(gaps(&covered, 1, 30), vec![(6, 7), (10, 20), (26, 30)]);
    assert_eq!(gaps(&covered, 2, 4), vec![]);
    assert_eq!(covered_count(&covered, 4, 22), 2 + 2 + 2);
    assert_eq!(
        answered_runs(&[1, 2, 3, 5, 7, 8]),
        vec![(0, 3), (4, 5), (6, 8)]
    );
    assert_eq!(plan(&covered, &vec![(1, 12)], 3), vec![6, 7, 10]);
}

fn answered(id: u64, json: &str) -> (u64, Fetched) {
    let raw = json.as_bytes().to_vec();
    (
        id,
        Fetched::Answered {
            answer: super::hn::parse_item(id, &raw).unwrap(),
            raw,
        },
    )
}

/// A run that committed one batch and was killed before ensuring its
/// derived views: the next run ensures, reads the receipts, and asks only
/// what is unanswered, the failed id included; coverage tells the null
/// apart from the failure.
#[test]
fn a_killed_run_resumes_and_coverage_tells_null_from_failed() {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("feed.pile");
    let key = directory.path().join("feed.key");
    std::fs::File::create(&pile).unwrap();
    crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
    let feed = Feed::new(crate::storage::Storage::new(
        pile.clone(),
        Some(key.clone()),
    ));

    let mut results = Vec::new();
    for id in 1..=6u64 {
        results.push(match id {
            3 => (3, Fetched::Failed("HTTP 503".into())),
            5 => answered(5, "null"),
            _ => answered(id, &format!(r#"{{"id":{id},"type":"comment","by":"u{id}","parent":1,"text":"t{id}","time":{id}}}"#)),
        });
    }
    let at = crate::clock::point(Epoch::from_unix_seconds(100.0)).unwrap();
    let batch = super::cli::build_batch(HACKER_NEWS, &results, at, true, true).unwrap();
    assert_eq!((batch.items, batch.nulls, batch.failed.len()), (4, 1, 1));
    let mut fragment = law_fragment(HACKER_NEWS);
    fragment += batch.fragment;
    fragment += cutoff_fragment(HACKER_NEWS.id, 8, at);
    // Committed, never ensured: the process "dies" here.
    feed.commit(fragment, "test batch", false).unwrap();

    let feed = Feed::new(crate::storage::Storage::new(pile, Some(key)));
    feed.ensure().unwrap();
    let (covered, latest, with_items) = feed
        .read(|facts, _, notes| {
            assert!(notes.is_empty(), "{notes:?}");
            Ok((
                merge_intervals(coverage_intervals(facts, HACKER_NEWS.id)?),
                cutoffs(facts, HACKER_NEWS.id)?,
                numbers_with_versions(facts, HACKER_NEWS.id)?,
            ))
        })
        .unwrap();
    assert_eq!(covered, vec![(1, 2), (4, 6)]);
    assert_eq!(latest, vec![8]);
    // Item 1's anchor exists as every comment's parent; it has a version too.
    assert_eq!(with_items, BTreeSet::from([1, 2, 4, 6]));
    // Answered 1..=6 minus the failure: 5 answered, 4 items, so 1 null (id 5).
    assert_eq!(covered_count(&covered, 1, 8), 5);
    // The resumed plan asks the failed id and what was never asked.
    assert_eq!(plan(&covered, &vec![(1, 8)], usize::MAX), vec![3, 7, 8]);
}

#[test]
fn a_null_answer_is_counted_and_never_a_version() {
    let results = vec![answered(9, "null")];
    let at = crate::clock::point(Epoch::from_unix_seconds(1.0)).unwrap();
    let batch = super::cli::build_batch(HACKER_NEWS, &results, at, true, true).unwrap();
    assert_eq!((batch.items, batch.nulls), (0, 1));
    let facts = batch.fragment.facts().clone();
    assert!(numbers_with_versions(&facts, HACKER_NEWS.id)
        .unwrap()
        .is_empty());
    assert_eq!(
        coverage_intervals(&facts, HACKER_NEWS.id).unwrap(),
        vec![(8, 9)]
    );
    let _ = Answer::Null;
}

#[test]
fn in_ranges_holds_exactly_the_covered_ids() {
    let covered = merge_intervals([(0, 3), (5, 7), (9, 10)]);
    let held: Vec<u64> = (0..=12).filter(|id| in_ranges(&covered, *id)).collect();
    assert_eq!(held, vec![1, 2, 3, 6, 7, 10]);
    assert!(!in_ranges(&Vec::new(), 1));
}

#[test]
fn typed_feed_commits_ensures_indexes_and_reopens_without_legacy_key() -> Result<()> {
    use crate::storage::{Author, KeyedWriteRefused, Storage};
    use triblespace::core::{repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("feed.pile");
    std::fs::File::create(&path)?;
    let key = dir.path().join("self.key");
    let other = dir.path().join("other.key");
    signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
    signing_key_file::init_typed(&other, SCHEME_ML_DSA_44)?;

    let storage = Storage::shared_local(path.clone(), Some(key.clone()));
    let root = storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        Ok(storage
            .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?
            .handle())
    })?;
    let storage = storage.with_collections([(DEFAULT_SCOPE_ID, root)].into());
    let feed = Feed::new(storage.clone());

    let at1 = crate::clock::point(Epoch::from_unix_seconds(100.0))?;
    let mut first = law_fragment(HACKER_NEWS);
    let (v1, _) = version_fragment(HACKER_NEWS, &story(10, "marigold quartz"))?;
    first += v1;
    first += cutoff_fragment(HACKER_NEWS.id, 10, at1);
    // Commit without ensuring, then close and reopen to exercise ensure() on ML-DSA-44.
    feed.commit(first, "first typed batch", false)?;
    storage.close()?;

    let reopened = Storage::shared_local(path.clone(), Some(key.clone()))
        .with_collections([(DEFAULT_SCOPE_ID, root)].into());
    let feed = Feed::new(reopened.clone());
    feed.ensure()?;
    let seen = feed.read(|facts, _, notes| {
        assert!(notes.is_empty(), "{notes:?}");
        Ok(numbers_with_versions(facts, HACKER_NEWS.id)?)
    })?;
    assert_eq!(seen, BTreeSet::from([10]));

    let (title_docs, text_docs) = feed.index()?;
    assert_eq!((title_docs, text_docs), (1, 0));
    let (hits, notes) = feed.search("marigold")?;
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(hits.len(), 1);

    // A later ensured commit must advance the already-registered BM25 cover automatically.
    let mut second_item = story(11, "bergamot");
    second_item.content = Some("cardamom infusion".into());
    let (v2, _) = version_fragment(HACKER_NEWS, &second_item)?;
    feed.commit(v2, "second typed batch", true)?;
    reopened.close()?;

    let denied = Feed::new(
        Storage::new(path.clone(), Some(other)).with_collections([(DEFAULT_SCOPE_ID, root)].into()),
    );
    let (v3, _) = version_fragment(HACKER_NEWS, &story(12, "unadmitted"))?;
    for error in [
        denied.commit(v3, "refused", true).unwrap_err(),
        denied.index().unwrap_err(),
    ] {
        assert_eq!(
            error
                .downcast_ref::<KeyedWriteRefused>()
                .context("expected WRITE refusal")?
                .collection,
            root
        );
    }

    let final_storage =
        Storage::shared_local(path, Some(key)).with_collections([(DEFAULT_SCOPE_ID, root)].into());
    let feed = Feed::new(final_storage.clone());
    let (hits2, notes2) = feed.search("cardamom")?;
    assert!(notes2.is_empty(), "{notes2:?}");
    assert_eq!(hits2.len(), 1);
    final_storage.with_authored(|writer, _| {
        let commits = writer.store().snapshot()?.keyed_commits(root)?;
        assert_eq!(commits.len(), 2);
        assert!(commits
            .iter()
            .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
        Ok(())
    })?;
    final_storage.close()
}

#[test]
fn feed_index_propagates_unmappable_foundation_error() {
    use crate::storage::residual_fixture::{malformed_in, storage};

    let dir = tempfile::tempdir().unwrap();
    let storage = storage(dir.path());
    malformed_in(&storage, DEFAULT_SCOPE_ID);
    let feed = Feed::new(storage.clone());
    let err = feed.index().unwrap_err();
    assert!(
        format!("{err:#}").contains("maintain a Feed BM25 cover"),
        "{err:#}"
    );
    storage.close().unwrap();
}
