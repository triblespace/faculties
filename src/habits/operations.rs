//! Work with pull-based standing intentions in one fixed native collection.

#[cfg(test)]
use crate::storage::FactRead;
use std::collections::BTreeSet;
use std::path::PathBuf;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use crate::clock;
use crate::habits::{self, DeclaredState, Habit, State};
use crate::schemas::habit::{Condition, DEFAULT_SCOPE_ID};
use crate::storage::{AcquiringReader, Authored, FactArchive, FacultySnapshot, Storage};
use anyhow::{anyhow, bail, Context, Result};
#[cfg(test)]
use ed25519_dalek::SigningKey;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::Collection;
#[cfg(test)]
use triblespace::core::collection::{CollectionCommit, CollectionStoreExt};
#[cfg(test)]
use triblespace::core::repo::pile::Pile;
use triblespace::core::repo::{BlobStoreGet, BlobStoreList, SnapshotSource};
use triblespace::prelude::*;

#[derive(Clone, Debug)]
pub struct Habits {
    storage: Storage,
}

#[derive(Clone, Debug)]
pub struct AddedHabit {
    pub id: Id,
    pub label: String,
    pub cooldown_secs: i64,
    pub script: Option<(String, usize)>,
    pub supersedes: Vec<Id>,
    pub personas: Vec<Id>,
    pub sharing: Vec<Id>,
    /// Over what the read could load: a definition held only in a foundation
    /// that is away is neither present nor sharing, and committing the same
    /// definition again changes nothing.
    pub already_present: bool,
    /// What the reads behind this answer could not load
    /// ([`crate::storage::unread_foundations_note`]).
    pub notes: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct HabitObservation {
    /// The first complete reading of the selected definition.
    pub definition: Habit,
    /// Further readings of the same id, when one of its modeled attributes
    /// carries several values. Each is read; none is chosen as the winner.
    pub alternatives: Vec<Habit>,
    pub superseded: bool,
    /// What the reads behind this answer could not load
    /// ([`crate::storage::unread_foundations_note`]).
    pub notes: Vec<String>,
}
/// What one explicit `habit check` observed.
#[derive(Clone, Debug)]
pub struct HabitCheck {
    /// Upper-case hex content identity of the Habit collection.
    pub collection: String,
    pub audit: habits::Audit,
    /// Admitted foundations whose bytes could not be loaded: the audit reads
    /// every other one.
    pub notes: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct EvaluatedHabit {
    pub row: habits::HabitRow,
    pub state: Option<State>,
}
#[derive(Clone, Debug)]
pub struct HabitList {
    pub entries: Vec<EvaluatedHabit>,
    pub observed_seconds: i64,
    pub superseded: usize,
    /// What the reads behind this answer could not load
    /// ([`crate::storage::unread_foundations_note`]).
    pub notes: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct HabitOccurrence {
    pub habit: Id,
    pub label: String,
    pub event: Id,
    /// What the reads behind this answer could not load
    /// ([`crate::storage::unread_foundations_note`]).
    pub notes: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct HabitStateChange {
    pub habit: Id,
    pub label: String,
    pub event: Option<Id>,
    pub state: DeclaredState,
    /// What the reads behind this answer could not load
    /// ([`crate::storage::unread_foundations_note`]).
    pub notes: Vec<String>,
}

impl Habits {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }
    pub fn with_storage(storage: Storage) -> Self {
        Self { storage }
    }
    /// Literal resident definition inputs. This stores but never runs a script.
    pub fn add(
        &self,
        label: &str,
        condition: &str,
        nudge: &str,
        script: Option<&[u8]>,
        supersedes: &[String],
        personas: &[String],
    ) -> Result<AddedHabit> {
        let cooldown_secs = Condition::parse(condition.trim())
            .map_err(anyhow::Error::msg)?
            .cooldown_secs;
        let carried = script.map(|bytes| (habits::script_digest(bytes), bytes.len()));
        with_habits(&self.storage, personas, |session, targets| {
            let definitions = habits::definitions(&session.reader, &session.facts)?;
            let superseded = habits::superseded_definition_ids(&session.facts);
            let mut retiring = supersedes
                .iter()
                .map(|s| resolve_predecessor(&definitions, s))
                .collect::<Result<Vec<_>>>()?;
            retiring.sort_unstable();
            retiring.dedup();
            let (fragment, id) = habits::habit_fragment(
                label,
                condition,
                nudge,
                script.map(<[u8]>::to_vec),
                &retiring,
                &targets,
            )?;
            let already_present = definitions.iter().any(|habit| habit.id == id);
            let sharing = definitions
                .iter()
                .filter(|habit| !superseded.contains(&habit.id))
                .filter(|habit| {
                    habit.id != id
                        && habit.label.eq_ignore_ascii_case(label.trim())
                        && !retiring.contains(&habit.id)
                })
                .map(|habit| habit.id)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !already_present {
                session.commit(fragment)?;
            }
            Ok(AddedHabit {
                id,
                label: label.trim().to_owned(),
                cooldown_secs,
                script: carried,
                supersedes: retiring,
                personas: targets,
                sharing,
                already_present,
                notes: session.notes.clone(),
            })
        })
    }
    /// Inspect one definition by id or label. A label names its live revision;
    /// superseded history stays readable by id, or by a label nothing live carries.
    pub fn show(&self, selector: &str) -> Result<HabitObservation> {
        with_habits(&self.storage, &[], |session, _| {
            let definitions = habits::definitions(&session.reader, &session.facts)?;
            let superseded = habits::superseded_definition_ids(&session.facts);
            let id = select_habit(&definitions, &superseded, selector, true)?.id;
            let mut readings = definitions.into_iter().filter(|habit| habit.id == id);
            let definition = readings.next().expect("the selected id has a reading");
            Ok(HabitObservation {
                superseded: habits::is_superseded(&session.facts, id),
                definition,
                alternatives: readings.collect(),
                notes: session.notes.clone(),
            })
        })
    }
    /// Observe live rows. Execution is explicit: when evaluate_conditions is
    /// true, stored predicates run in the pile directory after the frozen
    /// observation has been acquired and storage closed.
    pub fn list(&self, evaluate_conditions: bool) -> Result<HabitList> {
        let (rows, superseded, notes) = with_habits(&self.storage, &[], |session, _| {
            let rows = habits::rows(&session.reader, &session.facts)?;
            let ids = habits::definition_ids(&session.facts);
            let superseded = habits::superseded_definition_ids(&session.facts);
            Ok((
                rows,
                ids.intersection(&superseded).count(),
                session.notes.clone(),
            ))
        })?;
        let observed_seconds = (clock::tai_nanoseconds_now()? / 1_000_000_000) as i64;
        let place = habits::ConditionPlace::of(&self.storage);
        let entries = rows
            .into_iter()
            .map(|row| {
                let state =
                    evaluate_conditions.then(|| habits::evaluate(&row, observed_seconds, &place));
                EvaluatedHabit { row, state }
            })
            .collect();
        Ok(HabitList {
            entries,
            observed_seconds,
            superseded,
            notes,
        })
    }
    pub fn done(&self, selector: &str) -> Result<HabitOccurrence> {
        with_habits(&self.storage, &[], |session, _| {
            let definitions = habits::definitions(&session.reader, &session.facts)?;
            let superseded = habits::superseded_definition_ids(&session.facts);
            let habit = select_habit(&definitions, &superseded, selector, false)?.clone();
            let (fragment, event) = habits::completion_fragment(habit.id, clock::point_now()?)?;
            session.commit(fragment)?;
            Ok(HabitOccurrence {
                habit: habit.id,
                label: habit.label,
                event,
                notes: session.notes.clone(),
            })
        })
    }
    /// Over what the read could load: a state head held only in a
    /// foundation that is away is not superseded by this event and stays a
    /// head beside it, which the activation reports as a fork once both are
    /// here.
    pub fn set_state(&self, selector: &str, state: DeclaredState) -> Result<HabitStateChange> {
        with_habits(&self.storage, &[], |session, _| {
            let definitions = habits::definitions(&session.reader, &session.facts)?;
            let superseded = habits::superseded_definition_ids(&session.facts);
            let habit = select_habit(&definitions, &superseded, selector, false)?.clone();
            let activation = habits::activation(&session.facts, habit.id);
            let event = if activation.declared() == Some(state) {
                None
            } else {
                let (fragment, id) = habits::state_fragment(
                    habit.id,
                    state,
                    &activation.head_ids(),
                    clock::point_now()?,
                )?;
                session.commit(fragment)?;
                Some(id)
            };
            Ok(HabitStateChange {
                habit: habit.id,
                label: habit.label,
                event,
                state,
                notes: session.notes.clone(),
            })
        })
    }
    /// Explicit whole-collection reading of every admitted foundation.
    ///
    /// It reports what the collection holds and observations about it; it
    /// never calls the store invalid, because every fact it can see is an
    /// ordinary member of an open-world union. Nothing is executed.
    pub fn check(&self) -> Result<HabitCheck> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let collection =
                self.storage
                    .open_collection_read_as(pile, DEFAULT_SCOPE_ID, &node, runtime)?;
            let reader = AcquiringReader::new(
                pile.snapshot().context("freeze Habit check snapshot")?,
                runtime.clone(),
            );
            // Every admitted foundation, not only the resident realized cover:
            // bytes may arrive, but the admitted set stays this one observation.
            let admitted = collection.admitted(&reader)?;
            let mut facts = TribleSet::new();
            let mut unread = Vec::new();
            for payload in admitted.members() {
                match reader.get::<TribleSet, _>(payload) {
                    Ok(read) => facts += read,
                    // The acquisition could not bring these bytes: the audit
                    // reads every other foundation and names this one. Bytes
                    // that are here but form no archive still fail it.
                    Err(_) if !reader.contains_blob(payload)? => unread.push(payload),
                    Err(error) => {
                        return Err(
                            anyhow::Error::from(error).context("read admitted Habit foundation")
                        )
                    }
                }
            }
            Ok(HabitCheck {
                collection: hex::encode_upper(collection.handle().raw),
                audit: habits::audit(&reader, &facts),
                notes: crate::storage::unread_handles_note(
                    "Habits",
                    unread.iter().copied(),
                    unread.len(),
                )
                .into_iter()
                .collect(),
            })
        })
    }
}

