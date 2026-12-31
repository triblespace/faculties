//! Portable, locally authorized onboarding seed.
//!
//! The seed is declarative program data, not a pile image. Import authors one
//! Knowledge revision DAG and one event set under the recipient's existing
//! durable signer. No builder signature, branch pin, repository commit, or
//! private key crosses that boundary.

pub mod mcp;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use anyhow::{bail, Context, Result};
use hifitime::Epoch;
use triblespace::core::collection::CollectionRecordFingerprint;
use triblespace::core::id::Id;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::{Fragment, TribleSet};
use triblespace::macros::id_hex;
use triblespace::prelude::TryToInline;

use crate::knowledge::{self, RevisionDraft};
use crate::{goals, knowledge as knowledge_model};

const GENERATION_DOMAIN: &[u8] = b"faculties.portable-bootstrap.v2";
const ROOT_TITLE: &str = "Portable bootstrap entry anchor";

struct KnowledgeSeed {
    anchor: Id,
    title: &'static str,
    content: &'static str,
    tags: &'static [&'static str],
}

const KNOWLEDGE_SEED: &[KnowledgeSeed] = &[
    KnowledgeSeed {
        anchor: id_hex!("25E8F009E33207755109F19F7A68DFF5"),
        title: "How Faculties Work",
        content: include_str!("../bootstrap/01_how_faculties_work.typ"),
        tags: &["bootstrap", "onboarding", "faculties"],
    },
    KnowledgeSeed {
        anchor: id_hex!("82129C70B693F7E2D781D78AC5EFBB86"),
        title: "Knowledge Fragment Style Guide",
        content: include_str!("../bootstrap/02_knowledge_style_guide.typ"),
        tags: &["bootstrap", "onboarding", "wiki"],
    },
    KnowledgeSeed {
        anchor: id_hex!("7CDD48C272FF344628FE74F4C07783E4"),
        title: "Goals Workflow",
        content: include_str!("../bootstrap/03_goals_workflow.typ"),
        tags: &["bootstrap", "onboarding", "compass"],
    },
    KnowledgeSeed {
        anchor: id_hex!("2F5741D57169961CF928AFF9A6039CB3"),
        title: "Memory and Continuity: Carrying Your Thread Across Chats",
        content: include_str!("../bootstrap/04_memory_and_continuity.typ"),
        tags: &["bootstrap", "onboarding", "memory", "continuity"],
    },
    KnowledgeSeed {
        anchor: id_hex!("996E648886CCCB61D1AFD48296B0A0CB"),
        title: "Work As Its Own Ledger",
        content: include_str!("../bootstrap/05_work_as_its_own_ledger.typ"),
        tags: &["bootstrap", "onboarding", "design", "principle"],
    },
    KnowledgeSeed {
        anchor: id_hex!("F4AFF48FFF04F313552F5B32244F9873"),
        title: "Tool Selection: Faculties First",
        content: include_str!("../bootstrap/06_tool_selection.typ"),
        tags: &["bootstrap", "onboarding", "tools", "reference"],
    },
    KnowledgeSeed {
        anchor: id_hex!("44D63D174814371C7468A3E604ED2303"),
        title: "Getting Started: Your First Hour",
        content: include_str!("../bootstrap/07_getting_started.typ"),
        tags: &["bootstrap", "onboarding", "start-here"],
    },
    KnowledgeSeed {
        anchor: id_hex!("B08448855DE9CCE7610D68DAC2555003"),
        title: "Files Faculty: Archiving and Citing Artefacts",
        content: include_str!("../bootstrap/08_files_faculty.typ"),
        tags: &["bootstrap", "onboarding", "files"],
    },
    KnowledgeSeed {
        anchor: id_hex!("67477D2173928FD91EF20173EABFEAE4"),
        title: "Teams: Microsoft Graph Archive and Bridge",
        content: include_str!("../bootstrap/09_teams_faculty.typ"),
        tags: &["bootstrap", "onboarding", "teams", "auth"],
    },
    KnowledgeSeed {
        anchor: id_hex!("65C6965CB3D11052E87804527734A697"),
        title: "Local Messages: Agent-to-Agent Direct Messaging",
        content: include_str!("../bootstrap/10_local_messages_faculty.typ"),
        tags: &["bootstrap", "onboarding", "local-messages", "coordination"],
    },
    KnowledgeSeed {
        anchor: id_hex!("FF27B500D93E1D545B7465438A0146E1"),
        title: "Orient: The Situation-Snapshot Faculty",
        content: include_str!("../bootstrap/11_orient_faculty.typ"),
        tags: &["bootstrap", "onboarding", "orient", "coordination"],
    },
    KnowledgeSeed {
        anchor: id_hex!("E7E3F672A66B39E0B5B3C0EAF212B1DA"),
        title: "Relations: People and Handle Mappings",
        content: include_str!("../bootstrap/12_relations_faculty.typ"),
        tags: &["bootstrap", "onboarding", "relations", "people"],
    },
    KnowledgeSeed {
        anchor: id_hex!("ABE651F605C823085D861F296D9F9907"),
        title: "Web: Search and Fetch Through Provider APIs",
        content: include_str!("../bootstrap/13_web_faculty.typ"),
        tags: &["bootstrap", "onboarding", "web", "research"],
    },
    KnowledgeSeed {
        anchor: id_hex!("999D2565F2E3AF57FA5CFE2ED507D450"),
        title: "Recipe: Research Workflow",
        content: include_str!("../bootstrap/14_research_workflow.typ"),
        tags: &["bootstrap", "onboarding", "recipe", "research"],
    },
    KnowledgeSeed {
        anchor: id_hex!("45E1B9BEF3AD9836536AB7BCE367DEB0"),
        title: "Recipe: Multi-Agent Coordination",
        content: include_str!("../bootstrap/15_coordination_workflow.typ"),
        tags: &["bootstrap", "onboarding", "recipe", "coordination"],
    },
    KnowledgeSeed {
        anchor: id_hex!("5C86DF3DCD5994DE2967483FCA7170AC"),
        title: "Harness Hooks: Mechanical Agent Sync (Watcher, Poll, Enforcement)",
        content: include_str!("../bootstrap/22_harness_hooks.typ"),
        tags: &["bootstrap", "onboarding", "hooks", "coordination"],
    },
    KnowledgeSeed {
        anchor: id_hex!("D06247B9D9183721E47A2940806E5D7F"),
        title: "Recipe: Share a Collection Between Agents",
        content: include_str!("../bootstrap/16_auth_setup_workflow.typ"),
        tags: &["bootstrap", "onboarding", "recipe", "auth"],
    },
    KnowledgeSeed {
        anchor: id_hex!("4E19893B36BF37D471BB9EA968EDAC20"),
        title: "Substrate 1/4: What Is a Trible",
        content: include_str!("../bootstrap/17_substrate_tribles.typ"),
        tags: &["bootstrap", "onboarding", "substrate", "concepts"],
    },
    KnowledgeSeed {
        anchor: id_hex!("5232EA531FEDFCB17BF15E88C3D52A36"),
        title: "Substrate 2/4: The Pile",
        content: include_str!("../bootstrap/18_substrate_pile.typ"),
        tags: &["bootstrap", "onboarding", "substrate", "concepts"],
    },
    KnowledgeSeed {
        anchor: id_hex!("5CC10E2B0263008B261CF8A1EF30BD8C"),
        title: "Substrate 3/4: Monotonic Merge",
        content: include_str!("../bootstrap/19_substrate_merge.typ"),
        tags: &["bootstrap", "onboarding", "substrate", "concepts"],
    },
    KnowledgeSeed {
        anchor: id_hex!("6E5F38BDFD589CD0359BF668D1AF9841"),
        title: "Substrate 4/4: The Architecture — Zero Sync Code",
        content: include_str!("../bootstrap/20_substrate_architecture.typ"),
        tags: &[
            "bootstrap",
            "onboarding",
            "substrate",
            "concepts",
            "architecture",
        ],
    },
    KnowledgeSeed {
        anchor: id_hex!("864C45BED65311B27B1CAFE268B6ED2D"),
        title: "Authoring a Faculty",
        content: include_str!("../bootstrap/21_authoring_a_faculty.typ"),
        tags: &["bootstrap", "onboarding", "faculties", "authoring"],
    },
];

