//! Disposable local piles only: no ambient routes, models, network or GPU.
use super::*;
use crate::mcp::Faculty;
use crate::out::{Out, Part};
use crate::schemas::{config::config, files::file, memory::ctx, wiki, workspace};
use crate::storage::{CollectionRoutes, Storage};
use clap::Parser;
use std::collections::{BTreeMap, BTreeSet};
use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;

const KNOWLEDGE: Id = crate::schemas::wiki::DEFAULT_SCOPE_ID;
const MEMORY: Id = crate::schemas::memory::DEFAULT_SCOPE_ID;
const FILES: Id = crate::schemas::files::DEFAULT_SCOPE_ID;
const MAIL: Id = crate::schemas::mail::DEFAULT_SCOPE_ID;
const TEAMS: Id = crate::schemas::teams::DEFAULT_SCOPE_ID;
const DISCORD: Id = crate::schemas::discord::DEFAULT_SCOPE_ID;

struct Fixture {
    directory: tempfile::TempDir,
    owner: Storage,
    selected: Storage,
    routes: CollectionRoutes,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("search.pile");
        let key = directory.path().join("search.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let owner = Storage::shared_local(pile, Some(key));
        let routes = owner
            .with_store(|store, signer, _| {
                [KNOWLEDGE, MEMORY, FILES, MAIL, TEAMS, DISCORD]
                    .into_iter()
                    .map(|scope| {
                        let collection = store.collection(
                            crate::collection_names::require_name(scope),
                            crate::collection_names::private_policy(signer.verifying_key()),
                        )?;
                        Ok((scope, collection.handle()))
                    })
                    .collect::<Result<CollectionRoutes>>()
            })
            .unwrap();
        let selected = owner.clone().with_collections(routes.clone());
        Self {
            directory,
            owner,
            selected,
            routes,
        }
    }