/// One command-scoped view over the maintained Habit relation.
struct HabitSession<'a, 'store> {
    writer: &'a mut Authored<'store>,
    runtime: &'a std::sync::Arc<tokio::runtime::Runtime>,
    collection: Collection<SimpleArchive>,
    facts: FactArchive,
    reader: AcquiringReader<FacultySnapshot>,
    /// What the Habit (and, for `add`, Relations) reads could not load.
    notes: Vec<String>,
}

impl HabitSession<'_, '_> {
    fn commit(&mut self, fragment: Fragment) -> Result<()> {
        self.writer
            .commit_command(
                self.collection,
                fragment,
                "Habit",
                "habit list",
                self.runtime,
            )
            .context("commit Habit fragment")?;
        self.writer
            .ensure_downstream(self.collection)
            .context("Habit facts were committed, but ensuring their derived views failed")
    }
}

#[cfg(test)]
/// Publish first, then ensure the derived views before reporting success.
///
/// Source publication remains unconditional: an unadmitted COMMIT is still a
/// raw ledger entry, not an admitted Habit fact. Ensuring never grants the
/// signer authority it did not already have. The command's selected read view
/// is left immutable; subsequent observers attach the newly ensured view.
pub(super) fn commit_habit_fragment(
    pile: &mut Pile,
    collection: Collection<SimpleArchive>,
    signer: &SigningKey,
    fragment: Fragment,
) -> Result<CollectionCommit> {
    let commit = pile
        .commit(collection, signer, fragment)
        .context("commit Habit fragment")?;
    drop(
        pollster::block_on(crate::storage::ensure_downstream(pile, collection, signer))
            .context("Habit facts were committed, but ensuring their derived views failed")?,
    );
    Ok(commit)
}