struct GoalsSeed {
    created_nanosecond: u32,
    title: &'static str,
    tags: &'static [&'static str],
    note: &'static str,
}

/// The status every seed goal starts in: an ordinary first event of its
/// status DAG, observing nothing. It is part of the manifest, so
/// [`generation`] hashes it.
const SEED_STATUS: &str = "curious";

// Fixed occurrence times make the declarative records exactly replayable.
// Goal and note ids are derived from these immutable fields by their normal
// constructors; bootstrap has no separate identity manifest to keep in sync.
const GOALS_SEED: &[GoalsSeed] = &[
    GoalsSeed {
        created_nanosecond: 81_074_000,
        title: "Read the start-here wiki fragment",
        tags: &["bootstrap", "onboarding"],
        note: "Run `knowledge list --tag bootstrap` to find the 'Getting Started: Your First Hour' fragment, then `knowledge show <id>` to read it. This is your orientation tour.",
    },
    GoalsSeed {
        created_nanosecond: 93_142_000,
        title: "Mint your first id with `trible genid`",
        tags: &["bootstrap", "faculties"],
        note: "Stable IDs in TribleSpace are minted, never guessed. Run `trible genid` and copy the 32-char hex output. Try minting 3 in a row — they should all be different.",
    },
    GoalsSeed {
        created_nanosecond: 104_858_000,
        title: "Create your first wiki fragment",
        tags: &["bootstrap", "wiki"],
        note: "Pick something you've learned today. Write a 5-10 line typst body to /tmp/myfrag.typ, then `knowledge create \"My first fragment\" @/tmp/myfrag.typ --tag personal`. Verify with `knowledge show <id>`.",
    },
    GoalsSeed {
        created_nanosecond: 115_536_000,
        title: "Archive a file with `files add`",
        tags: &["bootstrap", "files"],
        note: "Pick any local file (not a binary in a git repo). Run `files add <path>`. The output `files:<hash>` is a content-addressed reference you can cite from knowledge fragments. Confirm the hash is stable: re-run on the same file, same hash.",
    },
    GoalsSeed {
        created_nanosecond: 126_687_000,
        title: "Run `wiki lint` and `wiki check`",
        tags: &["bootstrap", "wiki", "hygiene"],
        note: "lint applies markdown→typst transforms and rebuilds the links_to index. check reports orphan fragments, broken links, truncated ids. Run both. Note any warnings — they're knowledge's self-diagnostic surface.",
    },
    GoalsSeed {
        created_nanosecond: 137_024_000,
        title: "Scaffold a trivial faculty",
        tags: &["bootstrap", "faculties", "authoring"],
        note: "Mint an id with `trible genid`, add `faculties/src/bin/echofact.rs`: a clap Cli with `#[arg(long, env = \"PILE\")] pile`, that opens the pile and prints one fact (e.g. the id you minted). Build the native cohort following the workspace build-placement rules and activate it with `faculties/scripts/install-release-cohort`, then run `echofact`. You've added a verb. See the 'Authoring a Faculty' fragment for the full skeleton.",
    },
    GoalsSeed {
        created_nanosecond: 148_025_000,
        title: "Mark this goal done and write an outcome note",
        tags: &["bootstrap", "compass"],
        note: "When you finish working through the bootstrap goals, move this one to achieved with `goals move <id> achieved` and add a final note recording what stuck and what you'd improve. The outcome note IS the audit trail.",
    },
];

/// The complete locally authored onboarding seed before collection publication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortableSeed {
    pub knowledge: Fragment,
    pub goals: Fragment,
    pub knowledge_roots: Vec<Id>,
}

/// Result of authorizing one logical seed under the recipient's key.
#[derive(Clone, Debug)]
pub struct ImportReport {
    pub generation: [u8; 32],
    pub knowledge_commit: crate::storage::Commit,
    pub goals_commit: crate::storage::Commit,
}

fn commit_fingerprint(commit: crate::storage::Commit) -> CollectionRecordFingerprint {
    use triblespace::core::collection::CollectionRecord;
    match commit {
        crate::storage::Commit::Legacy(record) => CollectionRecord::Commit(record).fingerprint(),
        crate::storage::Commit::Keyed(record) => record.fingerprint(),
    }
}

pub(crate) fn render_import(report: &ImportReport, out: &mut crate::out::Out<'_>) -> Result<()> {
    out.line(format!(
        "bootstrap generation {}",
        hex::encode(report.generation)
    ))?;
    out.line(format!(
        "knowledge COMMIT record fingerprint {}",
        commit_fingerprint(report.knowledge_commit)
    ))?;
    out.line(format!(
        "goals COMMIT record fingerprint {}",
        commit_fingerprint(report.goals_commit)
    ))
}

fn seed_time(nanosecond: u32) -> goals::IntervalValue {
    let epoch = Epoch::from_gregorian_tai(2026, 7, 23, 22, 54, 44, nanosecond);
    (epoch, epoch)
        .try_to_inline()
        .expect("fixed bootstrap timestamps are representable")
}

fn knowledge_time(nanosecond: u32) -> knowledge_model::IntervalValue {
    seed_time(200_000_000 + nanosecond)
}

fn root_record(author: Id, anchor: Id) -> Result<(Fragment, Id)> {
    knowledge::revision_record(RevisionDraft {
        title: ROOT_TITLE.to_owned(),
        content: format!(
            "This revision anchors portable bootstrap entry {anchor:x}. Follow the entry to its current frontier."
        ),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::new(),
        author,
        authored_at: knowledge_time(0),
    })
}

fn tag_set(out: &mut Fragment, labels: &[&str]) -> Result<BTreeSet<Id>> {
    let mut tags = BTreeSet::new();
    for label in labels {
        let (record, id, _) = knowledge::tag_record(label)?;
        *out += record;
        tags.insert(id);
    }
    Ok(tags)
}