    fn publish(&self, scope: Id, fragment: Fragment) {
        self.selected
            .with_store(|store, signer, runtime| {
                let source = self.selected.open_collection_write(
                    store,
                    scope,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(source, signer, fragment)?;
                // Match the ordinary faculty writer: publish durable views
                // before the search reader freezes its stored observation.
                if scope == KNOWLEDGE {
                    let latest = crate::knowledge::latest_for_source(store, source)?;
                    runtime.block_on(crate::storage::seed_attached(store, latest, signer))?;
                }
                runtime.block_on(crate::storage::ensure_downstream(store, source, signer))?;
                Ok(())
            })
            .unwrap();
    }

    fn knowledge(&self, title: &str, body: &str, predecessors: &[Id]) -> Id {
        let fragment = wiki::revision_fragment(genid().id, title, body, &[], predecessors);
        let revision = fragment.root().unwrap();
        self.publish(KNOWLEDGE, fragment);
        revision
    }

    fn memory(&self, text: &str) -> Id {
        let fragment = entity! { metadata::tag: crate::schemas::memory::KIND_CHUNK_ID,
        ctx::summary: text.to_owned() };
        let chunk = fragment.root().unwrap();
        self.publish(MEMORY, fragment);
        chunk
    }

    fn file(&self, bytes: &[u8], name: &str) -> Id {
        let fragment = crate::files::stage(bytes.to_vec(), name, "text/plain").unwrap();
        let holder = fragment.root().unwrap();
        self.publish(FILES, fragment);
        holder
    }

    /// One synthetic message observed as IMAP UID `uid`; its wire id.
    fn mail(&self, uid: u32, subject: &str, body: &str) -> Id {
        let raw = format!(
            "From: Sender <sender@example.test>\r\nTo: me@example.test\r\nMessage-ID: <{uid}@example.test>\r\nSubject: {subject}\r\nContent-Type: text/plain\r\n\r\n{body}\r\n"
        );
        let publication = crate::mail::imap_publication(
            Id::new([0x5a; 16]).unwrap(),
            Id::new([0x5b; 16]).unwrap(),
            "INBOX",
            1,
            uid,
            raw.as_bytes(),
        )
        .unwrap();
        self.publish(MAIL, publication.mail);
        publication.wire
    }

    fn pin(&self) -> Storage {
        self.owner
            .with_store(|store, signer, _| {
                let mut routes = Fragment::empty();
                for (&scope, &handle) in &self.routes {
                    routes += entity! { config::anchor: scope, config::selects: handle };
                }
                let revision = entity! {
                    metadata::tag: workspace::WORKSPACE,
                    config::anchor: genid().id,
                    workspace::enrolled: true,
                    metadata::name: "Personal search fixture",
                    workspace::workspace_route*: routes,
                };
                let id = revision.root().unwrap();
                let config = store.collection(
                    "config",
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?;
                store.commit(config, signer, revision)?;
                let workspace =
                    crate::workspace::resolve_in(&store.snapshot()?, signer.verifying_key(), id)?
                        .expect("published workspace");
                Ok(self
                    .owner
                    .clone()
                    .with_workspace(workspace, signer.verifying_key()))
            })
            .unwrap()
    }

    fn query(&self, query: &str, limit: usize) -> Report {
        Search::with_storage(self.selected.clone())
            .query(Options {
                query,
                limit_per_source: limit,
            })
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.owner.close().unwrap();
    }
}

fn answered(source: &Source) -> (&[Hit], usize, bool) {
    match &source.outcome {
        Outcome::Answered {
            hits,
            total_matches,
            truncated,
        } => (hits, *total_matches, *truncated),
        Outcome::Unavailable { message } => panic!("unexpected unavailable source: {message}"),
    }
}

fn capture(operation: impl FnOnce(&mut Out<'_>) -> Result<()>) -> String {
    let mut text = String::new();
    operation(&mut Out::new(&mut |part| {
        match part {
            Part::Text { text: value } => text.push_str(&value),
            other => panic!("unexpected output {other:?}"),
        }
        Ok(())
    }))
    .unwrap();
    text
}

#[test]
fn exact_workspace_routes_and_method_labels_need_no_models() {
    let fixture = Fixture::new();
    fixture.knowledge("needle wiki", "body", &[]);
    fixture.memory("needle memory");
    fixture.file(b"body", "needle.txt");
    fixture
        .owner
        .with_store(|store, signer, _| {
            let sibling = store.collection(
                "wiki",
                CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(signer.verifying_key()),
                ),
            )?;
            store.commit(
                sibling,
                signer,
                wiki::revision_fragment(genid().id, "needle wrong root", "body", &[], &[]),
            )?;
            Ok(())
        })
        .unwrap();
    let storage = fixture.pin();
    let workspace = storage.selected_workspace().unwrap().id;
    assert_eq!(storage.collection_routes().unwrap().len(), 6);
    let report = Search::with_storage(storage)
        .query(Options {
            query: "needle",
            limit_per_source: DEFAULT_LIMIT,
        })
        .unwrap();
    assert_eq!(report.workspace_revision, Some(format!("{workspace:x}")));
    for (source, scope) in report.sources.iter().zip([KNOWLEDGE, MEMORY, FILES]) {
        assert_eq!(
            source.collection,
            Some(hex::encode(fixture.routes[&scope].raw))
        );
        assert_eq!(answered(source).1, 1);
    }
    assert_eq!(report.sources[0].method, "bm25_word_title_and_body_current");
    assert_eq!(
        report.sources[1].method,
        "bm25_least_summary_handle_per_chunk"
    );
    assert_eq!(
        report.sources[2].method,
        "substring_name_media_type_and_tags_only"
    );
}

#[test]
fn missing_role_is_unavailable_while_other_sources_answer() {
    let fixture = Fixture::new();
    fixture.memory("needle memory");
    fixture.file(b"needle only in file body", "unrelated.txt");
    let routes = BTreeMap::from([
        (MEMORY, fixture.routes[&MEMORY]),
        (FILES, fixture.routes[&FILES]),
    ]);
    let report = Search::with_storage(fixture.owner.clone().with_collections(routes))
        .query(Options {
            query: "needle",
            limit_per_source: 10,
        })
        .unwrap();
    assert!(matches!(&report.sources[0].outcome,
        Outcome::Unavailable { message } if message.contains("unconfigured")));
    assert_eq!(report.sources[0].collection, None);
    assert_eq!(answered(&report.sources[1]).1, 1);
    assert_eq!(
        answered(&report.sources[2]).1,
        0,
        "Files bodies are not searched"
    );
}

#[test]
fn unavailable_knowledge_payload_does_not_become_an_empty_answer() {
    let fixture = Fixture::new();
    fixture.memory("needle memory");
    fixture.file(b"body", "needle.txt");
    let missing = "needle absent body".to_owned().to_blob().get_handle();
    let mut fragment = Fragment::empty();
    let title = fragment.put::<blobencodings::UTF8String, _>("needle title".to_owned());
    fragment += wiki::revision_fragment_from_handles(genid().id, title, missing, &[], &[]);
    fixture.publish(KNOWLEDGE, fragment);
    let report = fixture.query("needle", 10);
    assert!(
        matches!(&report.sources[0].outcome, Outcome::Unavailable { message } if !message.is_empty())
    );
    assert_eq!(
        report.sources[0].collection,
        Some(hex::encode(fixture.routes[&KNOWLEDGE].raw))
    );
    assert_eq!(answered(&report.sources[1]).1, 1);
    assert_eq!(answered(&report.sources[2]).1, 1);
}

#[test]
fn unavailable_file_tag_fails_only_files_and_ordinary_search_reports_it() {
    let fixture = Fixture::new();
    fixture.knowledge("needle wiki", "body", &[]);
    fixture.memory("needle memory");
    let holder = fixture.file(b"body", "unrelated.txt");
    let missing: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        "needle missing tag".to_owned().to_blob().get_handle();
    fixture.publish(
        FILES,
        entity! { ExclusiveId::force_ref(&holder) @ file::tag: missing },
    );
    let report = fixture.query("needle", 10);
    assert_eq!(answered(&report.sources[0]).1, 1);
    assert_eq!(answered(&report.sources[1]).1, 1);
    let Outcome::Unavailable { message } = &report.sources[2].outcome else {
        panic!(
            "missing tag bytes must make Files unavailable: {:#?}",
            report.sources[2]
        );
    };
    assert!(
        !message.is_empty(),
        "Files must report its native failure: {:#?}",
        report.sources[2]
    );
    let files = crate::files::Files::with_storage(fixture.selected.clone());
    let error = files
        .search("needle")
        .expect_err("ordinary search must also fail for the missing tag");
    // read() tries exact-byte acquisition after the tag reader's MissingBlob,
    // which SharedLocal's local peer answers as missing at once. Assert the
    // actual native error, not one layer's assumed wording; neither path may
    // turn this failure into empty results.
    assert_eq!(
        message,
        &format!("{error:#}"),
        "grouped outcome: {:#?}",
        report.sources[2]
    );
    fixture.publish(
        FILES,
        entity! { ExclusiveId::force_ref(&holder) @
            file::tag: "needle missing tag".to_owned(),
        },
    );
    let restored = fixture.query("needle", 10);
    let (hits, count, _) = answered(&restored.sources[2]);
    assert_eq!(
        count, 1,
        "delivering the exact tag bytes restores the metadata match"
    );
    let Hit::Files(hit) = &hits[0] else {
        panic!("Files")
    };
    assert_eq!(hit.holder, format!("{holder:x}"));
    assert!(hit.tags.iter().any(|tag| tag == "needle missing tag"));
    assert!(files
        .search("needle")
        .unwrap()
        .contains("needle missing tag"));
}

#[test]
fn file_readings_keep_duplicate_content_holders_and_multiple_metadata() {
    let fixture = Fixture::new();
    let first = fixture.file(b"shared bytes", "needle-a.txt");
    let second = fixture.file(b"shared bytes", "needle-b.txt");
    fixture.publish(
        FILES,
        entity! { ExclusiveId::force_ref(&first) @
            file::name: "needle-alternate.txt".to_owned(),
            file::media_type*: crate::files::media_type_fragment("image/png").unwrap(),
        },
    );
    let report = fixture.query("needle", 10);
    let hits = answered(&report.sources[2]).0;
    assert_eq!(
        hits.len(),
        5,
        "two names x two media types, plus another holder"
    );
    let mut holders = BTreeSet::new();
    let mut contents = BTreeSet::new();
    for hit in hits {
        let Hit::Files(hit) = hit else {
            panic!("Files result")
        };
        holders.insert(hit.holder.clone());
        contents.insert(hit.content.clone());
        assert_eq!(
            hit.open,
            OpenTarget::Files {
                id: hit.content.clone()
            }
        );
    }
    assert_eq!(
        holders,
        BTreeSet::from([format!("{first:x}"), format!("{second:x}")])
    );
    assert_eq!(contents.len(), 1);
    let files = crate::files::Files::with_storage(fixture.selected.clone());
    assert_eq!(files.search("needle").unwrap().lines().count(), hits.len());
}

#[test]
fn knowledge_current_readings_deduplicate_witnesses_and_open_history_exactly() {
    let fixture = Fixture::new();
    let old = fixture.knowledge("needle old", "old body", &[]);
    let old_report = fixture.query("needle", 10);
    let Hit::Knowledge(old_hit) = &answered(&old_report.sources[0]).0[0] else {
        panic!("Knowledge")
    };
    let new = fixture.knowledge("needle current", "new body", &[old]);
    fixture.publish(
        KNOWLEDGE,
        entity! { ExclusiveId::force_ref(&new) @
            wiki::attrs::author: genid().id,
            wiki::attrs::title: "needle alternative".to_owned(),
        },
    );
    let report = fixture.query("needle", 1);
    let (hits, count, truncated) = answered(&report.sources[0]);
    assert_eq!((hits.len(), count, truncated), (1, 2, true));
    let full = fixture.query("needle", 10);
    for hit in answered(&full.sources[0]).0 {
        let Hit::Knowledge(hit) = hit else {
            panic!("Knowledge")
        };
        assert_eq!(hit.revision, format!("{new:x}"));
    }
    let OpenTarget::Knowledge { id, exact } = &old_hit.open else {
        panic!("exact Knowledge target")
    };
    assert!(*exact);
    let knowledge = crate::knowledge::Knowledge::with_storage(fixture.selected.clone());
    assert_eq!(
        knowledge.export(id, *exact).unwrap().bytes.as_ref(),
        b"old body"
    );
    assert!(knowledge.show(id, false).unwrap().contains("new body"));
    assert_eq!(
        knowledge
            .search("needle", false, false)
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn knowledge_context_is_collected_only_when_requested() {
    let fixture = Fixture::new();
    fixture.knowledge(
        "needle title",
        "needle first\nother line\n  needle second",
        &[],
    );
    let knowledge = crate::knowledge::Knowledge::with_storage(fixture.selected.clone());
    let without = knowledge.search_hits("needle", false, false).unwrap();
    let with = knowledge.search_hits("needle", true, false).unwrap();
    assert_eq!(without.hits.len(), with.hits.len());
    assert!(without.hits[0].matching_lines.is_none());
    assert_eq!(
        with.hits[0].matching_lines.as_deref(),
        Some(["needle first".to_owned(), "needle second".to_owned()].as_slice())
    );
    assert_eq!(
        knowledge
            .search("needle", false, false)
            .unwrap()
            .lines()
            .count(),
        1
    );
    let rendered = knowledge.search("needle", true, false).unwrap();
    assert!(rendered.contains("    needle first\n"));
    assert!(rendered.contains("    needle second\n"));
    assert!(!rendered.contains("other line"));
    let report = fixture.query("needle", 10);
    assert_eq!(answered(&report.sources[0]).1, 1);
    let Hit::Knowledge(hit) = &answered(&report.sources[0]).0[0] else {
        panic!("Knowledge")
    };
    assert!(hit.matching_lines.is_none());
    assert!(
        serde_json::to_value(hit)
            .unwrap()
            .get("matching_lines")
            .is_none(),
        "omitted context must not look like a search with no matching lines"
    );
}

#[test]
fn memory_keeps_the_scored_handle_and_alternative_readings() {
    let fixture = Fixture::new();
    let chunk = fixture.memory("needle cobalt");
    fixture.publish(
        MEMORY,
        entity! { ExclusiveId::force_ref(&chunk) @
            ctx::summary: "needle ochre".to_owned(),
        },
    );
    let report = fixture.query("needle", 10);
    let Hit::Memory(hit) = &answered(&report.sources[1]).0[0] else {
        panic!("Memory")
    };
    assert_eq!(hit.summary_handles.len(), 2);
    assert_eq!(hit.scored_summary, hit.summary_handles[0]);
    assert_eq!(hit.chunk, format!("{chunk:x}"));
    let alternate_only = if hit.summary.contains("cobalt") {
        "ochre"
    } else {
        "cobalt"
    };
    assert_eq!(answered(&fixture.query(alternate_only, 10).sources[1]).1, 0);
    let memory = crate::memory::Memory::with_storage(fixture.selected.clone());
    let rendered = capture(|out| memory.search("needle", out));
    assert!(rendered.contains(&hit.summary));
}

#[test]
fn source_limits_follow_deduplication_and_memory_ties_are_stable() {
    let fixture = Fixture::new();
    let mut ids = Vec::new();
    for _ in 0..3 {
        let id = genid();
        fixture.publish(
            MEMORY,
            entity! { &id @
                metadata::tag: crate::schemas::memory::KIND_CHUNK_ID,
                ctx::summary: "needle equal".to_owned(),
            },
        );
        ids.push(format!("{:x}", id.id));
    }
    ids.sort();
    let first = fixture.query("needle", 2);
    let second = fixture.query("needle", 2);
    assert_eq!(first.json().unwrap(), second.json().unwrap());
    let (hits, count, truncated) = answered(&first.sources[1]);
    assert_eq!((hits.len(), count, truncated), (2, 3, true));
    for (hit, id) in hits.iter().zip(ids) {
        let Hit::Memory(hit) = hit else {
            panic!("Memory")
        };
        assert_eq!(hit.chunk, id);
    }
}

#[test]
fn native_mcp_and_cli_share_the_report_and_catalog_registers_search() {
    let fixture = Fixture::new();
    fixture.knowledge("needle", "body", &[]);
    fixture.memory("needle memory");
    fixture.file(b"body", "needle.txt");
    let storage = fixture.pin();
    let workspace = format!("{:x}", storage.selected_workspace().unwrap().id);
    let report = Search::with_storage(storage.clone())
        .query(Options {
            query: "needle",
            limit_per_source: DEFAULT_LIMIT,
        })
        .unwrap();
    let adapter = super::mcp::Search::with_storage(storage.clone());
    let mcp = capture(|out| adapter.call("search", br#"{"query":"needle"}"#.to_vec().into(), out));
    let catalog = crate::mcp::catalog::Catalog::with_storage(
        crate::mcp::catalog::Config::new(fixture.directory.path().join("search.pile")),
        storage,
    );
    assert_eq!(
        catalog
            .tools()
            .filter(|(tool, _)| tool.name == "search")
            .count(),
        1
    );
    let schema: serde_json::Value = serde_json::from_str(adapter.tools()[0].input_schema).unwrap();
    assert_eq!(
        schema["properties"]["limit_per_source"]["default"],
        DEFAULT_LIMIT
    );
    // All frontends publish Report::json: compare that actual wire format.
    // to_value promotes an f32 directly to f64, unlike serialized f32 JSON.
    let native_json: serde_json::Value = serde_json::from_str(&report.json().unwrap()).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&mcp).unwrap(),
        native_json
    );
    fixture.owner.close().unwrap();
    let cli = super::cli::Cli::try_parse_from([
        "search".to_owned(),
        "--pile".to_owned(),
        fixture
            .directory
            .path()
            .join("search.pile")
            .display()
            .to_string(),
        "--key".to_owned(),
        fixture
            .directory
            .path()
            .join("search.key")
            .display()
            .to_string(),
        "--workspace".to_owned(),
        workspace,
        "query".to_owned(),
        "needle".to_owned(),
    ])
    .unwrap();
    let cli = capture(|out| super::cli::execute(cli, out));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&cli).unwrap(),
        native_json
    );
}

#[test]
fn invalid_queries_and_limits_fail_before_source_work() {
    let storage = Storage::new("/unused/search-test.pile".into(), None);
    let search = Search::with_storage(storage.clone());
    for options in [
        Options {
            query: " ",
            limit_per_source: 10,
        },
        Options {
            query: "q",
            limit_per_source: 0,
        },
    ] {
        assert!(search.query(options).is_err());
    }
    let adapter = super::mcp::Search::with_storage(storage);
    for args in [
        r#"{"query":" "}"#,
        r#"{"query":"q","limit_per_source":0}"#,
        r#"{"query":"q","unknown":true}"#,
    ] {
        let error = adapter
            .call(
                "search",
                args.as_bytes().to_vec().into(),
                &mut Out::new(&mut |_| panic!("invalid arguments cannot emit results")),
            )
            .unwrap_err();
        assert!(!error.to_string().is_empty());
    }
}

/// A Files foundation is stranded on another host: the cross-faculty search
/// keeps its contract (a source answers from a complete read or is
/// unavailable, naming why) and the other sources still answer, while the
/// faculty's own search answers over what is here and names the gap. The
/// owner has no first contact, so the foundation is reported unread at once.
#[test]
fn a_stranded_files_foundation_makes_only_files_unavailable_and_names_it() {
    let directory = tempfile::tempdir().unwrap();
    stranded_files_foundation(crate::storage::residual_fixture::storage(directory.path()));
}

/// The same over a resident-only owner, whose leech has no network at all.
#[test]
fn a_stranded_files_foundation_on_a_local_owner_is_named_too() {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("local.pile");
    let key = directory.path().join("local.key");
    std::fs::File::create(&pile).unwrap();
    crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
    stranded_files_foundation(Storage::shared_local(pile, Some(key)));
}

fn stranded_files_foundation(storage: Storage) {
    use crate::storage::residual_fixture::{strand_in, unrelated_fragment};
    let files = crate::files::Files::with_storage(storage.clone());
    files
        .add_bytes(
            anybytes::Bytes::from(b"body".to_vec()),
            "needle.txt",
            "text/plain",
            &[],
        )
        .unwrap();
    let away = strand_in(&storage, FILES, unrelated_fragment());
    let report = Search::with_storage(storage.clone())
        .query(Options {
            query: "needle",
            limit_per_source: 10,
        })
        .unwrap();
    answered(&report.sources[0]);
    answered(&report.sources[1]);
    let Outcome::Unavailable { message } = &report.sources[2].outcome else {
        panic!(
            "a partial Files read is unavailable: {:#?}",
            report.sources[2]
        );
    };
    assert!(message.contains(&away), "{message}");
    let json = report.json().unwrap();
    assert!(json.contains("\"status\": \"unavailable\""), "{json}");

    let found = files.search("needle").unwrap();
    assert!(found.contains("needle.txt"), "{found}");
    assert!(
        found.notes.iter().any(|note| note.contains(&away)),
        "{:?}",
        found.notes
    );
    storage.close().unwrap();
}

/// Mail answers the universal search by BM25 words over subjects and bodies,
/// so "march invoice" finds "Invoice for March", and its reading opens the
/// message with `mail_show`. Before `mail index` has covered what is held,
/// the source says so instead of answering empty, and the others answer.
#[test]
fn mail_answers_by_words_and_opens_the_message() {
    let fixture = Fixture::new();
    fixture.memory("march invoice memory");
    let wire = fixture.mail(1, "Invoice for March", "Please find it attached.");
    fixture.mail(2, "Weekly report", "Nothing new this week.");

    let report = fixture.query("march invoice", DEFAULT_LIMIT);
    assert_eq!(report.sources.len(), 6);
    let mail = &report.sources[3];
    assert_eq!(mail.role, "mail");
    assert!(
        matches!(&mail.outcome,
            Outcome::Unavailable { message } if message.contains("Mail search index")),
        "{:?}",
        mail.outcome
    );
    assert_eq!(answered(&report.sources[1]).1, 1);

    crate::mail::index::index(&fixture.selected).unwrap();
    let report = fixture.query("march invoice", DEFAULT_LIMIT);
    let mail = &report.sources[3];
    assert_eq!(mail.method, "bm25_word_subject_and_body_per_projection");
    assert_eq!(
        mail.collection,
        Some(hex::encode(fixture.routes[&MAIL].raw))
    );
    let (hits, total, truncated) = answered(mail);
    assert_eq!((total, truncated), (1, false));
    let Hit::Mail(hit) = &hits[0] else {
        panic!("not a Mail reading: {:?}", hits[0]);
    };
    assert_eq!(hit.message, format!("{wire:x}"));
    assert_eq!(hit.subject, "Invoice for March");
    assert_eq!(
        hit.open,
        OpenTarget::Mail {
            message: format!("{wire:x}")
        }
    );
    let json = report.json().unwrap();
    assert!(json.contains(r#""operation": "mail_show""#), "{json}");
    assert!(json.contains(r#""kind": "mail""#), "{json}");
}

/// Teams answers universal search by BM25 words over currently live Present
/// message bodies, excluding deleted messages and superseded pre-edit bodies.
#[test]
fn teams_answers_by_words_and_excludes_deleted_and_superseded_bodies() {
    use crate::teams::{
        coverage_fragment, observation_fragment, source_fragment, MessageObservationInput,
    };
    use triblespace::prelude::inlineencodings::NsTAIInterval;
    use triblespace::prelude::TryToInline;

    let fixture = Fixture::new();
    fixture.memory("quarterly invoice memory");

    let tenant = "tenant.example";
    let source = source_fragment(tenant).root().unwrap();
    let point = |secs: f64| -> Inline<NsTAIInterval> {
        let ep = hifitime::Epoch::from_unix_seconds(1_700_000_000.0 + secs);
        (ep, ep).try_to_inline().unwrap()
    };

    // Message 1: live, matches "quarterly invoice".
    let (mut frag1, obs1) = observation_fragment(
        tenant,
        source,
        MessageObservationInput {
            chat_id: "chat-finance".to_owned(),
            message_id: "msg-live".to_owned(),
            raw: std::collections::BTreeSet::from(["{\"id\":\"msg-live\"}".to_owned()]),
            author_user_id: None,
            author_name: Some("Alice".to_owned()),
            content: Some("Quarterly invoice ready for review".to_owned()),
            created_at: Some(point(1.0)),
            modified_at: point(1.0),
            deleted_at: None,
            etag: "e1".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    // Message 2: initially mentions "quarterly invoice", then edited to "weekly sync".
    let (frag2a, obs2a) = observation_fragment(
        tenant,
        source,
        MessageObservationInput {
            chat_id: "chat-finance".to_owned(),
            message_id: "msg-edited".to_owned(),
            raw: std::collections::BTreeSet::from(["{\"id\":\"msg-edited\"}".to_owned()]),
            author_user_id: None,
            author_name: Some("Bob".to_owned()),
            content: Some("Quarterly invoice draft superseded".to_owned()),
            created_at: Some(point(2.0)),
            modified_at: point(2.0),
            deleted_at: None,
            etag: "e2a".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    // Message 3: mentions "quarterly invoice", then deleted.
    let (frag3a, obs3a) = observation_fragment(
        tenant,
        source,
        MessageObservationInput {
            chat_id: "chat-finance".to_owned(),
            message_id: "msg-deleted".to_owned(),
            raw: std::collections::BTreeSet::from(["{\"id\":\"msg-deleted\"}".to_owned()]),
            author_user_id: None,
            author_name: Some("Carol".to_owned()),
            content: Some("Quarterly invoice mistake".to_owned()),
            created_at: Some(point(3.0)),
            modified_at: point(3.0),
            deleted_at: None,
            etag: "e3a".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    frag1 += frag2a;
    frag1 += frag3a;
    let receipt1 = coverage_fragment(
        source,
        1,
        [],
        "https://graph.example/delta-1",
        "https://graph.example/delta-1",
        "delta",
        [obs1, obs2a, obs3a],
    )
    .unwrap();
    let receipt1_id = receipt1.root().unwrap();
    frag1 += receipt1;
    fixture.publish(TEAMS, frag1);

    // Page 2: edit msg-edited and delete msg-deleted.
    let (mut frag2, obs2b) = observation_fragment(
        tenant,
        source,
        MessageObservationInput {
            chat_id: "chat-finance".to_owned(),
            message_id: "msg-edited".to_owned(),
            raw: std::collections::BTreeSet::from(["{\"id\":\"msg-edited\"}".to_owned()]),
            author_user_id: None,
            author_name: Some("Bob".to_owned()),
            content: Some("Weekly sync moved to Thursday".to_owned()),
            created_at: Some(point(2.0)),
            modified_at: point(10.0),
            deleted_at: None,
            etag: "e2b".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    let (frag3b, obs3b) = observation_fragment(
        tenant,
        source,
        MessageObservationInput {
            chat_id: "chat-finance".to_owned(),
            message_id: "msg-deleted".to_owned(),
            raw: std::collections::BTreeSet::from(["{\"id\":\"msg-deleted\"}".to_owned()]),
            author_user_id: None,
            author_name: Some("Carol".to_owned()),
            content: None,
            created_at: Some(point(3.0)),
            modified_at: point(11.0),
            deleted_at: Some(point(11.0)),
            etag: "e3b".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    frag2 += frag3b;
    frag2 += coverage_fragment(
        source,
        2,
        [receipt1_id],
        "https://graph.example/delta-2",
        "https://graph.example/delta-2",
        "delta",
        [obs2b, obs3b],
    )
    .unwrap();
    fixture.publish(TEAMS, frag2);

    // Before `teams index`, universal search reports Teams unavailable while Memory answers.
    let before = fixture.query("quarterly invoice", DEFAULT_LIMIT);
    assert_eq!(before.sources.len(), 6);
    let teams_before = &before.sources[4];
    assert_eq!(teams_before.role, "teams");
    assert!(
        matches!(&teams_before.outcome,
            Outcome::Unavailable { message } if message.contains("Teams search index")),
        "{:?}",
        teams_before.outcome
    );
    assert_eq!(answered(&before.sources[1]).1, 1);

    // Index Teams and re-query: ONLY live msg-live must match!
    let [word_docs, trigram_docs] = crate::teams::index::index(&fixture.selected).unwrap();
    assert!(word_docs >= 3 && trigram_docs >= 3);

    let after = fixture.query("quarterly invoice", DEFAULT_LIMIT);
    let teams_after = &after.sources[4];
    assert_eq!(teams_after.method, "bm25_word_message_content_live");
    assert_eq!(
        teams_after.collection,
        Some(hex::encode(fixture.routes[&TEAMS].raw))
    );
    let (hits, total, truncated) = answered(teams_after);
    assert_eq!((total, truncated), (1, false));
    let Hit::Teams(hit) = &hits[0] else {
        panic!("not a Teams reading: {:?}", hits[0]);
    };
    assert_eq!(hit.chat, "chat-finance");
    assert_eq!(hit.message, "msg-live");
    assert_eq!(hit.author, "Alice");
    assert_eq!(
        hit.open,
        OpenTarget::Teams {
            chat_id: "chat-finance".to_owned(),
            message_id: "msg-live".to_owned(),
        }
    );
    let json = after.json().unwrap();
    assert!(json.contains(r#""operation": "teams_read""#), "{json}");
    assert!(json.contains(r#""kind": "teams""#), "{json}");

    // Literal trigram search + short-query fallback + edit visibility.
    let teams_ops = crate::teams::Teams::with_storage(fixture.selected.clone());
    let lit = teams_ops.search("thursday", true, 10).unwrap();
    assert!(lit.notes.is_empty(), "{:?}", lit.notes);
    assert_eq!(lit.value.len(), 1);
    assert_eq!(lit.value[0].message, "msg-edited");
    assert!(lit.value[0].score.is_none());

    // Short 2-char literal (no trigram) falls back cleanly and still excludes deleted/superseded.
    let short_lit = teams_ops.search("to", true, 10).unwrap();
    assert!(short_lit.notes.is_empty(), "{:?}", short_lit.notes);
    assert_eq!(short_lit.value.len(), 1);
    assert_eq!(short_lit.value[0].message, "msg-edited");
}

#[test]
fn discord_answers_by_words_and_excludes_superseded_edits_and_presence() {
    use crate::schemas::archive::archive;
    use crate::schemas::discord::discord as schema;
    use triblespace::prelude::inlineencodings::NsTAIInterval;
    use triblespace::prelude::TryToInline;

    let fixture = Fixture::new();
    fixture.memory("quarterly invoice reminder in memory");

    let point = |secs: f64| -> Inline<NsTAIInterval> {
        let ep = hifitime::Epoch::from_unix_seconds(1_700_000_000.0 + secs);
        (ep, ep).try_to_inline().unwrap()
    };
    let channel_a = "100000000000000010";
    let channel_b = "100000000000000020";
    let user_a = "100000000000000001";
    let user_b = "100000000000000002";

    let build_msg = |ch: &str,
                     msg: &str,
                     user: &str,
                     name: &str,
                     body: &str,
                     created: f64,
                     edited: Option<f64>| {
        let mut f = crate::discord::message_anchor_fragment(msg).unwrap();
        let anchor = f.root().unwrap();
        let ch_f = crate::discord::channel_fragment(ch).unwrap();
        let ch_id = ch_f.root().unwrap();
        f += ch_f;
        let u_f = crate::discord::user_fragment(user).unwrap();
        let u_id = u_f.root().unwrap();
        f += u_f;
        f += entity! { _ @
            metadata::tag: schema::kind_user_profile,
            schema::user: u_id,
            archive::author_name: name.to_owned(),
        };
        f += entity! { _ @
            metadata::tag: archive::kind_message,
            schema::message: anchor,
            schema::channel: ch_id,
            archive::author: u_id,
            archive::content: body.to_owned(),
            metadata::created_at: point(created),
            archive::edited_at?: edited.map(point),
        };
        f
    };

    // Message 1: live message matching "quarterly invoice" in channel_a.
    let mut frag = build_msg(
        channel_a,
        "200000000000000001",
        user_a,
        "Alice",
        "Quarterly invoice approved for December",
        1.0,
        None,
    );
    // Message 2: originally mentions "quarterly invoice", then edited to unrelated text.
    frag += build_msg(
        channel_a,
        "200000000000000002",
        user_b,
        "Bob",
        "Quarterly invoice draft superseded",
        2.0,
        None,
    );
    frag += build_msg(
        channel_a,
        "200000000000000002",
        user_b,
        "Bob",
        "Weekly sync moved to Thursday",
        2.0,
        Some(10.0),
    );
    // Message 3: voice utterance transcript in channel_b (no Discord snowflake).
    frag += crate::discord::utterance_fragment(
        channel_b,
        user_a,
        point(3.0),
        "Quarterly invoice spoken transcript",
        None,
        None,
    )
    .unwrap();
    // Message 4: voice presence notice (empty content, must never surface).
    frag += crate::discord::presence_fragment(
        channel_b,
        user_b,
        Some("Bob"),
        crate::discord::Presence::Joined,
        point(4.0),
    )
    .unwrap();
    fixture.publish(DISCORD, frag);

    // Before `discord index`, universal search reports Discord unavailable while Memory answers.
    let before = fixture.query("quarterly invoice", DEFAULT_LIMIT);
    assert_eq!(before.sources.len(), 6);
    let discord_before = &before.sources[5];
    assert_eq!(discord_before.role, "discord");
    assert!(
        matches!(&discord_before.outcome,
            Outcome::Unavailable { message } if message.contains("Discord search index")),
        "{:?}",
        discord_before.outcome
    );
    assert_eq!(answered(&before.sources[1]).1, 1);

    // Index Discord and re-query: live text message + voice utterance match; superseded pre-edit does not!
    let [word_docs, trigram_docs] = crate::discord::index::index(&fixture.selected).unwrap();
    assert!(word_docs >= 4 && trigram_docs >= 4);

    let after = fixture.query("quarterly invoice", DEFAULT_LIMIT);
    let discord_after = &after.sources[5];
    assert_eq!(discord_after.method, "bm25_word_message_content_live");
    assert_eq!(
        discord_after.collection,
        Some(hex::encode(fixture.routes[&DISCORD].raw))
    );
    let (hits, total, truncated) = answered(discord_after);
    assert_eq!((total, truncated), (2, false));
    let mut channels_seen: BTreeSet<&str> = BTreeSet::new();
    let mut saw_snowflake = false;
    let mut saw_utterance = false;
    for h in hits {
        let Hit::Discord(hit) = h else {
            panic!("not a Discord reading: {h:?}");
        };
        assert!(!hit.content.contains("superseded"), "{hit:?}");
        channels_seen.insert(hit.channel.as_str());
        if hit.message == "200000000000000001" {
            saw_snowflake = true;
            assert_eq!(hit.author, "Alice");
            assert_eq!(
                hit.open,
                OpenTarget::Discord {
                    channel_id: channel_a.to_owned(),
                    message_id: "200000000000000001".to_owned(),
                }
            );
        } else {
            saw_utterance = true;
            assert_eq!(hit.channel, channel_b);
            assert_eq!(hit.message.len(), 32);
        }
    }
    assert!(saw_snowflake && saw_utterance);
    assert_eq!(channels_seen, BTreeSet::from([channel_a, channel_b]));
    let json = after.json().unwrap();
    assert!(json.contains(r#""operation": "discord_read""#), "{json}");
    assert!(json.contains(r#""kind": "discord""#), "{json}");

    // Channel filter restricts ranked hits to one channel.
    let discord_ops = crate::discord::Discord::with_storage(fixture.selected.clone());
    let ch_only = discord_ops
        .search(Some(channel_a), "quarterly invoice", false, 10)
        .unwrap();
    assert!(ch_only.notes.is_empty(), "{:?}", ch_only.notes);
    assert_eq!(ch_only.value.len(), 1);
    assert_eq!(ch_only.value[0].message, "200000000000000001");

    // Literal trigram search + short 2-char literal fallback (excludes superseded & presence).
    let lit = discord_ops.search(None, "thursday", true, 10).unwrap();
    assert!(lit.notes.is_empty(), "{:?}", lit.notes);
    assert_eq!(lit.value.len(), 1);
    assert_eq!(lit.value[0].message, "200000000000000002");
    assert!(lit.value[0].score.is_none());

    let short_lit = discord_ops.search(None, "to", true, 10).unwrap();
    assert!(short_lit.notes.is_empty(), "{:?}", short_lit.notes);
    assert_eq!(short_lit.value.len(), 1);
    assert_eq!(short_lit.value[0].message, "200000000000000002");
}

#[test]
fn knowledge_bm25_ranks_titles_and_multiword_queries_before_and_after_indexing() {
    let fixture = Fixture::new();
    // Superseded revision mentioning avalanche must never surface.
    let old_avalanche = fixture.knowledge(
        "Avalanche old draft",
        "Superseded draft about avalanche rules.",
        &[],
    );
    let current_unrelated = fixture.knowledge(
        "Retired topic",
        "Now completely about carpentry and wood.",
        &[old_avalanche],
    );
    // Body-only passing mention of avalanche.
    let passing = fixture.knowledge(
        "Peak Experiences",
        "One passing mention of avalanche inside a long essay about flow and awe.",
        &[],
    );
    // Title-only match for avalanche (with non-adjacent words "pile" ... "open" ... "replay" and "Pile::open" in body).
    let avalanche = fixture.knowledge(
        "Avalanche: our positive rules language",
        "Compiles upward rules cleanly.\nSee Pile::open and record replay notes.",
        &[],
    );
    let _ = current_unrelated;

    let knowledge = crate::knowledge::Knowledge::with_storage(fixture.selected.clone());

    let check_all = |label: &str| {
        // 1. Single word ranks title hit above body-only passing mention and excludes superseded.
        let hits = knowledge
            .search_hits("avalanche", false, false)
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 2, "{label}: {hits:?}");
        assert_eq!(
            hits[0].revision,
            format!("{avalanche:x}"),
            "{label}: title match must rank #1"
        );
        assert_eq!(
            hits[1].revision,
            format!("{passing:x}"),
            "{label}: passing mention #2"
        );
        assert!(
            hits[0].score.unwrap() > hits[1].score.unwrap(),
            "{label}: {hits:?}"
        );

        // 2. Non-adjacent multi-word query matches cleanly and collects token-matching context lines.
        let multi = knowledge
            .search_hits("pile open replay", true, false)
            .unwrap()
            .hits;
        assert_eq!(multi.len(), 1, "{label}: {multi:?}");
        assert_eq!(multi[0].revision, format!("{avalanche:x}"), "{label}");
        assert_eq!(
            multi[0].matching_lines.as_deref(),
            Some(["See Pile::open and record replay notes.".to_owned()].as_slice()),
            "{label}"
        );

        // 3. Literal substring matches exact punctuation ("Pile::open") and short 2-char ("to" -> none, "aw" -> passing).
        let lit = knowledge
            .search_hits_with("Pile::open", false, false, true)
            .unwrap()
            .hits;
        assert_eq!(lit.len(), 1, "{label}: {lit:?}");
        assert_eq!(lit[0].revision, format!("{avalanche:x}"), "{label}");
        assert!(lit[0].score.is_none(), "{label}");

        let short_lit = knowledge
            .search_hits_with("aw", false, false, true)
            .unwrap()
            .hits;
        assert_eq!(short_lit.len(), 1, "{label}: {short_lit:?}");
        assert_eq!(short_lit[0].revision, format!("{passing:x}"), "{label}");
    };

    // Works before `knowledge index` (ephemeral BM25 / scan over current frontier).
    check_all("unindexed");

    // Register & maintain the 4 attached BM25/trigram covers, then verify identical results.
    let [tw, bw, tt, bt] = knowledge.index().unwrap();
    assert!(
        tw >= 4 && bw >= 4 && tt >= 4 && bt >= 4,
        "{tw} {bw} {tt} {bt}"
    );
    check_all("indexed");

    // Universal search reports the new method label and ranks the title hit #1.
    let report = fixture.query("avalanche", DEFAULT_LIMIT);
    assert_eq!(report.sources[0].method, "bm25_word_title_and_body_current");
    let (hits, total, _) = answered(&report.sources[0]);
    assert_eq!(total, 2);
    let Hit::Knowledge(first) = &hits[0] else {
        panic!("not Knowledge: {:?}", hits[0]);
    };
    assert_eq!(first.revision, format!("{avalanche:x}"));
}

#[test]
fn memory_bm25_uses_attached_word_and_trigram_covers_after_indexing() {
    let fixture = Fixture::new();
    let target = fixture.memory("Sol: traced Pile::open across 12 million records cleanly.");
    let other = fixture.memory("Sol: quiet morning reading Rilke by the window.");
    let _ = other;

    let memory = crate::memory::Memory::with_storage(fixture.selected.clone());

    let check_all = |label: &str| {
        let hits = memory.search_hits("pile records").unwrap().hits;
        assert_eq!(hits.len(), 1, "{label}: {hits:?}");
        assert_eq!(hits[0].chunk, format!("{target:x}"), "{label}");
        assert!(hits[0].score > 0.0, "{label}");

        let lit = capture(|out| memory.search_with("Pile::open", true, out));
        assert!(lit.contains(&format!("{target:x}")), "{label}: {lit}");
        assert!(!lit.contains(&format!("{other:x}")), "{label}: {lit}");

        // Short 2-char literal (no trigram) falls back cleanly.
        let short_lit = capture(|out| memory.search_with("12", true, out));
        assert!(
            short_lit.contains(&format!("{target:x}")),
            "{label}: {short_lit}"
        );
        assert!(
            !short_lit.contains(&format!("{other:x}")),
            "{label}: {short_lit}"
        );
    };

    // Works before `memory index` (ephemeral BM25 / scan).
    check_all("unindexed");

    // Register & maintain the 2 attached covers, then verify identical results via covers.
    let [word_docs, trigram_docs] = memory.index().unwrap();
    assert!(
        word_docs >= 2 && trigram_docs >= 2,
        "{word_docs} {trigram_docs}"
    );
    check_all("indexed");

    // Universal search agrees cleanly.
    let report = fixture.query("pile records", DEFAULT_LIMIT);
    let (hits, total, _) = answered(&report.sources[1]);
    assert_eq!(total, 1);
    let Hit::Memory(first) = &hits[0] else {
        panic!("not Memory: {:?}", hits[0]);
    };
    assert_eq!(first.chunk, format!("{target:x}"));
}