fn with_habits<T>(
    storage: &Storage,
    personas: &[String],
    operation: impl FnOnce(&mut HabitSession<'_, '_>, Vec<Id>) -> Result<T>,
) -> Result<T> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let collection =
            storage.open_collection_read_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
        // Only labels need Relations. Use the same authorized root for the
        // lookup and the same frozen observation as the Habit definitions.
        let mut targets = Vec::new();
        let mut labels = Vec::new();
        for input in personas {
            let input = input.trim();
            match Id::from_hex(input) {
                Some(id) => targets.push(id),
                None => labels.push(input),
            }
        }
        let relations = if labels.is_empty() {
            None
        } else {
            let source = storage.open_collection_read_as(
                writer.store(),
                crate::schemas::relations::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let (succinct, rank9) = crate::storage::attach_fact_indexes(writer.store(), source)?;
            writer.maintain_attached(succinct, runtime)?;
            writer.maintain_attached(rank9, runtime)?;
            Some(rank9)
        };
        let (_, maintained_rank9) =
            crate::storage::attach_fact_indexes(writer.store(), collection)?;
        let reader = AcquiringReader::new(
            writer
                .store()
                .snapshot()
                .context("freeze Habit fact collection")?,
            runtime.clone(),
        );
        // Every command reads what is here: a foundation the
        // acquisition could not bring is named beside the answer, and a
        // selector that finds nothing says so with it.
        let (facts, unread) = crate::storage::acquire_facts_read(&reader, maintained_rank9)
            .context("read maintained Habit fact collection")?
            .into_parts();
        let mut session = HabitSession {
            writer,
            runtime,
            collection,
            facts,
            reader,
            notes: crate::storage::unread_foundations_note("Habits", &unread)
                .into_iter()
                .collect(),
        };
        let result = (|| {
            if let Some(rank9) = relations {
                let facts = crate::storage::acquire_facts_noted(
                    &session.reader,
                    rank9,
                    "Relations",
                    &mut session.notes,
                )?;
                for label in labels {
                    targets.push(
                        crate::relations::resolve_person(&session.reader, &facts, label, true)?
                            .require_unique("persona", label)?,
                    );
                }
            }
            targets.sort_unstable();
            targets.dedup();
            operation(&mut session, targets)
        })();
        result.map_err(|error| {
            session
                .notes
                .iter()
                .fold(error, |error, note| error.context(note.clone()))
        })
    })
}