fn normalize_source(content: &str, roots: &BTreeMap<Id, Id>) -> String {
    let knowledge_links =
        regex::Regex::new(r"\[([^\]]+)\]\((?:wiki|knowledge):([0-9A-Fa-f]{32})\)")
            .expect("static Knowledge markdown-link expression");
    let web_links =
        regex::Regex::new(r"\[([^\]]+)\]\((https?://[^)]+)\)").expect("static URL expression");
    let bold = regex::Regex::new(r"\*\*([^*]+)\*\*").expect("static bold expression");

    let mut output = String::with_capacity(content.len());
    let mut fenced = false;
    for line in content.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        let line = if fenced {
            line.to_owned()
        } else {
            let line = if let Some(rest) = line.strip_prefix("### ") {
                format!("=== {rest}")
            } else if let Some(rest) = line.strip_prefix("## ") {
                format!("== {rest}")
            } else if let Some(rest) = line.strip_prefix("# ") {
                format!("= {rest}")
            } else {
                line.to_owned()
            };
            let line = bold.replace_all(&line, "*$1*").to_string();
            let line = knowledge_links
                .replace_all(&line, |captures: &regex::Captures<'_>| {
                    let alias = Id::from_hex(&captures[2]).expect("expression matched a full id");
                    let root = roots
                        .get(&alias)
                        .expect("every source-level Knowledge alias is declared");
                    format!("#link(\"knowledge:entry:{root:x}\")[{}]", &captures[1])
                })
                .to_string();
            let line = web_links
                .replace_all(&line, "#link(\"$2\")[$1]")
                .to_string();
            if matches!(line.trim(), "---" | "***" | "___") {
                String::new()
            } else {
                line
            }
        };
        output.push_str(&line);
        output.push('\n');
    }
    if !content.ends_with('\n') {
        output.pop();
    }
    output
}

/// The seed's Knowledge fragment, advancing only its own source strand over
/// `current`, the collection's facts as they are and a reader for their texts.
///
/// The strand is recognized by query at its point of use: revisions in the
/// root's entry whose identity author is this key and which carry this key's
/// fixed source authorship. A revision read several ways is a source revision
/// when any reading is, and replays exactly when any reading matches the seed.
fn knowledge_fragment<P: TriblePattern, R: BlobStoreGet>(
    author_key: crate::storage::Author,
    current: Option<(&P, &R)>,
) -> Result<(Fragment, Vec<Id>)> {
    let (mut out, author) = knowledge_model::node_author_record(author_key);

    let mut roots = BTreeMap::new();
    let mut root_ids = Vec::with_capacity(KNOWLEDGE_SEED.len());
    for spec in KNOWLEDGE_SEED {
        let (record, root) = root_record(author, spec.anchor)?;
        out += record;
        roots.insert(spec.anchor, root);
        root_ids.push(root);
    }

    for (index, spec) in KNOWLEDGE_SEED.iter().enumerate() {
        let tags = tag_set(&mut out, spec.tags)?;
        let content = normalize_source(spec.content, &roots);
        // One fixed provenance coordinate marks generated successors. It is
        // deliberately independent of manifest ordering and mutable payload.
        let source_time = knowledge_time(1);
        let predecessors = match current.and_then(|(facts, reader)| {
            knowledge_model::entry_members(facts, root_ids[index])
                .map(|members| (facts, reader, members))
        }) {
            Some((facts, reader, members)) => {
                let is_source = |revision: &knowledge_model::RevisionRecord| {
                    revision.author == Some(author)
                        && revision.authorships.iter().any(|authorship| {
                            authorship.author == Some(author)
                                && authorship.authored_at == Some(source_time)
                        })
                };
                let sources: BTreeMap<Id, Vec<knowledge_model::RevisionRecord>> = members
                    .iter()
                    .map(|id| (*id, knowledge_model::revision_records(facts, *id)))
                    .filter(|(_, readings)| readings.iter().any(is_source))
                    .collect();

                let referenced: BTreeSet<Id> = sources
                    .values()
                    .flatten()
                    .flat_map(|revision| revision.supersedes.iter().copied())
                    .filter(|id| sources.contains_key(id))
                    .collect();
                let source_heads: BTreeSet<Id> = sources
                    .keys()
                    .copied()
                    .filter(|id| !referenced.contains(id))
                    .collect();

                // Replay an exact revision only when it is already the sole
                // maximal source revision. It may sit below recipient-only
                // successors; those are an independent lane. Reverting A -> B
                // -> A or reconciling source forks instead mints a successor
                // over every current source head.
                let mut exact_source_head = None;
                if let [head] = source_heads.iter().collect::<Vec<_>>().as_slice() {
                    for reading in &sources[*head] {
                        if reading.tags == tags
                            && knowledge_model::read_text(reader, reading.title)? == spec.title
                            && knowledge_model::read_text(reader, reading.content)? == content
                        {
                            exact_source_head = Some(reading.supersedes.clone());
                            break;
                        }
                    }
                }
                if let Some(supersedes) = exact_source_head {
                    supersedes
                } else if source_heads.is_empty() {
                    BTreeSet::from([root_ids[index]])
                } else {
                    // Advance only the recognizable bootstrap source strand.
                    // Recipient edits remain independent visible frontier forks.
                    source_heads
                }
            }
            None => BTreeSet::from([root_ids[index]]),
        };
        let (record, _) = knowledge::revision_record(RevisionDraft {
            title: spec.title.to_owned(),
            content,
            tags,
            predecessors,
            author,
            authored_at: source_time,
        })?;
        out += record;
    }
    Ok((out, root_ids))
}

fn goals_fragment() -> Result<Fragment> {
    let mut out = goals::kind_catalog_fragment();
    for spec in GOALS_SEED {
        let at = seed_time(spec.created_nanosecond);
        let (goal_record, goal) = goals::goal_fragment(
            spec.title,
            spec.tags.iter().map(|tag| (*tag).to_owned()).collect(),
            None,
            at,
        )?;
        out += goal_record;
        // An ordinary first status event. Replaying this generation
        // re-commits the same event, so a goal moved on since keeps its one
        // head. A pile seeded by a generation from before the status DAG
        // holds that generation's own `todo` event instead, with a different
        // identity; there this event is a second head beside whatever the
        // goal reached, and the recipient's next ordinary move joins them.
        out += goals::status_fragment(goal, SEED_STATUS, &[], None, at)?;
        let (note_record, _) = goals::note_fragment(
            goal,
            spec.note,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            at,
        )?;
        out += note_record;
    }
    Ok(out)
}

/// Build the exact self-contained logical seed for one recipient author.
pub fn build(key: &ed25519_dalek::VerifyingKey) -> Result<PortableSeed> {
    let (knowledge, knowledge_roots) = knowledge_fragment(
        crate::storage::Author::Legacy(*key),
        None::<(&TribleSet, &PileSnapshot)>,
    )?;
    Ok(PortableSeed {
        knowledge,
        goals: goals_fragment()?,
        knowledge_roots,
    })
}

/// Content identity of the declarative manifest, independent of recipient key.
pub fn generation() -> [u8; 32] {
    generation_with(SEED_STATUS)
}

fn generation_with(seed_status: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(GENERATION_DOMAIN);
    for spec in KNOWLEDGE_SEED {
        hasher.update(spec.anchor.as_ref());
        hasher.update(spec.title.as_bytes());
        hasher.update(spec.content.as_bytes());
        for tag in spec.tags {
            hasher.update(tag.as_bytes());
            hasher.update(&[0]);
        }
    }
    for spec in GOALS_SEED {
        hasher.update(&spec.created_nanosecond.to_be_bytes());
        hasher.update(spec.title.as_bytes());
        hasher.update(spec.note.as_bytes());
        hasher.update(seed_status.as_bytes());
        hasher.update(&[0]);
        for tag in spec.tags {
            hasher.update(tag.as_bytes());
            hasher.update(&[0]);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Import one locally authored Knowledge root and one locally authored Goals root.
///
/// The pile and durable key must already exist. Both fragments are constructed
/// completely before publication. Replaying with the same key yields the same
/// two exact signed COMMIT records.
pub fn import(pile_path: &Path, key_path: Option<&Path>) -> Result<ImportReport> {
    import_with_storage(&crate::storage::Storage::new(
        pile_path.to_owned(),
        key_path.map(Path::to_owned),
    ))
}

/// Import using the caller's explicit store owner, without reopening a shared pile.
pub fn import_with_storage(storage: &crate::storage::Storage) -> Result<ImportReport> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        if storage.collection_routes().is_some() {
            // This import reconciles existing facts before publishing. Check
            // both rights before maintaining views or committing either root.
            for scope in [
                crate::schemas::wiki::DEFAULT_SCOPE_ID,
                crate::schemas::compass::DEFAULT_SCOPE_ID,
            ] {
                storage.open_collection_read_as(writer.store(), scope, &node, runtime)?;
            }
        }
        let knowledge_source = storage.open_collection_write_as(
            writer.store(),
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        let goals_source = storage.open_collection_write_as(
            writer.store(),
            crate::schemas::compass::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        writer.preflight_write(knowledge_source, runtime)?;
        writer.preflight_write(goals_source, runtime)?;
        let latest = knowledge_model::latest_for_source(writer.store(), knowledge_source)?;
        runtime
            .block_on(writer.ensure_downstream_with(knowledge_source, latest))
            .context("ensure Knowledge before bootstrap import")?;

        // Read every admitted foundation through one fixed snapshot, even if
        // its payload has not arrived locally. The facts are read as they
        // are: only the seed's own lineage is queried, and only the seed's own
        // texts are required to be readable.
        let read_all =
            |source: triblespace::core::collection::Collection<
                triblespace::prelude::blobencodings::SimpleArchive,
            >,
             reader: &crate::storage::AcquiringReader<crate::storage::FacultySnapshot>|
             -> Result<triblespace::core::trible::TribleSet> {
                let mut facts = triblespace::core::trible::TribleSet::new();
                for handle in source.admitted(reader)?.members() {
                    facts += reader.get::<triblespace::core::trible::TribleSet, _>(handle)?;
                }
                Ok(facts)
            };
        let before =
            crate::storage::AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let knowledge_before = read_all(knowledge_source, &before)?;
        let (knowledge, knowledge_roots) =
            knowledge_fragment(writer.author(), Some((&knowledge_before, &before)))?;
        let seed = PortableSeed {
            knowledge,
            goals: goals_fragment()?,
            knowledge_roots,
        };
        let expected_knowledge = seed.knowledge.facts().clone();
        let expected_goals = seed.goals.facts().clone();
        let knowledge_commit = writer.commit(knowledge_source, seed.knowledge)?;
        runtime
            .block_on(writer.ensure_downstream_with(knowledge_source, latest))
            .context("Bootstrap Knowledge was committed, but ensuring its views failed")?;
        let goals_commit = writer
            .commit(goals_source, seed.goals)
            .context("Knowledge bootstrap facts were committed, but Goals publication failed")?;
        runtime
            .block_on(writer.ensure_downstream_report(goals_source))
            .map(drop)
            .context("Bootstrap Goals were committed, but ensuring its views failed")?;

        let after =
            crate::storage::AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let knowledge_after = read_all(knowledge_source, &after)?;
        // The seed's own texts must be readable; whatever else the collection
        // holds is read open-world by its readers, never checked here.
        knowledge_model::require_text_payloads(&after, &expected_knowledge)?;
        if !expected_knowledge.difference(&knowledge_after).is_empty() {
            bail!("Knowledge collection omitted portable bootstrap facts after publication");
        }
        let goals_after = read_all(goals_source, &after)?;
        // The seed's own texts must be readable; whatever else the collection
        // holds is read open-world by its readers, never checked here.
        goals::require_text_payloads(&after, &expected_goals)?;
        if !expected_goals.difference(&goals_after).is_empty() {
            bail!("Goals collection omitted portable bootstrap facts after publication");
        }
        Ok(ImportReport {
            generation: generation(),
            knowledge_commit,
            goals_commit,
        })
    })
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use triblespace::core::collection::CollectionStoreExt;

    use crate::storage::discovered_records;
    use triblespace::prelude::SnapshotSource;

    use super::*;
    use crate::storage::{initialize_signer, load_signer, open_pile_strict, open_pile_strict_as};

    struct Imported {
        _directory: tempfile::TempDir,
        pile: std::path::PathBuf,
        key: std::path::PathBuf,
        report: ImportReport,
    }

    fn imported(name: &str) -> Imported {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join(format!("{name}.pile"));
        let key = directory.path().join(format!("{name}.key"));
        File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let report = import(&pile, Some(&key)).unwrap();
        Imported {
            _directory: directory,
            pile,
            key,
            report,
        }
    }

    fn views(
        imported: &Imported,
    ) -> (
        triblespace::prelude::TribleSet,
        triblespace::prelude::TribleSet,
    ) {
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict_as(&imported.pile, signer.verifying_key()).unwrap();
        let (knowledge, _) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let (goals, _) = goals::materialize_collection(&mut pile, &signer).unwrap();
        pile.close().unwrap();
        (knowledge, goals)
    }

    /// The entry containing `root` in `facts`, under their own latest index.
    fn entry_of(facts: &triblespace::prelude::TribleSet, root: Id) -> knowledge_model::EntryRecord {
        knowledge_model::entry(facts, &knowledge_model::latest_index_for_tests(facts), root)
            .unwrap()
    }

    /// The one reading of a revision these fixtures hold.
    fn record_of(
        facts: &triblespace::prelude::TribleSet,
        id: Id,
    ) -> knowledge_model::RevisionRecord {
        let mut records = knowledge_model::revision_records(facts, id);
        assert_eq!(records.len(), 1);
        records.remove(0)
    }

    #[test]
    fn declared_seed_shape_is_complete_without_alias_entities() {
        let signer = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let seed = build(&signer.verifying_key()).unwrap();
        let latest = knowledge_model::latest_index_for_tests(seed.knowledge.facts());
        assert_eq!(
            knowledge_model::entries(seed.knowledge.facts(), &latest).len(),
            22
        );
        assert_eq!(
            knowledge_model::revision_ids(seed.knowledge.facts()).len(),
            44
        );
        assert_eq!(seed.knowledge_roots.len(), 22);
        assert!(KNOWLEDGE_SEED.iter().any(|spec| {
            spec.anchor == id_hex!("2F5741D57169961CF928AFF9A6039CB3")
                && spec.title == "Memory and Continuity: Carrying Your Thread Across Chats"
        }));
        assert_eq!(goals::goal_ids(seed.goals.facts()).len(), 7);
        assert_eq!(goals::note_ids(seed.goals.facts()).len(), 7);
        assert_eq!(seed.goals, build(&signer.verifying_key()).unwrap().goals);
    }

    #[test]
    fn imported_seed_reaches_the_fact_and_status_projections_a_reader_prepares() {
        use triblespace::core::collection::CollectionSnapshotExt;
        use triblespace::core::trible::TribleSet;
        let imported = imported("eager-projections");
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let seed = build(&signer.verifying_key()).unwrap();
        let mut pile = open_pile_strict_as(&imported.pile, signer.verifying_key()).unwrap();
        for (scope, expected) in [
            (
                crate::schemas::wiki::DEFAULT_SCOPE_ID,
                seed.knowledge.facts(),
            ),
            (
                crate::schemas::compass::DEFAULT_SCOPE_ID,
                seed.goals.facts(),
            ),
        ] {
            let source =
                crate::collection_names::open_configured(&mut pile, scope, signer.verifying_key())
                    .unwrap();
            let succinct = pile.attach(source, simple_to_succinct()).unwrap();
            let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
            let view = pollster::block_on(async {
                drop(pile.maintain_attached(succinct, &signer).await.unwrap());
                pile.maintain_attached(rank9, &signer).await
            })
            .unwrap()
            .attached(rank9)
            .unwrap()
            .view::<crate::storage::FactArchive>()
            .unwrap();
            let actual: TribleSet = view.iter().collect();
            assert!(expected.difference(&actual).is_empty());
        }
        pile.close().unwrap();
    }

    /// One seed goal as a generation before the status DAG seeded it,
    /// finished later and linked by the legacy migration. Importing this
    /// generation adds its `curious` event as a second head; replay is exact
    /// before and after an ordinary move joins both.
    #[test]
    fn reimport_after_the_status_dag_leaves_heads_a_move_joins() {
        use crate::schemas::compass::{board, KIND_STATUS_ID};
        use triblespace::core::metadata;
        use triblespace::macros::{find, pattern};
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("pre-dag.pile");
        let key = directory.path().join("pre-dag.key");
        File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let faculty = goals::Goals::with_storage(storage.clone());
        let head = |goal: Id| {
            let mut heads = faculty.reading(&format!("{goal:x}")).unwrap().heads;
            heads.sort();
            heads
        };

        let spec = &GOALS_SEED[0];
        let at = seed_time(spec.created_nanosecond);
        let tags = spec.tags.iter().map(|tag| (*tag).to_owned()).collect();
        let (mut old, goal) = goals::goal_fragment(spec.title, tags, None, at).unwrap();
        let todo = goals::legacy_status_fragment(goal, "todo", None, at).unwrap();
        let later = crate::clock::point_now().unwrap();
        let done = goals::legacy_status_fragment(goal, "done", None, later).unwrap();
        let (todo_id, done_id) = (todo.root().unwrap(), done.root().unwrap());
        old += todo;
        old += done;
        storage
            .with_store(|pile, signer, _runtime| {
                goals::commit_collection(pile, signer, old)?;
                Ok(())
            })
            .unwrap();
        // A raw commit only commits; an ordinary Goals write after it
        // attaches the frontier, as on a maintained owner.
        faculty
            .note(
                &format!("{goal:x}"),
                "finished before the DAG",
                Default::default(),
            )
            .unwrap();
        assert_eq!(faculty.link_legacy_status().unwrap().written, 1);
        assert_eq!(head(goal), [(done_id, "done".to_owned())]);

        let first = import(&pile, Some(&key)).unwrap();
        let heads = head(goal);
        let seeded = heads.iter().find(|(id, _)| *id != done_id).unwrap().clone();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(heads.contains(&(done_id, "done".to_owned())));
        assert_eq!(seeded.1, "curious");
        // The other seed goals start fresh at one curious head.
        let seed = build(&load_signer(&pile, Some(&key)).unwrap().verifying_key()).unwrap();
        for other in goals::goal_ids(seed.goals.facts()) {
            if other != goal {
                let words: Vec<String> = head(other).into_iter().map(|(_, w)| w).collect();
                assert_eq!(words, ["curious"]);
            }
        }

        let replay = |expected: &[(Id, String)]| {
            let bytes = std::fs::metadata(&pile).unwrap().len();
            let again = import(&pile, Some(&key)).unwrap();
            assert_eq!(again.knowledge_commit, first.knowledge_commit);
            assert_eq!(again.goals_commit, first.goals_commit);
            assert_eq!(std::fs::metadata(&pile).unwrap().len(), bytes);
            assert_eq!(head(goal), expected);
        };
        replay(&heads);
        let joined = faculty
            .move_goal(&format!("{goal:x}"), "achieved", None)
            .unwrap()
            .event;
        let merged = [(joined, "achieved".to_owned())];
        assert_eq!(head(goal), merged);
        replay(&merged);
        assert_eq!(faculty.link_legacy_status().unwrap().written, 0);

        // Every status event of the goal, and every edge between them: the
        // migration's link, the seed observing nothing, the move both heads.
        let signer = load_signer(&pile, Some(&key)).unwrap();
        let mut opened = open_pile_strict_as(&pile, signer.verifying_key()).unwrap();
        let (facts, _) = goals::materialize_collection(&mut opened, &signer).unwrap();
        opened.close().unwrap();
        let events: BTreeSet<Id> = find!(
            event: Id,
            pattern!(&facts, [{ ?event @ metadata::tag: &KIND_STATUS_ID, board::status_of: &goal }])
        )
        .collect();
        assert_eq!(events, BTreeSet::from([todo_id, done_id, seeded.0, joined]));
        let edges: BTreeSet<(Id, Id)> = find!(
            (event: Id, seen: Id),
            pattern!(&facts, [{ ?event @
                metadata::tag: &KIND_STATUS_ID,
                board::status_of: &goal,
                metadata::supersedes: ?seen,
            }])
        )
        .collect();
        assert_eq!(
            edges,
            BTreeSet::from([(done_id, todo_id), (joined, done_id), (joined, seeded.0)])
        );
    }

    /// A status-only change to the seed is a different generation.
    #[test]
    fn generation_covers_the_seed_status() {
        assert_eq!(generation(), generation_with(SEED_STATUS));
        assert_ne!(generation_with("curious"), generation_with("todo"));
    }

    #[test]
    fn independent_keys_author_equivalent_but_distinct_wikis() {
        let left = imported("left");
        let right = imported("right");
        assert_eq!(left.report.generation, right.report.generation);
        assert_ne!(left.report.knowledge_commit, right.report.knowledge_commit);
        assert_ne!(left.report.goals_commit, right.report.goals_commit);

        let (left_knowledge, left_goals) = views(&left);
        let (right_knowledge, right_goals) = views(&right);
        assert_ne!(
            left_knowledge, right_knowledge,
            "Knowledge authorship is part of identity"
        );
        assert_eq!(left_goals, right_goals);

        let titles = |facts: &triblespace::prelude::TribleSet| -> BTreeSet<_> {
            knowledge_model::entries(facts, &knowledge_model::latest_index_for_tests(facts))
                .into_iter()
                .flat_map(|entry| entry.frontier)
                .map(|revision| revision.title)
                .collect()
        };
        assert_eq!(titles(&left_knowledge), titles(&right_knowledge));
    }

    #[test]
    fn import_is_collection_only_and_idempotent() {
        let imported = imported("native");
        let first = imported.report.clone();
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let collection = crate::collection_names::open(
            &mut pile,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let store_snapshot = pile.snapshot().unwrap();
        let cover_before = collection.admitted(&store_snapshot).unwrap();
        pile.close().unwrap();
        let bytes_before = std::fs::metadata(&imported.pile).unwrap().len();
        let second = import(&imported.pile, Some(&imported.key)).unwrap();
        let bytes_after = std::fs::metadata(&imported.pile).unwrap().len();
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let collection = crate::collection_names::open(
            &mut pile,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let store_snapshot = pile.snapshot().unwrap();
        let cover_after = collection.admitted(&store_snapshot).unwrap();
        pile.close().unwrap();
        assert_eq!(first.generation, second.generation);
        assert_eq!(first.knowledge_commit, second.knowledge_commit);
        assert_eq!(first.goals_commit, second.goals_commit);
        assert_eq!(
            bytes_before, bytes_after,
            "exact replay must not grow the pile"
        );
        assert_eq!(
            cover_before, cover_after,
            "maintaining the Knowledge index must not advance source authority"
        );

        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let store_snapshot = pile.snapshot().unwrap();
        let records = discovered_records(&store_snapshot).unwrap();
        assert_eq!(records.commits().len(), 2);
        pile.close().unwrap();
    }

    #[test]
    fn changed_generation_advances_only_source_strand_and_preserves_local_edit() {
        let directory = tempfile::tempdir().unwrap();
        let pile_path = directory.path().join("upgrade.pile");
        let key_path = directory.path().join("upgrade.key");
        File::create(&pile_path).unwrap();
        let signer = initialize_signer(&pile_path, Some(&key_path)).unwrap();
        let (mut staged, author) = knowledge_model::author_record(&signer.verifying_key());
        let tags = tag_set(&mut staged, KNOWLEDGE_SEED[0].tags).unwrap();

        let (root_fragment, root) = root_record(author, KNOWLEDGE_SEED[0].anchor).unwrap();
        staged += root_fragment;
        let (prior_source, prior_source_id) = knowledge::revision_record(RevisionDraft {
            title: KNOWLEDGE_SEED[0].title.to_owned(),
            content: "A simulated earlier bootstrap generation.".to_owned(),
            tags: tags.clone(),
            predecessors: BTreeSet::from([root]),
            author,
            // The fixed odd timestamp identifies this as source-lane output.
            authored_at: knowledge_time(1),
        })
        .unwrap();
        staged += prior_source;
        let (local_edit, local_edit_id) = knowledge::revision_record(RevisionDraft {
            title: "Recipient's local onboarding edit".to_owned(),
            content: "This recipient-authored edit must remain visible.".to_owned(),
            tags: tags.clone(),
            predecessors: BTreeSet::from([prior_source_id]),
            author,
            authored_at: knowledge_time(999),
        })
        .unwrap();
        staged += local_edit;

        let mut pile = open_pile_strict(&pile_path).unwrap();
        knowledge_model::commit_collection(&mut pile, &signer, staged).unwrap();
        pile.close().unwrap();

        let built = build(&signer.verifying_key()).unwrap();
        assert_eq!(built.knowledge_roots[0], root);
        let roots = BTreeMap::from_iter(
            KNOWLEDGE_SEED
                .iter()
                .zip(built.knowledge_roots)
                .map(|(seed, root)| (seed.anchor, root)),
        );
        let desired_content = normalize_source(KNOWLEDGE_SEED[0].content, &roots);
        let (_, bundled_source_id) = knowledge::revision_record(RevisionDraft {
            title: KNOWLEDGE_SEED[0].title.to_owned(),
            content: desired_content.clone(),
            tags,
            predecessors: BTreeSet::from([prior_source_id]),
            author,
            authored_at: knowledge_time(1),
        })
        .unwrap();

        let upgraded = import(&pile_path, Some(&key_path)).unwrap();
        let bytes_after_upgrade = std::fs::metadata(&pile_path).unwrap().len();
        let replay = import(&pile_path, Some(&key_path)).unwrap();
        assert_eq!(upgraded.knowledge_commit, replay.knowledge_commit);
        assert_eq!(upgraded.goals_commit, replay.goals_commit);
        assert_eq!(
            bytes_after_upgrade,
            std::fs::metadata(&pile_path).unwrap().len()
        );

        let signer = load_signer(&pile_path, Some(&key_path)).unwrap();
        let mut pile = open_pile_strict(&pile_path).unwrap();
        let (after, reader) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let entry = entry_of(&after, root);
        let frontier: BTreeSet<_> = entry.frontier.iter().map(|revision| revision.id).collect();
        assert_eq!(frontier, BTreeSet::from([local_edit_id, bundled_source_id]));
        let bundled = record_of(&after, bundled_source_id);
        assert_eq!(bundled.supersedes, BTreeSet::from([prior_source_id]));
        assert_eq!(
            knowledge_model::read_text(&reader, bundled.content).unwrap(),
            desired_content
        );
        pile.close().unwrap();
    }

    #[test]
    fn source_revert_mints_successor_over_current_source_head() {
        let imported = imported("source-revert");
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let (before, _) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let root = build(&signer.verifying_key()).unwrap().knowledge_roots[0];
        let source_a = entry_of(&before, root).frontier[0].clone();
        let (_, author) = knowledge_model::author_record(&signer.verifying_key());

        let (source_b, source_b_id) = knowledge::revision_record(RevisionDraft {
            title: KNOWLEDGE_SEED[0].title.to_owned(),
            content: "A simulated intervening bootstrap generation B.".to_owned(),
            tags: source_a.tags.clone(),
            predecessors: BTreeSet::from([source_a.id]),
            author,
            authored_at: knowledge_time(1),
        })
        .unwrap();
        knowledge_model::commit_collection(&mut pile, &signer, source_b).unwrap();
        pile.close().unwrap();

        import(&imported.pile, Some(&imported.key)).unwrap();
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let (after, reader) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let entry = entry_of(&after, root);
        assert_eq!(entry.frontier.len(), 1);
        let reverted_a = &entry.frontier[0];
        assert_ne!(reverted_a.id, source_a.id);
        assert_eq!(reverted_a.supersedes, BTreeSet::from([source_b_id]));
        assert_eq!(
            knowledge_model::read_text(&reader, reverted_a.content).unwrap(),
            knowledge_model::read_text(&reader, source_a.content).unwrap()
        );
        pile.close().unwrap();
    }

    #[test]
    fn desired_historical_payload_reconciles_all_source_forks() {
        let imported = imported("source-forks");
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let (before, _) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let root = build(&signer.verifying_key()).unwrap().knowledge_roots[0];
        let source_a = entry_of(&before, root).frontier[0].clone();
        let (_, author) = knowledge_model::author_record(&signer.verifying_key());
        let mut forks = Fragment::empty();
        let mut fork_ids = BTreeSet::new();
        for label in ["B", "C"] {
            let (fork, id) = knowledge::revision_record(RevisionDraft {
                title: KNOWLEDGE_SEED[0].title.to_owned(),
                content: format!("Simulated forked bootstrap generation {label}."),
                tags: source_a.tags.clone(),
                predecessors: BTreeSet::from([source_a.id]),
                author,
                authored_at: knowledge_time(1),
            })
            .unwrap();
            forks += fork;
            fork_ids.insert(id);
        }
        knowledge_model::commit_collection(&mut pile, &signer, forks).unwrap();
        pile.close().unwrap();

        import(&imported.pile, Some(&imported.key)).unwrap();
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let (after, reader) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let entry = entry_of(&after, root);
        assert_eq!(entry.frontier.len(), 1);
        let reconciled = &entry.frontier[0];
        assert_eq!(reconciled.supersedes, fork_ids);
        assert_eq!(
            knowledge_model::read_text(&reader, reconciled.content).unwrap(),
            knowledge_model::read_text(&reader, source_a.content).unwrap()
        );
        pile.close().unwrap();
    }

    #[test]
    fn stable_anchor_keeps_title_and_tag_changes_in_the_same_entry() {
        let directory = tempfile::tempdir().unwrap();
        let pile_path = directory.path().join("shape-change.pile");
        let key_path = directory.path().join("shape-change.key");
        File::create(&pile_path).unwrap();
        let signer = initialize_signer(&pile_path, Some(&key_path)).unwrap();
        let (mut staged, author) = knowledge_model::author_record(&signer.verifying_key());
        let (root_fragment, root) = root_record(author, KNOWLEDGE_SEED[0].anchor).unwrap();
        staged += root_fragment;
        let old_tags = tag_set(&mut staged, &["bootstrap", "obsolete-tag"]).unwrap();
        let (old_source, old_source_id) = knowledge::revision_record(RevisionDraft {
            title: "An earlier bootstrap title".to_owned(),
            content: "An earlier bootstrap body.".to_owned(),
            tags: old_tags,
            predecessors: BTreeSet::from([root]),
            author,
            authored_at: knowledge_time(1),
        })
        .unwrap();
        staged += old_source;
        let mut pile = open_pile_strict(&pile_path).unwrap();
        knowledge_model::commit_collection(&mut pile, &signer, staged).unwrap();
        pile.close().unwrap();

        let built = build(&signer.verifying_key()).unwrap();
        assert_eq!(built.knowledge_roots[0], root);
        import(&pile_path, Some(&key_path)).unwrap();

        let signer = load_signer(&pile_path, Some(&key_path)).unwrap();
        let mut pile = open_pile_strict(&pile_path).unwrap();
        let (after, reader) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let latest = knowledge_model::latest_index_for_tests(&after);
        assert_eq!(
            knowledge_model::entries(&after, &latest).len(),
            KNOWLEDGE_SEED.len()
        );
        let entry = entry_of(&after, root);
        assert_eq!(entry.frontier.len(), 1);
        assert_eq!(
            entry.frontier[0].supersedes,
            BTreeSet::from([old_source_id])
        );
        assert_eq!(
            knowledge_model::read_text(&reader, entry.frontier[0].title).unwrap(),
            KNOWLEDGE_SEED[0].title
        );
        assert_ne!(
            entry.frontier[0].tags,
            record_of(&after, old_source_id).tags
        );
        pile.close().unwrap();
    }

    #[test]
    fn payload_equal_successor_with_other_authorship_replays_exact_identity() {
        let imported = imported("equal-successor");
        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let (before, reader) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let root = build(&signer.verifying_key()).unwrap().knowledge_roots[0];
        let head = entry_of(&before, root).frontier[0].clone();
        let title = knowledge_model::read_text(&reader, head.title).unwrap();
        let content = knowledge_model::read_text(&reader, head.content).unwrap();
        drop(reader);

        let (_, author) = knowledge_model::author_record(&signer.verifying_key());
        let (same_payload, successor) = knowledge::revision_record(RevisionDraft {
            title,
            content,
            tags: head.tags,
            predecessors: BTreeSet::from([head.id]),
            author,
            // Authorship time is occurrence provenance, not revision identity.
            authored_at: knowledge_time(999),
        })
        .unwrap();
        knowledge_model::commit_collection(&mut pile, &signer, same_payload).unwrap();
        pile.close().unwrap();

        let first = import(&imported.pile, Some(&imported.key)).unwrap();
        let bytes = std::fs::metadata(&imported.pile).unwrap().len();
        let second = import(&imported.pile, Some(&imported.key)).unwrap();
        assert_eq!(first.knowledge_commit, second.knowledge_commit);
        assert_eq!(bytes, std::fs::metadata(&imported.pile).unwrap().len());

        let signer = load_signer(&imported.pile, Some(&imported.key)).unwrap();
        let mut pile = open_pile_strict(&imported.pile).unwrap();
        let (after, _) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        let entry = entry_of(&after, root);
        assert_eq!(
            entry
                .frontier
                .iter()
                .map(|revision| revision.id)
                .collect::<Vec<_>>(),
            vec![successor]
        );
        pile.close().unwrap();
    }

    /// Import adds the seed beside whatever the Goals collection already
    /// holds. A goal there with two titles, or one whose title text is not
    /// resident here, is an ordinary open-world fact, not a reason to refuse.
    #[test]
    fn import_beside_an_open_world_goals_collection_does_not_refuse() {
        use crate::schemas::compass::{board, KIND_GOAL_ID};
        use triblespace::core::metadata;
        use triblespace::macros::entity;
        use triblespace::prelude::*;

        let directory = tempfile::tempdir().unwrap();
        let pile_path = directory.path().join("open-compass.pile");
        let key = directory.path().join("open-compass.key");
        File::create(&pile_path).unwrap();
        initialize_signer(&pile_path, Some(&key)).unwrap();
        let signer = load_signer(&pile_path, Some(&key)).unwrap();
        let mut pile = open_pile_strict_as(&pile_path, signer.verifying_key()).unwrap();
        let goal = genid().id;
        let at = crate::clock::point(hifitime::Epoch::from_unix_seconds(1.0)).unwrap();
        let mut fragment = Fragment::empty();
        let alpha = fragment.put::<blobencodings::UTF8String, _>("alpha".to_owned());
        let beta = fragment.put::<blobencodings::UTF8String, _>("beta".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: alpha,
            metadata::created_at: at,
        };
        fragment += entity! { ExclusiveId::force_ref(&goal) @ board::title: beta };
        let elsewhere = genid().id;
        let mut absent = Fragment::empty();
        let title = absent.put::<blobencodings::UTF8String, _>("held elsewhere".to_owned());
        absent += entity! { ExclusiveId::force_ref(&elsewhere) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: at,
        };
        absent.blobs_mut().keep([]);
        fragment += absent;
        goals::commit_collection(&mut pile, &signer, fragment).unwrap();
        pile.close().unwrap();

        import(&pile_path, Some(&key)).unwrap();
    }

    /// Import adds the seed beside whatever the Knowledge collection already
    /// holds: a revision with two titles, a supersedes cycle, a revision whose
    /// predecessor is absent, an unnamed tag, a tag name that is not
    /// normalized, and a revision whose texts are not resident here. None of
    /// those is the seed's, and none is a reason to refuse it.
    #[test]
    fn import_beside_an_open_world_knowledge_collection_does_not_refuse() {
        use crate::schemas::wiki::{attrs, KIND_VERSION_ID};
        use triblespace::core::metadata;
        use triblespace::macros::entity;
        use triblespace::prelude::*;

        let directory = tempfile::tempdir().unwrap();
        let pile_path = directory.path().join("open-wiki.pile");
        let key = directory.path().join("open-wiki.key");
        File::create(&pile_path).unwrap();
        let signer = initialize_signer(&pile_path, Some(&key)).unwrap();
        let (mut fragment, author) = knowledge_model::author_record(&signer.verifying_key());

        let mut unnamed = RevisionDraft {
            title: "two titles".to_owned(),
            content: "body".to_owned(),
            tags: BTreeSet::from([genid().id]),
            predecessors: BTreeSet::from([genid().id]),
            author,
            authored_at: knowledge_time(7),
        };
        let (record, doubled) = knowledge::revision_record(unnamed.clone()).unwrap();
        fragment += record;
        let other: knowledge::IntervalValue = knowledge_time(8);
        let title = fragment.put::<blobencodings::UTF8String, _>("another title".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&doubled) @ attrs::title: title };

        let mixed = fragment.put::<blobencodings::UTF8String, _>(" Mixed ".to_owned());
        let named = entity! { metadata::name: mixed };
        unnamed.tags = BTreeSet::from([named.root().unwrap()]);
        unnamed.title = "mixed tag".to_owned();
        unnamed.authored_at = other;
        fragment += named;
        fragment += knowledge::revision_record(unnamed.clone()).unwrap().0;

        let (first, second) = (genid().id, genid().id);
        for (id, predecessor) in [(first, second), (second, first)] {
            let title = fragment.put::<blobencodings::UTF8String, _>("cycle".to_owned());
            fragment += entity! { ExclusiveId::force_ref(&id) @
                metadata::tag: &KIND_VERSION_ID,
                attrs::title: title,
                attrs::content: title,
                metadata::supersedes: predecessor,
            };
        }

        unnamed.title = "held elsewhere".to_owned();
        unnamed.tags = BTreeSet::new();
        let (mut absent, _) = knowledge::revision_record(unnamed).unwrap();
        absent.blobs_mut().keep([]);
        fragment += absent;

        let mut pile = open_pile_strict_as(&pile_path, signer.verifying_key()).unwrap();
        knowledge_model::commit_collection(&mut pile, &signer, fragment).unwrap();
        pile.close().unwrap();

        import(&pile_path, Some(&key)).unwrap();
        let replay = import(&pile_path, Some(&key)).unwrap();
        let fresh = build(&signer.verifying_key()).unwrap();
        let mut pile = open_pile_strict_as(&pile_path, signer.verifying_key()).unwrap();
        let (knowledge, _) = knowledge_model::materialize_collection(&mut pile, &signer).unwrap();
        pile.close().unwrap();
        assert!(fresh.knowledge.facts().difference(&knowledge).is_empty());
        assert_eq!(
            import(&pile_path, Some(&key)).unwrap().knowledge_commit,
            replay.knowledge_commit
        );
    }

    #[test]
    fn typed_bootstrap_imports_replays_and_reopens_without_legacy_key() -> Result<()> {
        use crate::goals::operations::Goals;
        use crate::knowledge::operations::Knowledge;
        use crate::out::{Out, Part};
        use crate::storage::{Author, Storage};
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bootstrap.pile");
        File::create(&path)?;
        let key = dir.path().join("self.key");
        let other = dir.path().join("other.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        signing_key_file::init_typed(&other, SCHEME_ML_DSA_44)?;

        let wiki_scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
        let goals_scope = crate::schemas::compass::DEFAULT_SCOPE_ID;
        let bootstrap = Storage::shared_local(path.clone(), Some(key.clone()));
        let (wiki_root, goals_root) = bootstrap.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let wiki = bootstrap
                .open_collection_write_as(writer.store(), wiki_scope, &node, runtime)?
                .handle();
            let goals = bootstrap
                .open_collection_write_as(writer.store(), goals_scope, &node, runtime)?
                .handle();
            Ok((wiki, goals))
        })?;
        let routes = [(wiki_scope, wiki_root), (goals_scope, goals_root)];
        let storage = bootstrap.with_collections(routes.into());

        let first = import_with_storage(&storage)?;
        let second = import_with_storage(&storage)?;
        assert_eq!(
            first.knowledge_commit.data(),
            second.knowledge_commit.data()
        );
        assert_eq!(first.goals_commit.data(), second.goals_commit.data());

        let mut rendered = String::new();
        render_import(
            &first,
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    rendered.push_str(&text);
                }
                Ok(())
            }),
        )?;
        assert!(rendered.contains("knowledge COMMIT record fingerprint"));
        assert!(rendered.contains("goals COMMIT record fingerprint"));
        storage.close()?;

        // Missing explicit Goals route refuses cleanly without mutating Knowledge.
        let missing_goals = Storage::new(path.clone(), Some(key.clone()))
            .with_collections([(wiki_scope, wiki_root)].into());
        assert!(import_with_storage(&missing_goals).is_err());

        // Unauthorized ML-DSA-44 key refuses cleanly.
        let denied = Storage::new(path.clone(), Some(other)).with_collections(routes.into());
        assert!(import_with_storage(&denied).is_err());

        // Reopen with only the ML-DSA-44 key and read back via Knowledge and Goals.
        let reopened = Storage::shared_local(path, Some(key)).with_collections(routes.into());
        let knowledge = Knowledge::with_storage(reopened.clone());
        let entries = knowledge.list(&crate::knowledge::operations::ListOptions {
            tags: vec!["bootstrap".to_owned()],
            ..Default::default()
        })?;
        assert!(entries.notes.is_empty(), "{:?}", entries.notes);
        for spec in KNOWLEDGE_SEED {
            assert!(
                entries.value.contains(spec.title),
                "missing bootstrap knowledge title {:?}",
                spec.title
            );
        }
        let health =
            crate::knowledge::health::KnowledgeHealth::with_storage(reopened.clone()).health()?;
        assert!(health.notes.is_empty(), "{:?}", health.notes);
        assert_eq!(health.value.entries, KNOWLEDGE_SEED.len());
        assert_eq!(health.value.links.missing, 0);

        let goals_api = Goals::with_storage(reopened.clone());
        let listed_goals = goals_api.list(crate::goals::operations::ListOptions {
            all: true,
            ..Default::default()
        })?;
        for spec in GOALS_SEED {
            assert!(
                listed_goals.contains(spec.title),
                "missing bootstrap goal title {:?}",
                spec.title
            );
        }

        reopened.with_authored(|writer, _| {
            let snap = writer.store().snapshot()?;
            let wiki_commits = snap.keyed_commits(wiki_root)?;
            assert!(!wiki_commits.is_empty());
            assert!(wiki_commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            let goals_commits = snap.keyed_commits(goals_root)?;
            assert!(!goals_commits.is_empty());
            assert!(goals_commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;
        reopened.close()
    }
}