fn distinct_ids(habits: &[&Habit]) -> Vec<Id> {
    habits
        .iter()
        .map(|habit| habit.id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn id_list(habits: &[&Habit]) -> String {
    habits
        .iter()
        .map(|habit| habit.id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The first reading of one definition id.
///
/// An id with several readings (two values for one modeled attribute) is one
/// definition, so a selector naming it is not ambiguous. Mutations need only
/// the id; the reading supplies a display label, and `definitions` returns
/// readings in a deterministic order, so every window shows the same one.
fn first_reading<'a>(definitions: &'a [Habit], id: Id) -> Result<&'a Habit> {
    definitions
        .iter()
        .find(|habit| habit.id == id)
        .ok_or_else(|| anyhow!("no Habit definition {id:x}"))
}

/// Resolve a command-line selector to one definition.
///
/// A label is a display name, not a key — several definitions may carry it, and
/// none of them owns it. So a selector is a label *or* an intrinsic id prefix.
/// A revision that another definition supersedes no longer answers to its
/// label: the label names the live revisions that carry it, the same liveness
/// `habit list` shows. Supersession is the only ordering; when several live
/// revisions carry one label (two writers, a fork), it is reported with those
/// candidates rather than resolved by picking one. Picking one is the
/// distributed bug: which definition a name resolves to would then depend on
/// which facts this window happens to have observed.
///
/// With `history`, a label no live revision carries still reaches the
/// superseded revisions that carried it (a renamed habit's old name), and an
/// id may name a superseded revision; without it, both are refused, because a
/// mutation must never target history.
fn select_habit<'a>(
    definitions: &'a [Habit],
    superseded: &BTreeSet<Id>,
    selector: &str,
    history: bool,
) -> Result<&'a Habit> {
    let selector = selector.trim();
    let labelled: Vec<_> = definitions
        .iter()
        .filter(|habit| habit.label.eq_ignore_ascii_case(selector))
        .collect();
    let live: Vec<_> = labelled
        .iter()
        .copied()
        .filter(|habit| !superseded.contains(&habit.id))
        .collect();
    // Several readings of one id are one definition, not an ambiguity.
    match distinct_ids(&live).as_slice() {
        [_] => return Ok(live[0]),
        [] => {}
        many => bail!(
            "label {selector:?} names {} live Habits; address one by id: {}",
            many.len(),
            id_list(&live)
        ),
    }
    if history {
        match distinct_ids(&labelled).as_slice() {
            [_] => return Ok(labelled[0]),
            [] => {}
            many => bail!(
                "label {selector:?} names {} superseded Habit revisions and no live one; address one by id: {}",
                many.len(),
                id_list(&labelled)
            ),
        }
    }

    let ids: BTreeSet<_> = definitions.iter().map(|habit| habit.id).collect();
    let id = crate::resolve_id_prefix(selector, ids)
        .map_err(|error| anyhow!("no Habit labelled {selector:?}, and {error}"))?;
    if !history && superseded.contains(&id) {
        bail!("Habit {id:x} is superseded history and cannot be mutated");
    }
    first_reading(definitions, id)
}

/// Resolve one revision predecessor by intrinsic id or id prefix.
///
/// A full id deliberately need not be present in this partial view. The model
/// permits a successor to arrive before the definition it retires; once that
/// predecessor arrives, the already-authored edge retires it monotonically.
fn resolve_predecessor(definitions: &[Habit], selector: &str) -> Result<Id> {
    let ids: BTreeSet<_> = definitions.iter().map(|habit| habit.id).collect();
    crate::resolve_id_prefix(selector, ids)
        .map_err(|error| anyhow!("invalid superseded Habit id {selector:?}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::habits::cli::Cli;
    use crate::storage::initialize_signer;
    use clap::CommandFactory;
    use triblespace::core::collection::{CollectionRead, CollectionRecord};

    #[test]
    fn typed_habits_resolve_only_selected_people_and_reopen_without_a_retired_key() -> Result<()> {
        use crate::relations::{ProfileInput, Relations};
        use crate::storage::{Author, Commit};
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("habit.pile");
        let key = dir.path().join("self.key");
        std::fs::File::create(&path)?;
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::shared_local(path, Some(key));
        let person = Relations::with_storage(storage.clone())
            .add(
                ProfileInput {
                    label: "Fern".into(),
                    ..Default::default()
                },
                None,
                &[],
            )?
            .person;
        let root = habits::collection_handle_with_storage(&storage)?;
        let only_habits = Habits::with_storage(
            storage
                .clone()
                .with_collections([(DEFAULT_SCOPE_ID, root)].into()),
        );
        let by_name = ["Fern".to_string()];
        let by_id = format!("{person:x}");
        // The ambient Relations root has Fern, but the explicit routes do not.
        let error = only_habits
            .add("wrong", "every 1h", "water", None, &[], &by_name)
            .unwrap_err();
        assert!(format!("{error:#}").contains("unconfigured"), "{error:#}");
        let habit = only_habits.add("fern", "every 1h", "water", None, &[], &[by_id.clone()])?;
        let api = Habits::with_storage(storage.clone());
        let again = api.add(
            "fern",
            "every 1h",
            "water",
            None,
            &[],
            &[by_id, "Fern".into()],
        )?;
        assert_eq!(again.personas, [person]);
        assert_eq!(again.id, habit.id);
        assert!(again.already_present);
        api.done("fern")?;
        api.set_state("fern", DeclaredState::Paused)?;
        let (fragment, _) = habits::habit_fragment("rose", "every 2h", "water", None, &[], &[])?;
        assert!(matches!(
            habits::publish_with_storage(&storage, fragment)?,
            Commit::Keyed(_)
        ));
        storage.close()?;

        assert_eq!(api.show("fern")?.definition.personas, [person]);
        assert_eq!(api.list(false)?.entries.len(), 2);
        let check = api.check()?;
        assert!(check.notes.is_empty());
        assert_eq!(
            (
                check.audit.definitions,
                check.audit.completions,
                check.audit.assertions
            ),
            (2, 1, 1)
        );
        storage.with_authored(|writer, _| {
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 4);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;
        storage.close()
    }

    #[test]
    fn permanent_cli_has_no_branch_scope_head_or_migration_surface() {
        let command = Cli::command();
        for forbidden in ["branch", "branch_id", "scope", "head", "migrate"] {
            assert!(!command
                .get_arguments()
                .any(|argument| argument.get_id() == forbidden));
            assert!(command.find_subcommand(forbidden).is_none());
        }
    }

    #[test]
    fn mutation_selection_never_targets_superseded_history() {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("habit.pile");
        let key = directory.path().join("habit.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();

        let (original, original_id) =
            habits::habit_fragment("sweep", "every 1h", "sweep", None, &[], &[]).unwrap();
        habits::publish(&pile, Some(&key), original).unwrap();
        let (successor, successor_id) =
            habits::habit_fragment("sweep", "every 2h", "sweep", None, &[original_id], &[])
                .unwrap();
        habits::publish(&pile, Some(&key), successor).unwrap();

        let storage = Storage::new(pile.clone(), Some(key.clone()));
        let (definitions, superseded) = with_habits(&storage, &[], |session, _| {
            Ok((
                habits::definitions(&session.reader, &session.facts)?,
                habits::superseded_definition_ids(&session.facts),
            ))
        })
        .unwrap();
        assert_eq!(
            select_habit(&definitions, &superseded, "sweep", false)
                .unwrap()
                .id,
            successor_id
        );
        let error = select_habit(
            &definitions,
            &superseded,
            &format!("{original_id:x}"),
            false,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("superseded history"),
            "{error:#}"
        );
        assert_eq!(
            select_habit(&definitions, &superseded, &format!("{original_id:x}"), true)
                .unwrap()
                .id,
            original_id
        );
        // Inspection by label reaches the live revision too; history stays
        // reachable by id (above).
        assert_eq!(
            select_habit(&definitions, &superseded, "sweep", true)
                .unwrap()
                .id,
            successor_id
        );
    }

    /// A scratch pile with its own key, and a writer that publishes one
    /// definition and returns its id.
    fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("habit.pile");
        let key = directory.path().join("habit.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        (directory, pile, key)
    }

    fn define(pile: &PathBuf, key: &PathBuf, label: &str, when: &str, supersedes: &[Id]) -> Id {
        let (fragment, id) =
            habits::habit_fragment(label, when, "nudge", None, supersedes, &[]).unwrap();
        habits::publish(pile, Some(key), fragment).unwrap();
        id
    }

    #[test]
    fn a_label_resolves_to_its_live_revision_for_show_and_done() {
        let (_directory, pile, key) = scratch();
        let old = define(&pile, &key, "mindfulness", "every 1h", &[]);
        let live = define(&pile, &key, "mindfulness", "every 2h", &[old]);
        let habits = Habits::new(pile.clone(), Some(key.clone()));

        let shown = habits.show("mindfulness").unwrap();
        assert_eq!(shown.definition.id, live);
        assert!(!shown.superseded);
        assert_eq!(habits.done("mindfulness").unwrap().habit, live);
        // An exact id still reaches the superseded revision for inspection.
        let history = habits.show(&format!("{old:x}")).unwrap();
        assert_eq!(history.definition.id, old);
        assert!(history.superseded);
    }

    #[test]
    fn a_chain_of_revisions_resolves_to_its_last() {
        let (_directory, pile, key) = scratch();
        let a = define(&pile, &key, "quota-pace", "every 1h", &[]);
        let b = define(&pile, &key, "quota-pace", "every 2h", &[a]);
        let c = define(&pile, &key, "quota-pace", "every 3h", &[b]);
        let habits = Habits::new(pile.clone(), Some(key.clone()));

        assert_eq!(habits.show("quota-pace").unwrap().definition.id, c);
        assert_eq!(habits.done("quota-pace").unwrap().habit, c);
    }

    #[test]
    fn two_live_revisions_of_one_label_stay_ambiguous_naming_only_the_live() {
        let (_directory, pile, key) = scratch();
        let root = define(&pile, &key, "sweep", "every 1h", &[]);
        // Two writers each revised the same root: a fork, both live.
        let left = define(&pile, &key, "sweep", "every 2h", &[root]);
        let right = define(&pile, &key, "sweep", "every 3h", &[root]);
        let habits = Habits::new(pile.clone(), Some(key.clone()));

        for error in [
            habits.show("sweep").unwrap_err(),
            habits.done("sweep").unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(message.contains("names 2 live Habits"), "{error:#}");
            assert!(message.contains(&format!("{left:x}")), "{error:#}");
            assert!(message.contains(&format!("{right:x}")), "{error:#}");
            assert!(!message.contains(&format!("{root:x}")), "{error:#}");
        }
    }

    #[test]
    fn a_renamed_habit_keeps_its_old_label_as_history_only() {
        let (_directory, pile, key) = scratch();
        let old = define(&pile, &key, "old-name", "every 1h", &[]);
        let renamed = define(&pile, &key, "new-name", "every 1h", &[old]);
        let habits = Habits::new(pile.clone(), Some(key.clone()));

        // No live revision carries the old label: show reads the history it
        // names, marked superseded; done has nothing live to complete.
        let shown = habits.show("old-name").unwrap();
        assert_eq!(shown.definition.id, old);
        assert!(shown.superseded);
        let error = habits.done("old-name").unwrap_err();
        assert!(error.to_string().contains("no Habit labelled"), "{error:#}");
        assert_eq!(habits.done("new-name").unwrap().habit, renamed);
    }

    #[test]
    fn a_full_unseen_id_is_a_valid_revision_predecessor() {
        let definitions = Vec::new();
        let unseen = Id::new([0xA5; 16]).unwrap();
        assert_eq!(
            resolve_predecessor(&definitions, &format!("{unseen:x}")).unwrap(),
            unseen
        );
        assert!(resolve_predecessor(&definitions, "a5a5").is_err());
    }

    #[test]
    fn a_command_refuses_a_write_no_reader_would_ever_see() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("habit.pile");
        std::fs::File::create(&path).unwrap();
        let owner = SigningKey::from_bytes(&[61; 32]);
        let mut pile = crate::storage::open_pile_strict_as(&path, owner.verifying_key()).unwrap();
        let outsider = SigningKey::from_bytes(&[62; 32]);
        let source =
            crate::collection_names::open(&mut pile, DEFAULT_SCOPE_ID, owner.verifying_key())
                .unwrap();

        crate::collection_names::require_command_write_admission(
            &mut pile,
            source,
            &owner,
            "Habit",
            "habit list",
        )
        .unwrap();

        let error = crate::collection_names::require_command_write_admission(
            &mut pile,
            source,
            &outsider,
            "Habit",
            "habit list",
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("not admitted to write"), "{error:#}");
        assert!(
            message.contains(&hex::encode_upper(outsider.verifying_key().to_bytes())),
            "the refusal names the key that has to be granted WRITE: {error:#}"
        );
        assert!(
            message.contains(&hex::encode_upper(source.handle().raw)),
            "the refusal names the collection to grant it on: {error:#}"
        );

        // The library publication path is deliberately untouched: an offline
        // COMMIT stays available for later activation.
        let (fragment, _) =
            habits::habit_fragment("raw outsider habit", "every 1h", "observe", None, &[], &[])
                .unwrap();
        commit_habit_fragment(&mut pile, source, &outsider, fragment).unwrap();
        pile.close().unwrap();
    }

    #[test]
    fn unadmitted_publication_stays_raw_and_does_not_gain_target_authority() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("habit.pile");
        std::fs::File::create(&path).unwrap();
        let owner = SigningKey::from_bytes(&[61; 32]);
        let mut pile = crate::storage::open_pile_strict_as(&path, owner.verifying_key()).unwrap();
        let outsider = SigningKey::from_bytes(&[62; 32]);
        let source =
            crate::collection_names::open(&mut pile, DEFAULT_SCOPE_ID, owner.verifying_key())
                .unwrap();
        let (definition, owner_habit) =
            habits::habit_fragment("owner habit", "every 1h", "observe", None, &[], &[]).unwrap();
        commit_habit_fragment(&mut pile, source, &owner, definition).unwrap();
        let succinct = pile.attach(source, simple_to_succinct()).unwrap();
        let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
        let before = pile.snapshot().unwrap();
        let before_records = before
            .records()
            .unwrap()
            .map(|record| record.unwrap())
            .collect::<BTreeSet<_>>();
        for admitted in [
            source
                .writer_is_admitted(&before, outsider.verifying_key())
                .unwrap(),
            succinct
                .writer_is_admitted(&before, outsider.verifying_key())
                .unwrap(),
            rank9
                .writer_is_admitted(&before, outsider.verifying_key())
                .unwrap(),
        ] {
            assert!(!admitted);
        }

        let (fragment, _) =
            habits::habit_fragment("raw outsider habit", "every 1h", "observe", None, &[], &[])
                .unwrap();
        let commit = commit_habit_fragment(&mut pile, source, &outsider, fragment).unwrap();
        let after = pile.snapshot().unwrap();
        let after_records = after
            .records()
            .unwrap()
            .map(|record| record.unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            after_records
                .difference(&before_records)
                .copied()
                .collect::<Vec<_>>(),
            [CollectionRecord::Commit(commit)]
        );
        assert_eq!(
            source.admitted(&before).unwrap(),
            source.admitted(&after).unwrap()
        );
        drop(after);
        drop(before);
        // Preparing the targets as the owner is what a reader now does, and it
        // must still leave the outsider's unadmitted COMMIT out of the view.
        let prepared = pollster::block_on(async {
            drop(pile.maintain_attached(succinct, &owner).await?);
            pile.maintain_attached(rank9, &owner).await
        })
        .unwrap();
        let succinct_facts = prepared
            .attached(succinct)
            .unwrap()
            .view::<FactArchive>()
            .unwrap();
        let rank9_facts = prepared.read_facts(rank9).unwrap();
        for facts in [&succinct_facts, &rank9_facts] {
            assert_eq!(habits::definition_ids(facts), BTreeSet::from([owner_habit]));
        }
        drop(prepared);
        pile.close().unwrap();
    }
}
