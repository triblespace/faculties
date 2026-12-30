//! Reusable Orient observations and persistent or one-shot waiting.
//!
//! Facts, proof evidence and selected event IDs remain frozen while
//! exact payloads are acquired. Application evaluation time is explicit.
//! Condition scripts run only after acquisition,
//! once per evaluation. Presentation follows successful output acceptance.

#[path = "health.rs"]
mod health;
use health::HealthSources;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
#[path = "next.rs"]
mod next;
#[path = "receipt_import.rs"]
mod receipt_import;
#[path = "service_events.rs"]
mod service_events;
pub use next::{Next, NextCompletion, NextKind, PendingNext, PreparedReport};

#[derive(Clone, Debug)]
pub struct Orient {
    addressed_only: bool,
    storage: Storage,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
}

#[derive(Clone, Debug)]
pub struct ShowOptions {
    pub message_limit: usize,
    pub doing_limit: usize,
    pub todo_limit: usize,
    pub evaluate_habits: bool,
}
impl Default for ShowOptions {
    fn default() -> Self {
        Self {
            message_limit: 10,
            doing_limit: 5,
            todo_limit: 5,
            evaluate_habits: true,
        }
    }
}
#[derive(Clone, Debug)]
pub struct WakeOptions {
    pub chars: usize,
    pub doing_limit: usize,
    pub todo_limit: usize,
    /// Tints the memory cover. `None` is the untinted wake.
    pub tint: Option<WakeTint>,
    /// The successor's authenticated Relations persona. This ranks recall only.
    pub preferred_author: Option<Id>,
}
impl Default for WakeOptions {
    fn default() -> Self {
        Self {
            chars: 800_000,
            doing_limit: 5,
            todo_limit: 5,
            tint: None,
            preferred_author: None,
        }
    }
}
/// A topic for the memory cover: among recollections of exactly the same
/// span, the one closest to it is chosen (`memory context --about`); the
/// topic also retrieves current Knowledge readings, in an allowance of their own.
/// Renderers can reuse this scoring across size estimates for one launch.
#[derive(Clone, Debug, Default)]
pub struct WakeTint {
    pub about: String,
    pub scores: Option<HashMap<Id, f32>>,
    /// Content-handle scores from the admitted journal and Knowledge indexes.
    #[cfg(feature = "wemm")]
    pub memory_contents: Option<std::sync::Arc<triblespace_search::nvfp4::ReconstructedCosines>>,
    pub knowledge_contents: Option<std::sync::Arc<Vec<(crate::schemas::wiki::TextHandle, f32)>>>,
    pub diagnostics: Vec<String>,
    /// No longer selects anything: every wake renders the standing beliefs,
    /// and a topic's readings skip what already stands. Kept for callers
    /// that still set it.
    pub keep_standing_beliefs: bool,
}
impl WakeTint {
    pub(crate) fn has_memory_scores(&self) -> bool {
        #[cfg(feature = "wemm")]
        if self.memory_contents.is_some() {
            return true;
        }
        self.scores.is_some()
    }
}
/// `orient wake --pairs`: the plain wake's selection, with the memory cover
/// priced for a consumer that adds `chunk_overhead` characters per recall.
#[derive(Clone, Debug)]
pub struct WakePairsOptions {
    pub chars: usize,
    pub chunk_overhead: usize,
    /// Exact selected Memory text; ordinary image placeholders are unchanged.
    pub raw_memory: bool,
    pub doing_limit: usize,
    pub todo_limit: usize,
    /// A task cue ranks alternative journal tellings and current Knowledge pages.
    /// The two domains share one WeMM query when its index is available. The
    /// standing beliefs render either way; the pages are readings beside them.
    pub about: Option<String>,
    /// No longer selects anything: every wake renders the standing beliefs,
    /// and a topic's readings skip what already stands. Kept for callers
    /// that still set it.
    pub keep_standing_beliefs: bool,
    /// The successor's authenticated Relations persona. No attention is recorded.
    pub preferred_author: Option<Id>,
    /// Minimum finished bucket level kept neutral for cross-resident prefix sharing.
    pub neutral_sealed_min_level: Option<u32>,
}
impl Default for WakePairsOptions {
    fn default() -> Self {
        let wake = WakeOptions::default();
        Self {
            chars: wake.chars,
            chunk_overhead: 0,
            raw_memory: false,
            doing_limit: wake.doing_limit,
            todo_limit: wake.todo_limit,
            about: None,
            keep_standing_beliefs: false,
            preferred_author: None,
            neutral_sealed_min_level: None,
        }
    }
}
#[derive(Clone, Debug)]
pub struct WaitOptions {
    pub timeout: Option<Duration>,
    pub poll_interval: Duration,
    /// How each report is written. What is news, and when it is recorded as
    /// presented, is the same in either form.
    pub form: NewsForm,
    /// Open the Habit source and run its condition scripts. Ordinary waits
    /// do; a passive notification owner (`false`) runs no command selected by
    /// pile data, and presents no habit news.
    pub evaluate_habits: bool,
    /// With `evaluate_habits`, evaluate only the Habit collection with
    /// exactly this handle (its root). When the Habit source this wait opens
    /// is any other collection, no habit is evaluated or presented. `None`
    /// evaluates whichever Habit source is routed, as the CLI always has.
    pub habit_root: Option<CollectionHandle>,
}
impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            timeout: None,
            poll_interval: Duration::from_secs(1),
            form: NewsForm::Report,
            evaluate_habits: true,
            habit_root: None,
        }
    }
}

/// Which Habit source an observation opens.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HabitSelection {
    None,
    /// Whichever is routed.
    Routed,
    /// Only the collection with exactly this handle.
    Root(CollectionHandle),
}

impl From<bool> for HabitSelection {
    fn from(evaluate: bool) -> Self {
        if evaluate {
            Self::Routed
        } else {
            Self::None
        }
    }
}

impl WaitOptions {
    fn habit_selection(&self) -> HabitSelection {
        match (self.evaluate_habits, self.habit_root) {
            (false, _) => HabitSelection::None,
            (true, None) => HabitSelection::Routed,
            (true, Some(root)) => HabitSelection::Root(root),
        }
    }
}
/// The two ways a news report is written.
///
/// `Report` is what `wait`, `poll` and the daemon have always printed: a
/// `News:` reason line per event (bodies clipped to their first line), then
/// the detail beneath them. `Stream` is for a reader that takes each line of
/// stdout as one message (`wait --stream`): one line per item and nothing
/// else, every body whole, no ids where a name says who.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NewsForm {
    #[default]
    Report,
    Stream,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaselineReceipt {
    pub persona: Id,
    pub events: usize,
}

impl Orient {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }
    pub fn with_storage(storage: Storage) -> Self {
        Self {
            storage,
            addressed_only: false,
            health_max_age: crate::schemas::swarm_health::DEFAULT_MAX_AGE,
            service_events_collection: None,
        }
    }
    /// Deliver only ordinary messages addressed to this recipient. Selection
    /// occurs before presentation claims are prepared or recorded.
    pub fn with_addressed_messages_only(mut self) -> Self {
        self.addressed_only = true;
        self
    }
    pub(crate) fn already_presented_in(
        storage: &Storage,
        writer: &mut crate::storage::Authored<'_>,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
        persona: Id,
        event: Id,
    ) -> Result<bool> {
        let signer = writer.key();
        let source = runtime.block_on(ReceiptSource::open(storage, writer.store(), signer))?;
        writer.maintain_attached(source.succinct, runtime)?;
        writer.maintain_attached(source.rank9, runtime)?;
        let reader =
            crate::storage::AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let facts = crate::storage::acquire_facts(&reader, source.rank9)?;
        Ok(event_presented(&facts, persona, event))
    }
    /// Choose how long this reader treats the latest health observation as current.
    /// This does not change the report facts or the reporting daemon.
    pub fn with_health_max_age(mut self, max_age: Duration) -> Self {
        self.health_max_age = max_age;
        self
    }
    /// Observe native service failures from one explicitly selected, admitted
    /// metrics root. This neither creates a root nor changes service policy.
    pub fn with_service_events_collection(mut self, collection: CollectionHandle) -> Self {
        self.service_events_collection = Some(collection);
        self
    }
    /// Situational overview. Evaluates stored Habit conditions: trusted local execution.
    pub fn show(
        &self,
        persona: Option<&str>,
        options: &ShowOptions,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.show_reporting(persona, options, true, out)
    }
    /// The same persona-filtered overview without recording Presented. Source
    /// maintenance and explicitly requested Habit evaluation are unchanged.
    pub fn show_unpresented(
        &self,
        persona: Option<&str>,
        options: &ShowOptions,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.show_reporting(persona, options, false, out)
    }
    fn show_reporting(
        &self,
        persona: Option<&str>,
        options: &ShowOptions,
        record_presented: bool,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            // Quota acquires through the runtime, so it is read before entering it.
            let quota = quota_section(&self.storage, writer, runtime);
            let pile = writer.store();
            runtime.block_on(cmd_show(
                &self.storage,
                pile,
                signer,
                &habits::ConditionPlace::of(&self.storage),
                persona,
                options.message_limit,
                options.doing_limit,
                options.todo_limit,
                options.evaluate_habits,
                self.health_max_age,
                self.service_events_collection,
                &quota,
                record_presented,
                out,
            ))
        })
    }
    pub fn wake(
        &self,
        persona: Option<&str>,
        options: &WakeOptions,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.wake_reporting(persona, options, true, out)
    }
    /// The same wake selection and output without recording shown Goals
    /// attention. This does not change memory/goal selection or source upkeep.
    pub fn wake_unpresented(
        &self,
        persona: Option<&str>,
        options: &WakeOptions,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.wake_reporting(persona, options, false, out)
    }
    fn wake_reporting(
        &self,
        persona: Option<&str>,
        options: &WakeOptions,
        record_presented: bool,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(cmd_wake(
                &self.storage,
                pile,
                signer,
                persona,
                options,
                record_presented,
                out,
            ))
        })
    }
    /// `orient wake --pairs`: the plain wake as command/result JSON lines.
    /// Returns the memory diagnostics outside the charged cover.
    ///
    /// Each store operation borrows the shared owner only for itself, so
    /// other callers proceed between them; see [`Self::wake_pairs_controlled`].
    pub fn wake_pairs(&self, options: &WakePairsOptions, out: &mut Out<'_>) -> Result<Vec<String>> {
        self.wake_pairs_controlled(
            options,
            out,
            triblespace::core::repo::async_store::AcquiringReadControl::new(None),
        )
    }
    /// [`Self::wake_pairs`] under the caller's cancellation and deadline.
    ///
    /// The control is checked at every store borrow, at every exact
    /// acquisition, and once more before the report is written. A cancelled
    /// or expired wake returns [`AcquiringReadInterrupted`] itself, writes
    /// nothing to `out`, and is not reported as a partial cover or unread
    /// foundations. Synchronous materialization already running inside one
    /// step finishes before the interruption is observed.
    ///
    /// [`AcquiringReadInterrupted`]: triblespace::core::repo::async_store::AcquiringReadInterrupted
    pub fn wake_pairs_controlled(
        &self,
        options: &WakePairsOptions,
        out: &mut Out<'_>,
        control: triblespace::core::repo::async_store::AcquiringReadControl,
    ) -> Result<Vec<String>> {
        self.wake_pairs_borrowed(options, out, control, |_| {})
    }
    /// `equip` is test equipment: it sees the borrowed store before use.
    fn wake_pairs_borrowed(
        &self,
        options: &WakePairsOptions,
        out: &mut Out<'_>,
        control: triblespace::core::repo::async_store::AcquiringReadControl,
        equip: impl FnOnce(&mut crate::storage::BorrowedStore),
    ) -> Result<Vec<String>> {
        self.storage.scope(|storage| {
            let result = (|| {
                control.check()?;
                let tint = options.about.as_ref().map(|about| {
                    let mut tint = topic_in(storage, about, options.chars, &control);
                    tint.keep_standing_beliefs = options.keep_standing_beliefs;
                    tint
                });
                let (mut store, signer, runtime) = crate::storage::BorrowedStore::open(
                    storage.clone(),
                    control.clone(),
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )?;
                equip(&mut store);
                runtime.block_on(cmd_wake_pairs(
                    storage,
                    &mut store,
                    &signer,
                    options,
                    tint.as_ref(),
                    out,
                ))
            })();
            // Settled inside the scope: a later close failure is never
            // mistaken for this call's interruption.
            settle_controlled_wake(result, &control)
        })
    }
    /// Resolve the cue once before opening the store for a render. A missing
    /// model or index leaves the affected domain on its lexical reader.
    pub fn topic(&self, about: &str, chars: usize) -> WakeTint {
        topic_in(
            &self.storage,
            about,
            chars,
            &triblespace::core::repo::async_store::AcquiringReadControl::new(None),
        )
    }
    /// `orient goals`: the Goals and Horizons sections of the wake, alone.
    pub fn goals(&self, doing_limit: usize, todo_limit: usize, out: &mut Out<'_>) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(cmd_goals(
                &self.storage,
                pile,
                signer,
                doing_limit,
                todo_limit,
                out,
            ))
        })
    }
    pub fn poll(&self, persona: &str, peek: bool, out: &mut Out<'_>) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(cmd_poll(
                &self.storage,
                pile,
                signer,
                Some(persona),
                peek,
                self.health_max_age,
                self.service_events_collection,
                out,
            ))
        })
    }
    /// [`Self::poll`] for a caller whose delivery crosses a boundary it
    /// cannot make atomic with the Presented commit, such as a provider
    /// conversation. Before the consuming report reaches `out`, `claim` is
    /// handed the exact receipts this observation will record once `out`
    /// accepts it. An error from `claim` delivers nothing and records nothing.
    /// A peeking poll records nothing and offers no claim.
    pub fn poll_claimed(
        &self,
        persona: &str,
        out: &mut Out<'_>,
        claim: &mut dyn FnMut(&PresentationClaim) -> Result<()>,
    ) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(cmd_poll_claimed(
                &self.storage,
                pile,
                signer,
                Some(persona),
                false,
                self.health_max_age,
                self.service_events_collection,
                out,
                Some(claim),
            ))
        })
    }
    /// Record exactly the receipts of `claim`, which an earlier claimed
    /// delivery offered and whose report the caller has since established was
    /// accepted. Nothing is observed again: a fresh poll would select whatever
    /// is pending now, not the batch that was accepted. The claim's receipt
    /// collection must still be the one this storage selects; otherwise
    /// nothing is recorded. Receipts are intrinsic, so recording the same
    /// claim again adds no receipt.
    pub fn present(&self, claim: &PresentationClaim) -> Result<()> {
        self.storage.scope(|storage| {
            let (mut store, signer, runtime) = crate::storage::BorrowedStore::open(
                storage.clone(),
                triblespace::core::repo::async_store::AcquiringReadControl::new(None),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )?;
            runtime.block_on(async {
                let receipts = ReceiptSource::open(storage, &mut store, &signer).await?;
                if receipts.source.handle() != claim.collection {
                    return Err(ReceiptRouteWithdrawn.into());
                }
                save_presentations(
                    &mut store,
                    &signer,
                    receipts.source,
                    claim.observer,
                    claim.events.iter().copied(),
                )?;
                commit_habit_receipts(
                    &mut store,
                    &signer,
                    receipts.source,
                    claim.observer,
                    &claim.habits,
                )
            })
        })
    }
    /// One persona's attention set as it stands, nothing consumed: every
    /// event Orient would show it, each with the `News:` text a report gives
    /// it, receipts neither read nor written. For a consumer that keeps
    /// what it delivered itself (a resident zooid's feeder), so two personas
    /// behind one signing key never consume each other's news. `None` while
    /// a source is still being prepared or the persona is not known yet.
    pub fn attention(&self, persona: &str) -> Result<Option<Vec<AttentionItem>>> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(cmd_attention(&self.storage, pile, signer, persona))
        })
    }
    /// Positive evidence for each original envelope from the exact observer.
    /// Missing data or a read by another member of the group is insufficient.
    pub fn messages_read(&self, claim: &PresentationClaim) -> Result<bool> {
        if !claim.messages_only || claim.events.is_empty() || !claim.habits.is_empty() {
            return Ok(false);
        }
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(async {
                let receipts = ReceiptSource::open(&self.storage, pile, signer).await?;
                if receipts.source.handle() != claim.collection {
                    return Err(ReceiptRouteWithdrawn.into());
                }
                let source =
                    OrientSource::open(&self.storage, pile, signer, MESSAGE_SCOPE_ID, "Message")
                        .await?;
                let messages = source.observe(&pile.snapshot()?)?;
                let facts = messages.view();
                Ok(claim.events.iter().copied().all(|event| {
                    exists!(pattern!(facts, [
                        { event @ metadata::tag: &KIND_MESSAGE_ID },
                        { _?receipt @ metadata::tag: &KIND_READ_ID,
                          local_message::about_message: &event,
                          local_message::reader: &claim.observer },
                    ]))
                }))
            })
        })
    }

    pub fn baseline(&self, persona: &str) -> Result<BaselineReceipt> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(cmd_baseline(
                &self.storage,
                pile,
                signer,
                Some(persona),
                self.health_max_age,
                self.service_events_collection,
            ))
        })
    }
    /// Explicit additive import of one legacy persona's resident receipts into
    /// the selected receipt source (signer-private for CLI storage). It never
    /// baselines unseen events. Workspaces must configure both receipt roles.
    pub fn import_receipts(&self, legacy_persona: &str) -> Result<usize> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(receipt_import::import(
                &self.storage,
                pile,
                signer,
                legacy_persona,
            ))
        })
    }
    /// One-shot wait. It returns after the first complete news report or timeout.
    /// No permanent process or competing observer is started by constructing Orient.
    pub fn wait(&self, persona: &str, options: &WaitOptions, out: &mut Out<'_>) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(cmd_wait(
                &self.storage,
                pile,
                signer,
                &habits::ConditionPlace::of(&self.storage),
                Some(persona),
                options,
                self.health_max_age,
                self.service_events_collection,
                out,
            ))
        })
    }

    /// Keep one store, input selection and Habit transition baseline alive
    /// across accepted reports. The output sink is the sole delivery boundary:
    /// an error ends the daemon before that report's receipts are committed.
    /// SIGINT/SIGTERM or the optional monotonic timeout ends observation and
    /// returns through the ordinary checked storage-close path. A synchronous
    /// output sink must bound its own execution time.
    pub fn daemon(&self, persona: &str, options: &WaitOptions, out: &mut Out<'_>) -> Result<()> {
        let deadline = options
            .timeout
            .map(|duration| {
                Instant::now()
                    .checked_add(duration)
                    .ok_or_else(|| anyhow!("Orient run-for deadline is out of range"))
            })
            .transpose()?;
        self.daemon_until(
            persona,
            options,
            deadline,
            &super::delivery::OwnerStop::Signals,
            out,
            None,
        )
        .map(drop)
    }

    /// Share one monotonic deadline with the callback, including its backoff.
    pub(crate) fn daemon_until(
        &self,
        persona: &str,
        options: &WaitOptions,
        deadline: Option<Instant>,
        stop: &super::delivery::OwnerStop,
        out: &mut Out<'_>,
        claim: Option<&mut dyn FnMut(&PresentationClaim) -> Result<()>>,
    ) -> Result<super::delivery::OwnerExit> {
        use super::delivery::{OwnerExit, OwnerStop};
        self.storage.scope(|storage| {
            let control = triblespace::core::repo::async_store::AcquiringReadControl::new(deadline);
            let _cancel_guard = match stop {
                OwnerStop::Cancel(cancel) => Some(cancel.attach_control(&control)),
                OwnerStop::Signals => None,
            };
            let stopped_by_cancel =
                || matches!(stop, OwnerStop::Cancel(cancel) if cancel.is_cancelled());
            let map_interruption = |error: anyhow::Error| -> Result<OwnerExit> {
                if stopped_by_cancel() && next::is_cancelled(&error) {
                    return Ok(OwnerExit::Stopped);
                }
                if error.is::<super::delivery::DeliveryDeadline>() {
                    eprintln!("{error}");
                    return Ok(OwnerExit::Deadline);
                }
                if next::is_deadline(&error) {
                    return Ok(OwnerExit::Deadline);
                }
                Err(error)
            };
            // Never set `prepared` in an unbounded daemon loop: every cycle
            // keeps the same cancellation and optional `run_for` deadline.
            let opened = crate::storage::BorrowedStore::open(
                storage.clone(),
                control.clone(),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            );
            let (mut store, signer, runtime) = match opened {
                Ok(opened) => opened,
                Err(error) => return map_interruption(error),
            };
            runtime.block_on(async {
                let stop_fut = async {
                    match stop {
                        OwnerStop::Signals => {
                            #[cfg(unix)]
                            {
                                let mut terminate = tokio::signal::unix::signal(
                                    tokio::signal::unix::SignalKind::terminate(),
                                )?;
                                tokio::select! {
                                    result = tokio::signal::ctrl_c() => result?,
                                    _ = terminate.recv() => {},
                                }
                            }
                            #[cfg(not(unix))]
                            tokio::signal::ctrl_c().await?;
                        }
                        OwnerStop::Cancel(cancel) => cancel.cancelled().await,
                    }
                    control.cancel();
                    Ok::<(), anyhow::Error>(())
                };
                let place = habits::ConditionPlace::of(storage);
                let result = tokio::select! {
                    result = stop_fut => result.map(|()| OwnerExit::Stopped),
                    result = cmd_observe(
                        self.addressed_only,
            storage, &mut store, &signer, &place, Some(persona), options,
                        self.health_max_age, self.service_events_collection, true, deadline, out,
                        claim,
                    ) => result.map(|()| OwnerExit::Deadline),
                };
                match result {
                    Ok(exit) => Ok(exit),
                    Err(error) => map_interruption(error),
                }
            })
        })
    }

    /// The Relations persona a selector names: a 32-hex id as itself, a label
    /// through the resident Relations as `wait` resolves it. Errors when the
    /// label is unknown, ambiguous or its profile payload is not resident.
    pub fn resolve_persona(&self, selector: &str) -> Result<Id> {
        if let Some(id) = Id::from_hex(selector.trim()) {
            return Ok(id);
        }
        self.storage.with_authored(|writer, runtime| {
            let signer = writer.key();
            let pile = writer.store();
            runtime.block_on(async {
                let relations = OrientSource::open(
                    &self.storage,
                    pile,
                    signer,
                    RELATIONS_SCOPE_ID,
                    "Relations",
                )
                .await?;
                let snapshot = pile.snapshot().context("freeze Relations for persona")?;
                let relations = relations.observe(&snapshot)?;
                resolve_resident_persona(relations.view(), &snapshot, selector)
            })
        })
    }

    /// The pile this Orient reads, as it was given.
    pub fn pile_path(&self) -> &Path {
        self.storage.path()
    }
}

use crate::collection_names::{open_configured, open_exact_in, open_workspace_read_as};
use crate::memory_cover::{render_cover_report, CoverOpts};
use crate::out::Out;
use crate::schemas::archive::archive;
use crate::schemas::compass::DEFAULT_SCOPE_ID as GOALS_SCOPE_ID;
use crate::schemas::compass::{board, KIND_GOAL_ID, KIND_NOTE_ID, KIND_STATUS_ID};
use crate::schemas::discord::{discord, DEFAULT_SCOPE_ID as DISCORD_SCOPE_ID};
use crate::schemas::files::file;
use crate::schemas::habit::attrs as habit_attrs;
use crate::schemas::habit::DEFAULT_SCOPE_ID as HABIT_SCOPE_ID;
use crate::schemas::mail::DEFAULT_SCOPE_ID as MAIL_SCOPE_ID;
use crate::schemas::mail::{
    account as mail_account, imported as imported_mail, observation as mail_observation,
    projection as mail_projection, read as mail_read, IMPORT_RECEIVED, KIND_ACCOUNT_CONFIG,
    KIND_IMAP_OBSERVATION, KIND_IMPORTED_OBSERVATION, KIND_PARSED_PROJECTION, KIND_POP_OBSERVATION,
    KIND_READ_OBSERVATION, RECIPE_RFC5322_V1,
};
use crate::schemas::memory::DEFAULT_SCOPE_ID as MEMORY_SCOPE_ID;
use crate::schemas::message::{
    local as local_message, DEFAULT_SCOPE_ID as MESSAGE_SCOPE_ID, KIND_MESSAGE_ID, KIND_READ_ID,
};
use crate::schemas::orient::{presentation, KIND_PRESENTED};
use crate::schemas::quota::DEFAULT_SCOPE_ID as QUOTA_SCOPE_ID;
use crate::schemas::relations::{
    group as relation_group, identity as relation_identity, lifecycle as relation_lifecycle,
    profile as relation_profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_GROUP,
    KIND_GROUP_SNAPSHOT, KIND_IDENTITY_VERDICT, KIND_PERSON_ID, KIND_PERSON_LIFECYCLE,
    KIND_PERSON_PROFILE,
};
use crate::schemas::teams::{teams, DEFAULT_SCOPE_ID as TEAMS_SCOPE_ID};
use crate::schemas::wiki::DEFAULT_SCOPE_ID as KNOWLEDGE_SCOPE_ID;
use crate::storage::FactView;
use crate::storage::FacultySnapshot;
#[cfg(test)]
use crate::storage::{open_store, open_store_as, runtime};
use crate::storage::{read, FactArchive, FacultyAccess, FacultyStore, Storage};
use crate::storage::{Authored, NodeKey};
use crate::{
    clock, discord as discord_model, goals, habits, knowledge as knowledge_model,
    mail as mail_model, message, orient as orient_model, relations, teams as teams_model,
};
use anybytes::{Bytes, View};
use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::SigningKey;
use hifitime::Epoch;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::encodings::succinctarchive::{
    Rank9AcceleratedSuccinctArchiveBlob, SuccinctArchiveBlob,
};
use triblespace::core::collection::lww_register::{LwwIndex, LwwQuery, LwwRegisterBlob};
use triblespace::core::collection::observed_store::{DependencyTracker, ObservedStore};
use triblespace::core::collection::records::CollectionHandle;
#[cfg(test)]
use triblespace::core::collection::Support;
use triblespace::core::collection::{
    AttachedSnapshot, Collection, CollectionEncoding, CollectionRealizationError,
    CollectionRegistrationError, CollectionSnapshotExt, CollectionStoreExt, Cover,
};
use triblespace::core::metadata;
use triblespace::core::query::sortedsliceconstraint::SortedSlice;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::{
    BlobStoreGet, BlobStoreList, CapabilityProofRead, MissingBlob, StoreChanges, StoreDependencies,
    StoreSnapshot,
};
use triblespace::macros::{find, pattern};
use triblespace::prelude::*;

type IntervalValue = Inline<inlineencodings::NsTAIInterval>;

// Temporary, opt-in diagnostics. These retain only existing cover roots and
// report to stderr; they never choose a view or change a retry decision.
fn trace_refresh_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ORIENT_TRACE_REFRESH").is_some_and(|v| v == "1"))
}

fn trace_refresh_line(fields: std::fmt::Arguments<'_>) {
    use std::io::Write;
    // A closed diagnostic pipe must not turn a successful observation into a
    // failed command (or interrupt receipt publication).
    let _ = writeln!(std::io::stderr().lock(), "ORIENT_TRACE_REFRESH {fields}");
}

fn trace_refresh_call<T, E>(
    target: &'static str,
    stage: &'static str,
    operation: impl FnOnce() -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    if !trace_refresh_enabled() {
        return operation();
    }
    let started = Instant::now();
    let result = operation();
    // Attachment/view/query stages are synchronous. In one `wait` command
    // they occur in order inside the enclosing refresh begin/end pair, before
    // ordinary payload acquisition can yield to another health poll.
    trace_refresh_line(format_args!(
        "event=stage target={target:?} stage={stage} elapsed_us={} ok={}",
        started.elapsed().as_micros(),
        result.is_ok(),
    ));
    result
}

struct RefreshProbe {
    id: u64,
    scope: &'static str,
    started: Instant,
}

impl RefreshProbe {
    fn begin(
        scope: &'static str,
        sampled: &FacultySnapshot,
        previous: Option<&FacultySnapshot>,
        pending: Option<&PendingWaitFrame>,
    ) -> Option<Self> {
        if !trace_refresh_enabled() {
            return None;
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let probe = Self {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            scope,
            started: Instant::now(),
        };
        let changes = previous.map(|previous| sampled.changes_since(previous));
        trace_refresh_line(format_args!(
            "event=begin refresh={} scope={} initial={} blobs={:?} records={:?} proofs={:?} wants={:?} pending={:?} exact_missing={}",
            probe.id,
            scope,
            previous.is_none(),
            changes.map(|c| c.contains(StoreChanges::BLOBS)),
            changes.map(|c| c.contains(StoreChanges::COLLECTION_RECORDS)),
            changes.map(|c| c.contains(StoreChanges::CAPABILITY_PROOFS)),
            changes.map(|c| c.contains(StoreChanges::WANTS)),
            pending.map(|p| p.reason),
            pending.is_some_and(|p| p.missing.is_some()),
        ));
        Some(probe)
    }

    fn finish(&self, outcome: &'static str) {
        trace_refresh_line(format_args!(
            "event=end refresh={} scope={} outcome={} elapsed_us={}",
            self.id,
            self.scope,
            outcome,
            self.started.elapsed().as_micros(),
        ));
    }

    fn cover<E: CollectionEncoding>(
        &self,
        target: &'static str,
        previous: Option<&Cover<E>>,
        cover: &Cover<E>,
    ) {
        trace_refresh_line(format_args!(
            "event=target refresh={} scope={} target={target:?} cover_equal={:?} cover_before={:?} cover_after={}",
            self.id,
            self.scope,
            previous.map(|old| old == cover),
            previous.map(|old| old.len()),
            cover.len(),
        ));
    }

    fn fact(&self, target: &'static str, previous: Option<&OrientFact>, current: &OrientFact) {
        self.cover(
            target,
            previous.map(|old| old.collection.cover()),
            current.collection.cover(),
        );
    }

    fn ordinary(&self, previous: Option<&OrientObservation>, current: &OrientObservation) {
        for (target, old, new) in [
            (
                "Message",
                previous.map(|p| &p.facts.messages),
                &current.facts.messages,
            ),
            ("Mail", previous.map(|p| &p.facts.mail), &current.facts.mail),
            (
                "Teams",
                previous.map(|p| &p.facts.teams),
                &current.facts.teams,
            ),
            (
                "Discord",
                previous.map(|p| &p.facts.discord),
                &current.facts.discord,
            ),
            (
                "Goals",
                previous.map(|p| &p.facts.goals),
                &current.facts.goals,
            ),
            (
                "Relations",
                previous.map(|p| &p.facts.relations),
                &current.facts.relations,
            ),
        ] {
            self.fact(target, old, new);
        }
        if let Some(habits) = &current.facts.habits {
            self.fact(
                "Habit",
                previous.and_then(|p| p.facts.habits.as_ref()),
                habits,
            );
        }
        self.cover(
            "Orient receipts",
            previous.map(|p| p.facts.presentations.collection.cover()),
            current.facts.presentations.collection.cover(),
        );
        self.cover(
            "Goals status",
            previous.map(|p| p.goals_status_collection.cover()),
            current.goals_status_collection.cover(),
        );
    }

    fn frame(&self, previous: Option<&OrientObservation>, result: &Result<Option<WaitFrameLoad>>) {
        // Initial pending attempts have no comparison baseline. Later pending
        // frames compare to the last ready observation, not to one another;
        // never clone their prepared queries just for this diagnostic.
        trace_refresh_line(format_args!(
            "event=baseline refresh={} scope={} baseline={}",
            self.id,
            self.scope,
            if previous.is_some() {
                "last_ready"
            } else {
                "absent"
            },
        ));
        let outcome = match result {
            Ok(Some(WaitFrameLoad::Retained(_))) => "retained",
            Ok(Some(WaitFrameLoad::Ready(frame))) => {
                self.ordinary(previous, &frame.observation);
                "ready"
            }
            Ok(Some(WaitFrameLoad::Pending(pending))) => {
                if let Some(observation) = &pending.observation {
                    self.ordinary(previous, observation);
                }
                trace_refresh_line(format_args!(
                    "event=pending refresh={} scope={} reason={:?} observation={} exact_missing={}",
                    self.id,
                    self.scope,
                    pending.reason,
                    pending.observation.is_some(),
                    pending.missing.is_some(),
                ));
                "pending"
            }
            Ok(None) => "health_deadline",
            Err(_) => "error",
        };
        self.finish(outcome);
    }
}

/// The lower bound of an interval in TAI nanoseconds, if the value decodes.
///
/// Queries are types: a stored value that does not decode as an interval (an
/// inverted pair) is not a time this reader can order by, so every caller
/// skips the row that carries it. It must never panic a watcher.
fn interval_key(interval: IntervalValue) -> Option<i128> {
    let (lower, _): (i128, i128) = interval.try_from_inline().ok()?;
    Some(lower)
}

/// The current instant as an interval key; a freshly minted point always
/// decodes.
fn now_key() -> Result<i128> {
    interval_key(clock::point_now()?)
        .ok_or_else(|| anyhow!("the clock minted an inverted interval"))
}

fn epoch_seconds(epoch: Epoch) -> i64 {
    (epoch.to_tai_duration().total_nanoseconds() / 1_000_000_000) as i64
}

/// The earlier of two optional deadlines.
fn earliest(left: Option<Epoch>, right: Option<Epoch>) -> Option<Epoch> {
    match (left, right) {
        (Some(left), Some(right)) => Some(if left <= right { left } else { right }),
        (left, right) => left.or(right),
    }
}

/// The wall-clock second at which a cooling habit in `seen` can next fall due.
fn habit_deadline(seen: &Option<HabitObservation>) -> Option<Epoch> {
    seen.as_ref()
        .and_then(|seen| seen.next_cooldown_at)
        .map(|secs| Epoch::from_tai_seconds(secs as f64))
}

// Presentation history survives a temporarily unreadable initial frame in a
// daemon. Its clock does not: only currently readable Habit inputs may impose
// a deadline on a payload retry. One-shot waiting keeps its original policy.
fn pending_habit_deadline(
    continuous: bool,
    readable: Option<&HabitObservation>,
    seen: &Option<HabitObservation>,
) -> Option<Epoch> {
    if continuous {
        readable
            .and_then(|habits| habits.next_cooldown_at)
            .map(|secs| Epoch::from_tai_seconds(secs as f64))
    } else {
        habit_deadline(seen)
    }
}

fn invalidate_pending_habit_context(continuous: bool, seen: &mut Option<HabitObservation>) {
    if !continuous {
        *seen = None;
    }
}

fn format_age(now_key: i128, past_key: i128) -> String {
    let delta_ns = now_key.saturating_sub(past_key);
    let delta_s = (delta_ns / 1_000_000_000).max(0) as i64;
    if delta_s < 60 {
        format!("{delta_s}s")
    } else if delta_s < 60 * 60 {
        format!("{}m", delta_s / 60)
    } else if delta_s < 60 * 60 * 24 {
        format!("{}h", delta_s / (60 * 60))
    } else {
        format!("{}d", delta_s / (60 * 60 * 24))
    }
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn entity_tags(query: &OrientQuery<'_>, entity_id: Id) -> Result<Vec<String>> {
    let mut tags: Vec<String> = find!(
        tag: goals::TextHandle,
        pattern!(query.goals, [{ entity_id @ board::tag: ?tag }])
    )
    .map(|tag| read_utf8(&query.payloads, tag, "Goals tag"))
    .collect::<Result<_>>()?;
    tags.sort();
    tags.dedup();
    Ok(tags)
}

fn matching_goal_tag_handles(
    query: &OrientQuery<'_>,
    own_identities: &HashSet<Id>,
    assignment_keys: &HashSet<String>,
    addressees: &HashSet<Id>,
) -> Result<Vec<goals::TextHandle>> {
    let space = query.goals;
    let mut distinct: BTreeSet<goals::TextHandle> = find!(
        tag: goals::TextHandle,
        pattern!(space, [{ _?e @ metadata::tag: &KIND_GOAL_ID, board::tag: ?tag }])
    )
    .collect();
    distinct.extend(find!(
        tag: goals::TextHandle,
        pattern!(space, [{ _?e @ metadata::tag: &KIND_NOTE_ID, board::tag: ?tag }])
    ));
    let mut matching = Vec::new();
    for handle in distinct {
        match read_utf8(&query.payloads, handle, "Goals tag") {
            Ok(text) => {
                if assignment_keys.contains(&text.to_ascii_lowercase()) {
                    matching.push(handle);
                }
            }
            Err(err) => {
                let on_goal = exists!(pattern!(space, [{ _?g @
                    metadata::tag: &KIND_GOAL_ID,
                    board::tag: &handle,
                }]));
                if on_goal {
                    return Err(err);
                }
                let on_unmentioned_foreign_note = find!(
                    note_id: Id,
                    pattern!(space, [
                        {
                            ?note_id @
                            metadata::tag: &KIND_NOTE_ID,
                            board::tag: &handle,
                            board::task: _?goal_id,
                            board::note: _?body,
                        },
                        { _?goal_id @ metadata::tag: &KIND_GOAL_ID },
                    ])
                )
                .any(|note_id| {
                    let own_note = exists!((by: Id), and!(
                        own_identities.has(by),
                        pattern!(space, [{ note_id @ board::by: ?by }])
                    ));
                    if own_note {
                        return false;
                    }
                    let mentioned = exists!((target: Id), and!(
                        addressees.has(target),
                        pattern!(space, [{ note_id @ board::mention: ?target }])
                    ));
                    !mentioned
                });
                if on_unmentioned_foreign_note {
                    return Err(err);
                }
            }
        }
    }
    matching.sort_unstable();
    matching.dedup();
    Ok(matching)
}

/// Foreign or unattributed notes this persona should hear about, each with
/// its goal and whether the note mentions the persona.
///
/// A note is visible when an `@mention` on it names one of `addressees` (the
/// persona's settled identities and the groups they belong to), when it
/// carries one of the persona's own labels as a tag, or when its goal is
/// assigned to the persona. The persona's own notes never are.
fn visible_notes(
    query: &OrientQuery<'_>,
    own_identities: &HashSet<Id>,
    matching_tag_handles: &[goals::TextHandle],
    addressees: &HashSet<Id>,
    assigned_goals: &HashSet<Id>,
) -> Result<BTreeMap<Id, (Id, bool)>> {
    let space = query.goals;
    let own_notes: HashSet<Id> = if own_identities.is_empty() {
        HashSet::new()
    } else {
        find!(
            note_id: Id,
            temp!((by), and!(
                own_identities.has(by),
                pattern!(space, [{ ?note_id @
                    metadata::tag: &KIND_NOTE_ID,
                    board::by: ?by,
                }])
            ))
        )
        .collect()
    };
    let mut notes = BTreeMap::new();
    if !addressees.is_empty() {
        for (note_id, goal_id) in find!(
            (note_id: Id, goal_id: Id),
            temp!((target), and!(
                addressees.has(target),
                pattern!(space, [
                    {
                        ?note_id @
                        metadata::tag: &KIND_NOTE_ID,
                        board::mention: ?target,
                        board::task: ?goal_id,
                        board::note: _?body,
                    },
                    { ?goal_id @ metadata::tag: &KIND_GOAL_ID },
                ])
            ))
        ) {
            if !own_notes.contains(&note_id) {
                insert_note_goal(&mut notes, note_id, goal_id, true);
            }
        }
    }
    if !matching_tag_handles.is_empty() {
        for (note_id, goal_id) in find!(
            (note_id: Id, goal_id: Id),
            temp!((tag), and!(
                SortedSlice::new_unchecked(matching_tag_handles).has(tag),
                pattern!(space, [
                    {
                        ?note_id @
                        metadata::tag: &KIND_NOTE_ID,
                        board::tag: ?tag,
                        board::task: ?goal_id,
                        board::note: _?body,
                    },
                    { ?goal_id @ metadata::tag: &KIND_GOAL_ID },
                ])
            ))
        ) {
            if !own_notes.contains(&note_id) {
                insert_note_goal(&mut notes, note_id, goal_id, false);
            }
        }
    }
    if !assigned_goals.is_empty() {
        for (note_id, goal_id) in find!(
            (note_id: Id, goal_id: Id),
            and!(
                assigned_goals.has(goal_id),
                pattern!(space, [
                    {
                        ?note_id @
                        metadata::tag: &KIND_NOTE_ID,
                        board::task: ?goal_id,
                        board::note: _?body,
                    },
                    { ?goal_id @ metadata::tag: &KIND_GOAL_ID },
                ])
            )
        ) {
            if !own_notes.contains(&note_id) {
                insert_note_goal(&mut notes, note_id, goal_id, false);
            }
        }
    }
    Ok(notes)
}

/// Diagnostic context for one registration, without erasing its error variants.
#[derive(Debug)]
struct OrientRegistrationError<E> {
    label: &'static str,
    projection: &'static str,
    cause: CollectionRegistrationError<E>,
}

impl<E: std::fmt::Display> std::fmt::Display for OrientRegistrationError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "register {} {} collection: {}",
            self.label, self.projection, self.cause
        )
    }
}
impl<E: std::error::Error + 'static> std::error::Error for OrientRegistrationError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Diagnostic context for one maintenance step, without erasing its typed
/// cause: Next has to recognise its own cancellation beneath exactly this.
#[derive(Debug)]
struct OrientMaintenanceError {
    label: &'static str,
    projection: &'static str,
    cause: CollectionRealizationError,
}

impl std::fmt::Display for OrientMaintenanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "maintain {} {}", self.label, self.projection)
    }
}
impl std::error::Error for OrientMaintenanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// One Orient input's authored collection and explicit query projections.
#[derive(Clone, Copy)]
struct OrientSource {
    source: Collection<SimpleArchive>,
    succinct: Collection<SuccinctArchiveBlob>,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
    label: &'static str,
}

impl OrientSource {
    async fn open(
        routing: &Storage,
        pile: &mut impl FacultyAccess,
        signer: &NodeKey,
        scope: Id,
        label: &'static str,
    ) -> Result<Self> {
        let node = signer.id();
        let explicit = routing.collection_routes().is_some();
        let source = if let Some(handle) = routing.collection_handle(scope)? {
            let snapshot = pile.snapshot()?;
            read(pile, &snapshot, |reader| {
                if explicit {
                    open_workspace_read_as(reader, &node, handle)
                } else {
                    open_exact_in(reader, scope, handle)
                }
            })
            .await?
        } else {
            match signer {
                NodeKey::Legacy(key) => open_configured(pile, scope, key.verifying_key())?,
                NodeKey::Keyed(key) => {
                    Storage::register_keyed_private(pile, scope, key.public_key())?
                }
            }
        };
        Self::register(pile, source, label)
    }

    fn register<S>(
        pile: &mut S,
        source: Collection<SimpleArchive>,
        label: &'static str,
    ) -> Result<Self>
    where
        S: FacultyAccess,
        S::Snapshot: BlobStoreGet + CapabilityProofRead,
    {
        let succinct =
            pile.attach(source, simple_to_succinct())
                .map_err(|cause| OrientRegistrationError {
                    label,
                    projection: "Succinct",
                    cause,
                })?;
        #[cfg(test)]
        pile.before_orient_rank9_registration(label)?;
        let rank9 = pile
            .attach(source, raw_to_rank9(succinct))
            .map_err(|cause| OrientRegistrationError {
                label,
                projection: "Rank9",
                cause,
            })?;
        Ok(Self {
            source,
            succinct,
            rank9,
            label,
        })
    }

    /// Carry the source and attach what the carry leaves, Succinct first,
    /// before selecting the immutable query views. Attached collections need
    /// no WRITE: the store is opened as this signer, whose ATTACHes are the ones
    /// believed. A foundation left unattached remains pending in the read.
    async fn maintain(&self, pile: &mut impl FacultyAccess, signer: &SigningKey) -> Result<()> {
        #[cfg(test)]
        pile.before_orient_maintenance(self.label, "maintain Succinct")?;
        crate::storage::tolerate_own_lag(pile.maintain_attached(self.succinct, signer).await)
            .map_err(|cause| OrientMaintenanceError {
                label: self.label,
                projection: "Succinct collection",
                cause,
            })?;
        #[cfg(test)]
        pile.before_orient_maintenance(self.label, "maintain Rank9")?;
        crate::storage::tolerate_own_lag(pile.maintain_attached(self.rank9, signer).await)
            .map_err(|cause| OrientMaintenanceError {
                label: self.label,
                projection: "Rank9 collection",
                cause,
            })?;
        Ok(())
    }

    fn observe(&self, snapshot: &FacultySnapshot) -> Result<OrientFact> {
        let collection = trace_refresh_call(self.label, "attach", || snapshot.attached(self.rank9))
            .with_context(|| format!("observe resident {} Rank9 projection", self.label))?;
        let view = trace_refresh_call(self.label, "view", || {
            crate::storage::attached_facts(&collection)
        })
        .with_context(|| format!("read resident {} Rank9 projection", self.label))?;
        Ok(OrientFact {
            collection,
            view,
            has_unread: false,
        })
    }
}

/// Receipt facts, projected the same way every other Orient input is.
/// The signing key is the observer's identity; routing aliases are not authority.
///
/// This used to derive an `EntityIdSetBlob` over `presentation::event`, and a
/// set of ids can answer exactly one question: is THIS id present. Every
/// caller therefore had to COMPUTE an id in order to ask -- which is the
/// hash-join the substrate rules forbid, and it forced a presented occurrence
/// to have a derived identity whether or not it had any business having one.
/// A habit's due event has none: it is an intention and an instant. Projecting
/// receipts as an ordinary Rank9 fact archive lets each caller JOIN on whatever
/// actually identifies its occurrence, so nothing has to be named to be found.
struct ReceiptSource {
    source: Collection<SimpleArchive>,
    succinct: Collection<SuccinctArchiveBlob>,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
}

impl ReceiptSource {
    async fn open(
        routing: &Storage,
        pile: &mut impl FacultyAccess,
        signer: &NodeKey,
    ) -> Result<Self> {
        if routing.collection_routes().is_none() {
            return Self::register(pile, signer);
        }
        let source = OrientSource::open(
            routing,
            pile,
            signer,
            crate::schemas::orient::RECEIPTS_SCOPE_ID,
            "Orient receipts",
        )
        .await?;
        Ok(Self {
            source: source.source,
            succinct: source.succinct,
            rank9: source.rank9,
        })
    }

    /// The standalone CLI retains its signer-owned receipt collection.
    /// Explicit workspaces reach their exact receipt root through `open`.
    fn register<S: CollectionStoreExt>(pile: &mut S, signer: &NodeKey) -> Result<Self> {
        let source = match signer {
            NodeKey::Legacy(key) => pile.collection(
                crate::schemas::orient::RECEIPT_COLLECTION_NAME,
                crate::collection_names::private_policy(key.verifying_key()),
            )?,
            NodeKey::Keyed(key) => Storage::register_keyed_private(
                pile,
                crate::schemas::orient::RECEIPTS_SCOPE_ID,
                key.public_key(),
            )?,
        };
        let succinct = pile.attach(source, simple_to_succinct())?;
        let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
        Ok(Self {
            source,
            succinct,
            rank9,
        })
    }

    fn observe(&self, snapshot: &FacultySnapshot) -> Result<ReceiptObservation> {
        let collection = trace_refresh_call("Orient receipts", "attach", || {
            snapshot.attached(self.rank9)
        })?;
        let view = trace_refresh_call("Orient receipts", "view", || {
            crate::storage::attached_facts(&collection)
        })?;
        Ok(ReceiptObservation { collection, view })
    }

    /// Attach the receipt source's frontier into its projection, as the
    /// host's maintainer does. Orient's readers never call this: a receipt's
    /// writer ensures the projection as it commits ([`save_presentations`]).
    /// Explicit receipt import and fixtures standing in for the maintainer do.
    async fn maintain<S>(&self, pile: &mut S, signer: &SigningKey) -> Result<()>
    where
        S: triblespace::core::repo::Store
            + triblespace::core::repo::async_store::AsyncBlobStoreAcquire
            + Send,
    {
        // Both, in order: Rank9 is built from the Succinct attachment of the
        // same node, so the Succinct one comes first.
        crate::storage::tolerate_own_lag(pile.maintain_attached(self.succinct, signer).await)
            .context("maintain Orient receipt Succinct collection")?;
        crate::storage::tolerate_own_lag(pile.maintain_attached(self.rank9, signer).await)
            .context("maintain Orient receipt Rank9 collection")?;
        Ok(())
    }
}

#[derive(Clone)]
struct ReceiptObservation {
    collection: AttachedSnapshot<FacultySnapshot, Rank9AcceleratedSuccinctArchiveBlob>,
    view: FactArchive,
}

impl ReceiptObservation {
    fn view(&self) -> &FactArchive {
        &self.view
    }

    /// Whether any receipt, for any recipient, names this event.
    #[cfg(test)]
    fn contains(&self, event: Id) -> bool {
        exists!(pattern!(&self.view, [{ _?receipt @ presentation::event: &event }]))
    }

    /// Every event id this signer holds a receipt for.
    #[cfg(test)]
    fn presented_events(&self) -> BTreeSet<Id> {
        find!(
            event: Id,
            pattern!(&self.view, [{ _?receipt @ presentation::event: ?event }])
        )
        .collect()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        !exists!(pattern!(&self.view, [{ _?receipt @
            metadata::tag: &crate::schemas::orient::KIND_PRESENTED,
        }]))
    }

    fn is_current(&self, snapshot: &FacultySnapshot) -> bool {
        self.collection.is_current(snapshot)
    }
}

struct OrientSources {
    claimed: bool,
    addressed_only: bool,
    messages: OrientSource,
    mail: OrientSource,
    teams: OrientSource,
    discord: OrientSource,
    goals: OrientSource,
    relations: OrientSource,
    habits: Option<OrientSource>,
    presentations: ReceiptSource,
    goals_status: Collection<LwwRegisterBlob>,
    #[cfg(test)]
    observations: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    refreshed_targets: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    selection_hold: Option<std::sync::Arc<SelectionHold>>,
}

impl OrientSources {
    async fn open(
        routing: &Storage,
        pile: &mut impl FacultyAccess,
        signer: &NodeKey,
        habits: impl Into<HabitSelection>,
    ) -> Result<Self> {
        let messages =
            OrientSource::open(routing, pile, signer, MESSAGE_SCOPE_ID, "Message").await?;
        let mail = OrientSource::open(routing, pile, signer, MAIL_SCOPE_ID, "Mail").await?;
        let teams = OrientSource::open(routing, pile, signer, TEAMS_SCOPE_ID, "Teams").await?;
        let discord =
            OrientSource::open(routing, pile, signer, DISCORD_SCOPE_ID, "Discord").await?;
        let goals = OrientSource::open(routing, pile, signer, GOALS_SCOPE_ID, "Goals").await?;
        let relations =
            OrientSource::open(routing, pile, signer, RELATIONS_SCOPE_ID, "Relations").await?;
        let habits = match habits.into() {
            HabitSelection::None => None,
            HabitSelection::Routed => {
                Some(OrientSource::open(routing, pile, signer, HABIT_SCOPE_ID, "Habit").await?)
            }
            HabitSelection::Root(root) => {
                let habits =
                    OrientSource::open(routing, pile, signer, HABIT_SCOPE_ID, "Habit").await?;
                if habits.source.handle() == root {
                    Some(habits)
                } else {
                    // Opening reads; nothing has run. A root the host did
                    // not trust is never evaluated.
                    eprintln!(
                        "ALERT orient: the routed Habit source {} is not the trusted habit root {}; no habit is evaluated",
                        hex::encode(habits.source.handle().raw),
                        hex::encode(root.raw)
                    );
                    None
                }
            }
        };
        let presentations = ReceiptSource::open(routing, pile, signer).await?;
        #[cfg(test)]
        pile.before_orient_status_registration()?;
        let goals_status =
            goals::status_register_for_source(pile, goals.source).map_err(|cause| {
                OrientRegistrationError {
                    label: "Goals",
                    projection: "status register",
                    cause,
                }
            })?;
        Ok(Self {
            claimed: false,
            addressed_only: false,
            messages,
            mail,
            teams,
            discord,
            goals,
            relations,
            habits,
            presentations,
            goals_status,
            #[cfg(test)]
            observations: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            refreshed_targets: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            selection_hold: None,
        })
    }
}

#[derive(Clone)]
struct OrientFact {
    collection: AttachedSnapshot<FacultySnapshot, Rank9AcceleratedSuccinctArchiveBlob>,
    view: FactArchive,
    has_unread: bool,
}

impl OrientFact {
    #[cfg(test)]
    fn support(&self) -> &Support<SimpleArchive> {
        self.collection.support()
    }

    fn is_current(&self, snapshot: &FacultySnapshot) -> bool {
        self.collection.is_current(snapshot)
    }

    fn is_reusable(&self, snapshot: &FacultySnapshot) -> bool {
        !self.has_unread && self.is_current(snapshot)
    }

    fn view(&self) -> &FactArchive {
        &self.view
    }
}

#[derive(Clone)]
struct OrientFacts {
    messages: OrientFact,
    mail: OrientFact,
    teams: OrientFact,
    discord: OrientFact,
    goals: OrientFact,
    relations: OrientFact,
    habits: Option<OrientFact>,
    presentations: ReceiptObservation,
}

/// Ephemeral per-source projection of immutable Rank9 fact views carried across
/// refreshes when a source's `OrientFact` is reused unchanged. Not a shadow
/// model: every slice is invalidated the instant any input collection it read
/// changes, and its payload blob dependencies are merged back into the new
/// observation's `DependencyTracker`.
#[derive(Clone)]
struct CachedAttentionSlice {
    events: std::sync::Arc<Vec<AttentionEvent>>,
    payloads: std::sync::Arc<StoreDependencies>,
}

#[derive(Clone)]
struct CachedAttention {
    persona: Id,
    addressed_only: bool,
    messages: Option<CachedAttentionSlice>,
    mail: Option<CachedAttentionSlice>,
    teams: Option<CachedAttentionSlice>,
    discord: Option<CachedAttentionSlice>,
    goals: Option<CachedAttentionSlice>,
}

impl CachedAttention {
    fn new(persona: Id, addressed_only: bool) -> Self {
        Self {
            persona,
            addressed_only,
            messages: None,
            mail: None,
            teams: None,
            discord: None,
            goals: None,
        }
    }
}

/// Reusable already-attached target views from the preceding observation.
/// Cloning each field only bumps `Arc`/PATCH refcounts, letting a refresh
/// re-attach and decode only the collections whose inputs actually changed.
struct PreviousObservation {
    facts: OrientFacts,
    goals_status: LwwQuery,
    goals_status_collection: AttachedSnapshot<FacultySnapshot, LwwRegisterBlob>,
    attention: Option<CachedAttention>,
}

impl PreviousObservation {
    fn from_observation(observation: &OrientObservation) -> Self {
        Self {
            facts: observation.facts.clone(),
            goals_status: observation.goals_status.clone(),
            goals_status_collection: observation.goals_status_collection.clone(),
            attention: observation.attention.clone(),
        }
    }
}

/// One coherent semantic observation. Each source stays in its own resident
/// target collection and Rank9 query view; shared vocabulary never turns those
/// authority boundaries into an accidental global fact union.
struct OrientObservation {
    addressed_only: bool,
    /// Resident payload reader for the selected observation.
    /// Exact acquisition may advance its blob residency without
    /// changing any selected fact view, support, or authorization boundary.
    snapshot: FacultySnapshot,
    /// Every payload this observation renders -- message bodies, titles,
    /// subjects, habit scripts -- consulted through a reader that records the
    /// handle, present or not. A payload that lands after the envelope is then
    /// an arrival this observation depends on, and the sweep refreshes it.
    /// Read through the raw snapshot instead and it never would: the fact
    /// views only ever depend on records in their own lineage.
    payloads: DependencyTracker,
    facts: OrientFacts,
    goals_status: LwwQuery,
    goals_status_collection: AttachedSnapshot<FacultySnapshot, LwwRegisterBlob>,
    attention: Option<CachedAttention>,
    /// What this observation could not load
    /// ([`crate::storage::unread_foundations_note`]): every answer it gives
    /// is over what is here, and these say what that omits.
    notes: Vec<String>,
}

impl OrientObservation {
    fn is_current(&self, snapshot: &FacultySnapshot) -> bool {
        [
            &self.facts.messages,
            &self.facts.mail,
            &self.facts.teams,
            &self.facts.discord,
            &self.facts.goals,
            &self.facts.relations,
        ]
        .into_iter()
        .all(|fact| fact.is_current(snapshot))
            && self
                .facts
                .habits
                .as_ref()
                .is_none_or(|fact| fact.is_current(snapshot))
            && self.facts.presentations.is_current(snapshot)
            && self.goals_status_collection.is_current(snapshot)
            && StoreSnapshot::changes_for(
                snapshot,
                &self.snapshot,
                &self
                    .payloads
                    .lock()
                    .expect("payload read-set is not poisoned"),
            ) == StoreChanges::NONE
    }

    fn query<'a>(&'a self, snapshot: &'a FacultySnapshot) -> OrientQuery<'a> {
        OrientQuery {
            addressed_only: self.addressed_only,
            messages: self.facts.messages.view(),
            mail: self.facts.mail.view(),
            teams: self.facts.teams.view(),
            discord: self.facts.discord.view(),
            goals: self.facts.goals.view(),
            relations: self.facts.relations.view(),
            habits: self.facts.habits.as_ref().map(OrientFact::view),
            presentations: self.facts.presentations.view(),
            goals_status: &self.goals_status,
            payloads: ObservedStore::with_tracker(
                snapshot.clone(),
                std::sync::Arc::clone(&self.payloads),
            ),
        }
    }
}

/// The host maintainer's pass over Orient's inputs, for fixtures that stand
/// in for it. Orient itself never maintains what it reads: writers ensure
/// their derived views and the host's maintainer attaches the rest.
#[cfg(test)]
async fn maintain_inputs(
    pile: &mut impl FacultyAccess,
    signer: &SigningKey,
    sources: &OrientSources,
) -> Result<()> {
    for source in [
        Some(&sources.messages),
        Some(&sources.mail),
        Some(&sources.teams),
        Some(&sources.discord),
        Some(&sources.goals),
        Some(&sources.relations),
        sources.habits.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        source.maintain(pile, signer).await?;
    }
    #[cfg(test)]
    pile.before_orient_maintenance("Goals status", "maintain register")?;
    crate::storage::tolerate_own_lag(pile.maintain_attached(sources.goals_status, signer).await)
        .map_err(|cause| OrientMaintenanceError {
            label: "Goals",
            projection: "status register",
            cause,
        })?;
    Ok(())
}

#[cfg(test)]
async fn maintain_sources(
    pile: &mut impl FacultyAccess,
    signer: &SigningKey,
    sources: &OrientSources,
) -> Result<()> {
    maintain_inputs(pile, signer, sources).await?;
    sources.presentations.maintain(pile, signer).await
}

/// Read every target collection as it actually exists at one immutable store
/// boundary. Application evaluation time is supplied separately; this function
/// performs no writes and reads no clock.
#[cfg(test)]
fn observe_sources(
    snapshot: FacultySnapshot,
    sources: &OrientSources,
) -> Result<OrientObservation> {
    let messages = sources.messages.observe(&snapshot)?;
    let mail = sources.mail.observe(&snapshot)?;
    let teams = sources.teams.observe(&snapshot)?;
    let discord = sources.discord.observe(&snapshot)?;
    let goals = sources.goals.observe(&snapshot)?;
    let relations = sources.relations.observe(&snapshot)?;
    let habits = sources
        .habits
        .as_ref()
        .map(|source| source.observe(&snapshot))
        .transpose()?;
    let presentations = sources.presentations.observe(&snapshot)?;
    // Positive known-winner membership uses the stored status cover. It may
    // lag the fact cover; this passive test helper never builds the residual.
    let status_collection = trace_refresh_call("Goals status", "attach", || {
        snapshot.attached(sources.goals_status)
    })
    .map_err(|error| anyhow!("observe Goals status register: {error}"))?;
    let status_index = trace_refresh_call("Goals status", "view", || {
        status_collection.view::<LwwIndex>()
    })
    .map_err(|error| anyhow!("read Goals status register: {error}"))?;
    let goals_status = trace_refresh_call("Goals status", "query", || status_index.query())
        .map_err(|error| anyhow!("prepare Goals status register query: {error}"))?;
    Ok(OrientObservation {
        addressed_only: sources.addressed_only,
        snapshot,
        payloads: DependencyTracker::default(),
        facts: OrientFacts {
            messages,
            mail,
            teams,
            discord,
            goals,
            relations,
            habits,
            presentations,
        },
        goals_status,
        goals_status_collection: status_collection,
        attention: None,
        notes: Vec::new(),
    })
}

/// Observe the resident targets at the caller's exact immutable boundary.
/// Receipt projection lag may repeat an event; it never blocks an observation.
#[cfg(test)]
fn observe_snapshot(
    snapshot: FacultySnapshot,
    sources: &OrientSources,
) -> Result<OrientObservation> {
    #[cfg(test)]
    sources
        .observations
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    observe_sources(snapshot, sources)
}

#[cfg(test)]
fn observe_current_sources(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
) -> Result<OrientObservation> {
    let snapshot = pile
        .snapshot()
        .map_err(|error| anyhow!("freeze shared Orient native store snapshot: {error}"))?;
    observe_snapshot(snapshot, sources)
}

/// Select foreground observations against frozen records and proof evidence,
/// acquiring exact authority bytes before the coverage fold. Only the reader
/// wrapper is stripped afterward: selected cover/support/dependencies survive
/// unchanged, and later arrival cannot introduce another record or proof.
async fn observe_snapshot_acquiring(
    snapshot: FacultySnapshot,
    sources: &OrientSources,
    receipts: bool,
) -> Result<OrientObservation> {
    observe_snapshot_acquiring_seeded(snapshot, sources, receipts, None).await
}

async fn observe_snapshot_acquiring_seeded(
    snapshot: FacultySnapshot,
    sources: &OrientSources,
    receipts: bool,
    seed_fact: Option<(CollectionHandle, OrientFact)>,
) -> Result<OrientObservation> {
    start_observation(snapshot, sources, receipts, None, None, seed_fact)
        .await
        .context("join frozen Orient input selection")?
}

fn start_observation(
    snapshot: FacultySnapshot,
    sources: &OrientSources,
    receipts: bool,
    previous: Option<PreviousObservation>,
    control: Option<triblespace::core::repo::async_store::AcquiringReadControl>,
    seed_fact: Option<(CollectionHandle, OrientFact)>,
) -> tokio::task::JoinHandle<Result<OrientObservation>> {
    #[cfg(test)]
    sources
        .observations
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    let refreshed_targets = std::sync::Arc::clone(&sources.refreshed_targets);
    let addressed_only = sources.addressed_only;
    let fact_sources = [
        sources.messages,
        sources.mail,
        sources.teams,
        sources.discord,
        sources.goals,
        sources.relations,
    ];
    let habits = sources.habits;
    let receipts_target = sources.presentations.rank9;
    let status_target = sources.goals_status;
    let runtime = tokio::runtime::Handle::current();
    #[cfg(test)]
    let hold = sources.selection_hold.clone();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hold) = &hold {
            hold.enter();
        }
        let mut reader = crate::storage::AcquiringReader::with_handle(snapshot.clone(), runtime);
        if let Some(control) = &control {
            reader = reader.with_control(control.clone());
        }
        // Each source reads its stored cover: a foundation without a usable
        // attachment is named in the observation's notes. A later stored ATTACH
        // can expose it on reobservation. Receipts are per event, so nothing held only there is
        // receipted meanwhile: it is news when it can be read.
        let unread = std::cell::RefCell::new(Vec::<(
            &'static str,
            triblespace::core::collection::Support<SimpleArchive>,
        )>::new());
        // Ephemeral per-snapshot deduplication so roles sharing one unified
        // collection (e.g. `D_private`) attach and materialize its Rank9 view once.
        let rank9_cache = std::cell::RefCell::new(BTreeMap::<
            CollectionHandle,
            (
                OrientFact,
                Option<triblespace::core::collection::Support<SimpleArchive>>,
            ),
        >::new());
        if let Some((handle, fact)) = seed_fact {
            if fact.is_reusable(&snapshot) {
                rank9_cache.borrow_mut().insert(handle, (fact, None));
            }
        }
        // The stage lines are the refresh probe's evidence of which targets a
        // refresh attached again; the acquiring reader must keep emitting them.
        let observe =
            |source: OrientSource, previous: Option<OrientFact>| -> Result<(OrientFact, bool)> {
                if let Some(control) = &control {
                    control.check()?;
                }
                if let Some(prev) = previous.filter(|prev| prev.is_reusable(&snapshot)) {
                    return Ok((prev, true));
                }
                let key = source.rank9.handle();
                if let Some((cached, missing)) = rank9_cache.borrow().get(&key) {
                    if let Some(missing) = missing {
                        unread.borrow_mut().push((source.label, missing.clone()));
                    }
                    return Ok((cached.clone(), false));
                }
                #[cfg(test)]
                refreshed_targets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let collection = trace_refresh_call(source.label, "attach", || {
                    reader.attached_acquiring(source.rank9)
                })?;
                let (view, missing) = trace_refresh_call(source.label, "view", || {
                    crate::storage::acquire_attached_facts_read(&collection)
                })?
                .into_parts();
                let has_unread = !missing.is_empty();
                let missing_opt = if has_unread {
                    unread.borrow_mut().push((source.label, missing.clone()));
                    Some(missing)
                } else {
                    None
                };
                let fact = OrientFact {
                    collection: collection.into_frozen(),
                    view,
                    has_unread,
                };
                rank9_cache
                    .borrow_mut()
                    .insert(key, (fact.clone(), missing_opt));
                Ok((fact, false))
            };
        let (
            prev_messages,
            prev_mail,
            prev_teams,
            prev_discord,
            prev_goals,
            prev_relations,
            prev_habits,
            prev_presentations,
            prev_goals_status,
            prev_attention,
        ) = match previous {
            Some(prev) => (
                Some(prev.facts.messages),
                Some(prev.facts.mail),
                Some(prev.facts.teams),
                Some(prev.facts.discord),
                Some(prev.facts.goals),
                Some(prev.facts.relations),
                prev.facts.habits,
                Some(prev.facts.presentations),
                Some((prev.goals_status_collection, prev.goals_status)),
                prev.attention,
            ),
            None => (None, None, None, None, None, None, None, None, None, None),
        };
        let [messages, mail, teams, discord, goals, relations] = fact_sources;
        let (messages_fact, reused_messages) = observe(messages, prev_messages)?;
        let (mail_fact, reused_mail) = observe(mail, prev_mail)?;
        let (teams_fact, reused_teams) = observe(teams, prev_teams)?;
        let (discord_fact, reused_discord) = observe(discord, prev_discord)?;
        let (goals_fact, reused_goals) = observe(goals, prev_goals)?;
        let (relations_fact, reused_relations) = observe(relations, prev_relations)?;
        let habits_fact = habits
            .map(|source| observe(source, prev_habits).map(|(fact, _)| fact))
            .transpose()?;
        let presentations =
            match prev_presentations.filter(|prev| receipts && prev.is_current(&snapshot)) {
                Some(prev) => prev,
                None => match rank9_cache.borrow().get(&receipts_target.handle()) {
                    Some((cached, _)) => ReceiptObservation {
                        collection: cached.collection.clone(),
                        view: if receipts {
                            cached.view.clone()
                        } else {
                            FactArchive::new(vec![
                                triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(
                                    &TribleSet::new(),
                                ),
                            ])
                        },
                    },
                    None => {
                        #[cfg(test)]
                        refreshed_targets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let collection = trace_refresh_call("Orient receipts", "attach", || {
                            reader.attached(receipts_target)
                        })?
                        .into_frozen();
                        let view = if receipts {
                            // Receipt history is advisory: absence can repeat an event but
                            // cannot suppress readable attention behind a network wait. Read
                            // these already-selected coordinates resident-only, as before.
                            collection.facts()?
                        } else {
                            // Wake presents an overview, not unseen-news membership. Do not
                            // demand historical receipt payloads it will never consult.
                            FactArchive::new(vec![
                                triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(
                                    &TribleSet::new(),
                                ),
                            ])
                        };
                        ReceiptObservation { collection, view }
                    }
                },
            };
        let (status_collection, goals_status, unread_status, reused_goals_status) =
            match prev_goals_status
                .filter(|(col, _)| col.residual().is_empty() && col.is_current(&snapshot))
            {
                Some((col, query)) => (col, query, None, true),
                None => {
                    #[cfg(test)]
                    refreshed_targets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let status_collection = trace_refresh_call("Goals status", "attach", || {
                        reader.attached_acquiring(status_target)
                    })?;
                    let status_index = trace_refresh_call("Goals status", "view", || {
                        status_collection.view::<LwwIndex>()
                    })?;
                    let unread_status = status_collection.residual().clone();
                    let goals_status =
                        trace_refresh_call("Goals status", "query", || status_index.query())?;
                    (
                        status_collection.into_frozen(),
                        goals_status,
                        Some(unread_status),
                        false,
                    )
                }
            };
        let facts = OrientFacts {
            messages: messages_fact,
            mail: mail_fact,
            teams: teams_fact,
            discord: discord_fact,
            goals: goals_fact,
            relations: relations_fact,
            habits: habits_fact,
            presentations,
        };
        let attention = prev_attention.map(|prev| CachedAttention {
            persona: prev.persona,
            addressed_only: prev.addressed_only,
            messages: (reused_messages && reused_relations)
                .then_some(prev.messages)
                .flatten(),
            mail: (reused_mail && reused_relations)
                .then_some(prev.mail)
                .flatten(),
            teams: reused_teams.then_some(prev.teams).flatten(),
            discord: (reused_discord && reused_relations)
                .then_some(prev.discord)
                .flatten(),
            goals: (reused_goals && reused_goals_status && reused_relations)
                .then_some(prev.goals)
                .flatten(),
        });
        let mut unread = unread.into_inner();
        // The status register stands on the Goals foundations: name it only
        // for one the Goals facts did not miss.
        if let Some(unread_status) = unread_status {
            if unread_status.members().any(|member| {
                !unread
                    .iter()
                    .any(|(label, missing)| *label == "Goals" && missing.contains(member))
            }) {
                unread.push(("Goals status", unread_status));
            }
        }
        let payloads = DependencyTracker::default();
        let mut notes = Vec::new();
        {
            let mut read_set = payloads.lock().expect("payload read-set is not poisoned");
            for (label, missing) in &unread {
                notes.extend(crate::storage::unread_foundations_note(label, missing));
                for member in missing.members() {
                    read_set.blobs.insert(Inline::new(member.raw));
                }
            }
        }
        Ok(OrientObservation {
            addressed_only,
            snapshot,
            payloads,
            facts,
            goals_status,
            goals_status_collection: status_collection,
            attention,
            notes,
        })
    })
}

async fn observe_current_sources_acquiring(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
) -> Result<OrientObservation> {
    observe_snapshot_acquiring(pile.snapshot()?, sources, true).await
}

/// Borrowed inputs for one declarative Orient query.
///
/// Every source remains a separately admitted, maintained Succinct relation.
/// Cross-source joins are explicit at the query site.
struct OrientQuery<'a> {
    addressed_only: bool,
    messages: &'a FactArchive,
    mail: &'a FactArchive,
    teams: &'a FactArchive,
    discord: &'a FactArchive,
    goals: &'a FactArchive,
    relations: &'a FactArchive,
    habits: Option<&'a FactArchive>,
    presentations: &'a FactArchive,
    goals_status: &'a LwwQuery,
    /// The reader every payload is read through: the current snapshot, with
    /// each consultation charged to the observation's read-set.
    payloads: ObservedStore<FacultySnapshot>,
}

/// Only the admitted Goals sources its overview actually reads.
struct GoalsQuery<'a, R = ObservedStore<FacultySnapshot>> {
    goals: &'a FactArchive,
    goals_status: &'a LwwQuery,
    payloads: R,
}

impl OrientQuery<'_> {
    fn goals(&self) -> GoalsQuery<'_> {
        GoalsQuery {
            goals: self.goals,
            goals_status: self.goals_status,
            payloads: self.payloads.clone(),
        }
    }
}

/// Resolve a wake's cue once, before its render. A missing model or index
/// leaves the affected domain on its lexical reader.
fn topic_in(
    storage: &Storage,
    about: &str,
    chars: usize,
    control: &triblespace::core::repo::async_store::AcquiringReadControl,
) -> WakeTint {
    let mut tint = WakeTint {
        about: about.to_owned(),
        ..Default::default()
    };
    if about.trim().is_empty() || chars == 0 {
        return tint;
    }
    #[cfg(feature = "wemm")]
    {
        // The same short borrows as the wake itself: opening the WeMM
        // indexes never holds the shared owner, and the control is observed.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            storage.scope(|storage| {
                let (mut store, signer, runtime) = crate::storage::BorrowedStore::open(
                    storage.clone(),
                    control.clone(),
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )?;
                crate::wemm::score_wake(storage, &mut store, &signer, &runtime, about, &mut tint)
            })
        }));
        match result {
            Ok(Ok(())) => (),
            Ok(Err(e)) => tint.diagnostics.push(format!("WeMM unavailable: {e:#}")),
            Err(_) => tint
                .diagnostics
                .push("WeMM unavailable: inference panicked".into()),
        }
    }
    #[cfg(not(feature = "wemm"))]
    {
        let _ = (storage, control);
        tint.diagnostics
            .push("WeMM unavailable: this build has no WeMM support".into());
    }
    tint
}

/// A controlled wake's failure, as its caller should see it. Once the
/// control itself reports an interruption, a failure caused by one is that
/// interruption, returned bare. Nothing inside the wake settles or closes
/// anything, so no context in its chain can describe an independent failure
/// (unlike the strict `is_cancelled` of Orient next). Any other failure
/// keeps its whole chain.
fn settle_controlled_wake<T>(
    result: Result<T>,
    control: &triblespace::core::repo::async_store::AcquiringReadControl,
) -> Result<T> {
    use triblespace::core::repo::async_store::AcquiringReadInterrupted;
    let error = match result {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    if control.check().is_err() {
        if let Some(interrupted) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<AcquiringReadInterrupted>())
        {
            return Err((*interrupted).into());
        }
    }
    Err(error)
}

/// A reader of one frozen observation, under the caller's control when the
/// store carries one. A blocking worker using it is joined, never detached.
fn frozen_reader(
    snapshot: FacultySnapshot,
    runtime: tokio::runtime::Handle,
    control: Option<triblespace::core::repo::async_store::AcquiringReadControl>,
) -> crate::storage::AcquiringReader<FacultySnapshot> {
    let reader = crate::storage::AcquiringReader::with_handle(snapshot, runtime);
    match control {
        Some(control) => reader.with_control(control),
        None => reader,
    }
}

struct GoalsSources {
    facts: OrientSource,
    status: Collection<LwwRegisterBlob>,
}

impl GoalsSources {
    async fn prepare(
        routing: &Storage,
        store: &mut impl FacultyAccess,
        signer: &NodeKey,
    ) -> Result<Self> {
        let facts = OrientSource::open(routing, store, signer, GOALS_SCOPE_ID, "Goals").await?;
        // Stored views only: Goals writers and the host's maintainer keep them.
        let status = goals::status_register_for_source(store, facts.source)?;
        Ok(Self { facts, status })
    }

    async fn overview(
        self,
        store: &mut impl FacultyAccess,
        snapshot: &FacultySnapshot,
        doing: usize,
        todo: usize,
    ) -> Result<(String, Vec<String>)> {
        let frozen = snapshot.clone();
        let runtime = tokio::runtime::Handle::current();
        let control = store.read_control();
        // Over what is here: the overview names each Goals
        // foundation it could not load instead of refusing the wake.
        let (facts, status, notes) = tokio::task::spawn_blocking(move || {
            let reader = frozen_reader(frozen, runtime, control);
            let (facts, unread_facts) =
                crate::storage::acquire_facts_read(&reader, self.facts.rank9)?.into_parts();
            let status = reader.attached_acquiring(self.status)?;
            let index = status.view::<LwwIndex>()?;
            let unread_status = status.residual();
            let mut notes: Vec<String> =
                crate::storage::unread_foundations_note("Goals", &unread_facts)
                    .into_iter()
                    .collect();
            if unread_status
                .members()
                .any(|member| !unread_facts.contains(member))
            {
                notes.extend(crate::storage::unread_foundations_note(
                    "Goals status",
                    unread_status,
                ));
            }
            Ok::<_, anyhow::Error>((facts, index.query()?, notes))
        })
        .await
        .context("join frozen Goals selection")??;
        let text = crate::storage::read_presentable(store, snapshot, |reader, unreadable| {
            let query = GoalsQuery {
                goals: &facts,
                goals_status: &status,
                payloads: ObservedStore::new(reader.clone()),
            };
            let (mut goals, _) = render_native_goals_goals(&query, doing, todo, unreadable)?;
            goals.push_str(&render_native_horizons(&query, unreadable)?);
            Ok(goals)
        })
        .await?;
        Ok((text, notes))
    }
}

fn is_payload_pending(error: &anyhow::Error) -> bool {
    recovery_causes(error).any(|source| source.downcast_ref::<MissingBlob>().is_some())
}

/// An unavailable observation may be retried; authority, malformed descriptors,
/// contradictory equations, and other storage failures are not availability.
/// A blob to wait for (`MissingDependency`, or a root that cannot yet stand
/// on its admitted commits) is pending. An own foundation left without a leaf
/// (`Unmappable`) is not: upkeep treats it as lag and never returns it
/// ([`crate::storage::tolerate_own_lag`]), and waiting would not change it.
fn is_preparation_pending(error: &anyhow::Error) -> bool {
    recovery_causes(error).any(|source| {
        source.downcast_ref::<MissingBlob>().is_some()
            // Typed incomplete support includes unavailable dependencies and
            // a mapping's bounded inability to represent a foundation. It is
            // pending evidence, not an invented exact missing-blob claim.
            || source.downcast_ref::<crate::storage::IncompleteAttachedRead>().is_some()
            || matches!(
                source.downcast_ref::<CollectionRealizationError>(),
                Some(
                    CollectionRealizationError::IncompleteCover { .. }
                        | CollectionRealizationError::MissingDependency { .. }
                )
            )
    })
}

fn read_utf8<R: BlobStoreList + BlobStoreGet>(
    reader: &R,
    handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
    label: &str,
) -> Result<String> {
    let unknown = Inline::<inlineencodings::Handle<blobencodings::UnknownBlob>>::new(handle.raw);
    if !reader
        .contains_blob(unknown)
        .map_err(|error| anyhow!("inspect {label} residency: {error}"))?
    {
        return Err(MissingBlob { handle: unknown }.into());
    }
    let value: View<str> = BlobStoreGet::get(reader, handle)
        .with_context(|| format!("read {label} payload {}", hex::encode(handle.raw)))?;
    Ok(value.to_string())
}

fn read_bytes<R: BlobStoreList + BlobStoreGet>(
    reader: &R,
    handle: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
    label: &str,
) -> Result<Vec<u8>> {
    let unknown = Inline::<inlineencodings::Handle<blobencodings::UnknownBlob>>::new(handle.raw);
    if !reader
        .contains_blob(unknown)
        .map_err(|error| anyhow!("inspect {label} residency: {error}"))?
    {
        return Err(MissingBlob { handle: unknown }.into());
    }
    let value: Bytes = BlobStoreGet::get(reader, handle)
        .with_context(|| format!("read {label} payload {}", hex::encode(handle.raw)))?;
    Ok(value.to_vec())
}

fn ids_of_kind<P: TriblePattern>(space: &P, kind: Id) -> BTreeSet<Id> {
    find!(id: Id, pattern!(space, [{ ?id @ metadata::tag: &kind }])).collect()
}

fn track_heads<P: TriblePattern>(
    space: &P,
    kind: Id,
    owner_attribute: &Attribute<inlineencodings::GenId>,
    owner: Id,
) -> Vec<Id> {
    let members: BTreeSet<Id> = find!(
        id: Id,
        pattern!(space, [{ ?id @
            metadata::tag: &kind,
            owner_attribute: &owner,
        }])
    )
    .collect();
    let superseded: BTreeSet<Id> = find!(
        old: Id,
        pattern!(space, [{ _?new @
            metadata::tag: &kind,
            owner_attribute: &owner,
            metadata::supersedes: ?old,
        }])
    )
    .collect();
    members.difference(&superseded).copied().collect()
}

fn person_anchors<P: TriblePattern>(space: &P) -> BTreeSet<Id> {
    ids_of_kind(space, KIND_PERSON_ID)
}

fn group_anchors<P: TriblePattern>(space: &P) -> BTreeSet<Id> {
    ids_of_kind(space, KIND_GROUP)
}

fn profile_heads<P: TriblePattern>(space: &P, person: Id) -> Vec<Id> {
    track_heads(space, KIND_PERSON_PROFILE, &relation_profile::of, person)
}

fn profile_lookup_handles<P: TriblePattern>(space: &P, person: Id) -> Vec<relations::TextHandle> {
    let mut handles = BTreeSet::new();
    for head in profile_heads(space, person) {
        handles.extend(find!(
            value: relations::TextHandle,
            pattern!(space, [{ head @ metadata::name: ?value }])
        ));
        handles.extend(find!(
            value: relations::TextHandle,
            pattern!(space, [{ head @ relation_profile::alias: ?value }])
        ));
    }
    handles.into_iter().collect()
}

#[derive(Default)]
struct IdentityIndex {
    parent: HashMap<Id, Id>,
    contradictory: BTreeSet<Id>,
    unsettled: BTreeSet<(Id, Id)>,
}

fn identity_root(parent: &HashMap<Id, Id>, mut id: Id) -> Id {
    while let Some(next) = parent.get(&id).copied() {
        if next == id {
            break;
        }
        id = next;
    }
    id
}

fn union_identity(parent: &mut HashMap<Id, Id>, left: Id, right: Id) {
    let left = identity_root(parent, left);
    let right = identity_root(parent, right);
    if left == right {
        return;
    }
    let (low, high) = if left < right {
        (left, right)
    } else {
        (right, left)
    };
    parent.insert(low, low);
    parent.insert(high, low);
}

impl IdentityIndex {
    fn from_relations<P: TriblePattern>(space: &P) -> Self {
        let mut index = Self::default();
        for person in person_anchors(space) {
            index.parent.insert(person, person);
        }

        let rows: Vec<(Id, Id, Id, bool)> = find!(
            (event: Id, low: Id, high: Id, same: bool),
            pattern!(space, [{ ?event @
                metadata::tag: &KIND_IDENTITY_VERDICT,
                relation_identity::low: ?low,
                relation_identity::high: ?high,
                relation_identity::same: ?same,
            }])
        )
        .collect();
        let superseded: BTreeSet<Id> = find!(
            old: Id,
            pattern!(space, [{ _?event @
                metadata::tag: &KIND_IDENTITY_VERDICT,
                metadata::supersedes: ?old,
            }])
        )
        .collect();
        let mut pairs = BTreeMap::<(Id, Id), BTreeSet<bool>>::new();
        for (event, left, right, same) in rows {
            let (low, high) = if left < right {
                (left, right)
            } else {
                (right, left)
            };
            index.parent.entry(low).or_insert(low);
            index.parent.entry(high).or_insert(high);
            if !superseded.contains(&event) {
                pairs.entry((low, high)).or_default().insert(same);
            }
        }

        for (&(low, high), values) in &pairs {
            if values.len() == 1 && values.contains(&true) {
                union_identity(&mut index.parent, low, high);
            } else if values.len() > 1 {
                index.unsettled.insert((low, high));
            }
        }
        for (&(low, high), values) in &pairs {
            if values.len() == 1 && values.contains(&false) {
                let low = identity_root(&index.parent, low);
                let high = identity_root(&index.parent, high);
                if low == high {
                    index.contradictory.insert(low);
                }
            }
        }
        index
    }

    /// True when no identity verdict involving `persona`'s component is
    /// unsettled or contradictory, so `equivalent(x, persona)` cannot error
    /// and is exact membership in `component(persona)`.
    fn is_settled_for(&self, persona: Id) -> bool {
        if !self.contradictory.is_empty() {
            return false;
        }
        let target = identity_root(&self.parent, persona);
        !self.unsettled.iter().any(|(low, high)| {
            identity_root(&self.parent, *low) == target
                || identity_root(&self.parent, *high) == target
        })
    }

    fn equivalent(&self, left: Id, right: Id) -> Result<bool> {
        if left == right {
            return Ok(true);
        }
        let left = identity_root(&self.parent, left);
        let right = identity_root(&self.parent, right);
        if self.contradictory.contains(&left) || self.contradictory.contains(&right) {
            bail!("identity comparison touches a contradictory component");
        }
        let roots = if left < right {
            (left, right)
        } else {
            (right, left)
        };
        if self.unsettled.iter().any(|(low, high)| {
            let low = identity_root(&self.parent, *low);
            let high = identity_root(&self.parent, *high);
            (low.min(high), low.max(high)) == roots
        }) {
            bail!("identity comparison is unsettled by a forked verdict");
        }
        Ok(left == right)
    }

    fn component(&self, person: Id) -> Result<BTreeSet<Id>> {
        let root = identity_root(&self.parent, person);
        if self.contradictory.contains(&root) {
            bail!("identity component containing {person:x} is contradictory");
        }
        let mut component: BTreeSet<Id> = self
            .parent
            .keys()
            .copied()
            .filter(|candidate| identity_root(&self.parent, *candidate) == root)
            .collect();
        component.insert(person);
        Ok(component)
    }
}

fn lifecycle_retired<P: TriblePattern>(space: &P, person: Id) -> Result<Option<bool>> {
    let heads = track_heads(
        space,
        KIND_PERSON_LIFECYCLE,
        &relation_lifecycle::of,
        person,
    );
    if heads.is_empty() {
        return Ok(Some(false));
    }
    let values: BTreeSet<bool> = heads
        .into_iter()
        .flat_map(|head| {
            find!(
                value: bool,
                pattern!(space, [{ head @ relation_lifecycle::retired: ?value }])
            )
        })
        .collect();
    Ok((values.len() == 1).then(|| *values.first().expect("one lifecycle value")))
}

fn group_head_ids<P: TriblePattern>(space: &P, group: Id) -> Vec<Id> {
    track_heads(
        space,
        KIND_GROUP_SNAPSHOT,
        &relation_group::snapshot_of,
        group,
    )
}

fn group_members<P: TriblePattern>(space: &P, snapshot: Id) -> BTreeSet<Id> {
    find!(
        member: Id,
        pattern!(space, [{ snapshot @ relation_group::member: ?member }])
    )
    .collect()
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct NativeMessage {
    id: Id,
    from: Id,
    to: Id,
    body: message::TextHandle,
    /// Lower bound in TAI nanoseconds; a row whose time does not decode is
    /// not a message this reader can order, and is not projected.
    created_at: i128,
}

fn native_message_rows(query: &OrientQuery<'_>) -> Vec<NativeMessage> {
    find!(
        (id: Id, from: Id, to: Id, body: message::TextHandle, created_at: IntervalValue),
        pattern!(query.messages, [{ ?id @
            metadata::tag: &KIND_MESSAGE_ID,
            local_message::from: ?from,
            local_message::to: ?to,
            local_message::body: ?body,
            metadata::created_at: ?created_at,
        }])
    )
    .filter_map(|(id, from, to, body, created_at)| {
        Some(NativeMessage {
            id,
            from,
            to,
            body,
            created_at: interval_key(created_at)?,
        })
    })
    .collect()
}

fn message_is_inbox(
    query: &OrientQuery<'_>,
    identities: &IdentityIndex,
    own_identities: &HashSet<Id>,
    row: &NativeMessage,
    persona: Id,
) -> Result<bool> {
    let sent_by_me = exists!((sender: Id), and!(
        own_identities.has(sender),
        pattern!(query.messages, [{ row.id @ local_message::from: ?sender }])
    ));
    if sent_by_me && !own_identities.contains(&row.from) {
        return Ok(false);
    }
    let snapshots: Vec<Id> = find!(
        snapshot: Id,
        pattern!(query.messages, [{ row.id @ local_message::group_snapshot: ?snapshot }])
    )
    .collect();
    if snapshots.is_empty() {
        return identities.equivalent(row.to, persona);
    }
    if sent_by_me {
        return Ok(false);
    }
    for snapshot in snapshots {
        for member in group_members(query.relations, snapshot) {
            if identities.equivalent(member, persona)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn message_is_read(
    query: &OrientQuery<'_>,
    identities: &IdentityIndex,
    message: Id,
    persona: Id,
) -> Result<bool> {
    for reader in find!(
        reader: Id,
        pattern!(query.messages, [{ _?read @
            metadata::tag: &KIND_READ_ID,
            local_message::about_message: &message,
            local_message::reader: ?reader,
        }])
    ) {
        if identities.equivalent(reader, persona)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn unread_messages(query: &OrientQuery<'_>, persona: Id) -> Result<Vec<NativeMessage>> {
    if !person_anchors(query.relations).contains(&persona) {
        return Ok(Vec::new());
    }
    let identities = IdentityIndex::from_relations(query.relations);
    let own_identities: HashSet<Id> = identities.component(persona)?.into_iter().collect();
    if !identities.is_settled_for(persona) {
        let mut rows = Vec::new();
        for row in native_message_rows(query) {
            if message_is_inbox(query, &identities, &own_identities, &row, persona)?
                && !message_is_read(query, &identities, row.id, persona)?
            {
                rows.push(row);
            }
        }
        return Ok(newest_per_message(rows));
    }

    // When all identity verdicts are settled, equivalence with `persona` is
    // exact membership in `own_identities`. Anchor every lookup on the
    // persona's own ids and group snapshots rather than scanning every
    // historical message in the colony.
    let sent_by_me: HashSet<Id> = find!(
        id: Id,
        temp!((sender), and!(
            own_identities.has(sender),
            pattern!(query.messages, [{ ?id @ local_message::from: ?sender }])
        ))
    )
    .collect();
    let read_by_me: HashSet<Id> = find!(
        msg: Id,
        temp!((reader), and!(
            own_identities.has(reader),
            pattern!(query.messages, [{ _?read @
                metadata::tag: &KIND_READ_ID,
                local_message::reader: ?reader,
                local_message::about_message: ?msg,
            }])
        ))
    )
    .collect();
    let my_group_snapshots: HashSet<Id> = find!(
        snapshot: Id,
        temp!((member), and!(
            own_identities.has(member),
            pattern!(query.relations, [{ ?snapshot @ relation_group::member: ?member }])
        ))
    )
    .collect();

    let mut group_unread = BTreeSet::new();
    if !my_group_snapshots.is_empty() {
        for id in find!(
            id: Id,
            temp!((snapshot), and!(
                my_group_snapshots.has(snapshot),
                pattern!(query.messages, [{ ?id @
                    metadata::tag: &KIND_MESSAGE_ID,
                    local_message::group_snapshot: ?snapshot,
                }])
            ))
        ) {
            if !sent_by_me.contains(&id) && !read_by_me.contains(&id) {
                group_unread.insert(id);
            }
        }
    }

    let mut direct_unread = BTreeSet::new();
    for id in find!(
        id: Id,
        temp!((to), and!(
            own_identities.has(to),
            pattern!(query.messages, [{ ?id @
                metadata::tag: &KIND_MESSAGE_ID,
                local_message::to: ?to,
            }])
        ))
    ) {
        if !read_by_me.contains(&id)
            && !exists!(pattern!(query.messages, [{ id @ local_message::group_snapshot: _?s }]))
        {
            direct_unread.insert(id);
        }
    }

    let mut rows = Vec::new();
    for id in group_unread
        .iter()
        .copied()
        .chain(direct_unread.iter().copied())
    {
        let direct_only = !group_unread.contains(&id);
        for (from, to, body, created_at) in find!(
            (from: Id, to: Id, body: message::TextHandle, created_at: IntervalValue),
            pattern!(query.messages, [{ id @
                metadata::tag: &KIND_MESSAGE_ID,
                local_message::from: ?from,
                local_message::to: ?to,
                local_message::body: ?body,
                metadata::created_at: ?created_at,
            }])
        ) {
            if direct_only && !own_identities.contains(&to)
                || sent_by_me.contains(&id) && !own_identities.contains(&from)
            {
                continue;
            }
            if let Some(created_at) = interval_key(created_at) {
                rows.push(NativeMessage {
                    id,
                    from,
                    to,
                    body,
                    created_at,
                });
            }
        }
    }
    Ok(newest_per_message(rows))
}

fn newest_per_message(mut rows: Vec<NativeMessage>) -> Vec<NativeMessage> {
    rows.sort_by_key(|row| (std::cmp::Reverse(row.created_at), row.id));
    // Other envelopes can fall between two times asserted on the same id.
    let mut seen = HashSet::new();
    rows.retain(|row| seen.insert(row.id));
    rows
}

fn native_task_title<R: BlobStoreGet + triblespace::prelude::BlobStoreList>(query: &GoalsQuery<'_, R>, task: Id) -> Result<String> {
    find!(
        handle: goals::TextHandle,
        pattern!(query.goals, [{ task @ board::title: ?handle }])
    )
    .next()
    .map(|handle| read_utf8(&query.payloads, handle, "Goals title"))
    .transpose()
    .map(|title| title.unwrap_or_default())
}

fn render_native_messages(
    query: &OrientQuery<'_>,
    persona: Option<Id>,
    limit: usize,
) -> Result<(String, BTreeSet<Id>)> {
    use std::fmt::Write as _;

    let mut out = String::new();
    let Some(persona) = persona else {
        writeln!(out, "Local messages:").unwrap();
        writeln!(
            out,
            "- Unavailable: no persona (pass --persona <label-or-hex> or set $PERSONA)"
        )
        .unwrap();
        return Ok((out, BTreeSet::new()));
    };

    let unread = unread_messages(query, persona)?;

    writeln!(
        out,
        "Local messages (unread inbox for {}):",
        read_native_person_label(query, persona)?
    )
    .unwrap();
    if unread.is_empty() {
        writeln!(out, "- None").unwrap();
        return Ok((out, BTreeSet::new()));
    }
    let now = now_key()?;
    let mut shown = BTreeSet::new();
    for row in unread.into_iter().take(limit) {
        shown.insert(row.id);
        writeln!(
            out,
            "- [{}] {} {} -> {} (unread)",
            fmt_id(row.id),
            format_age(now, row.created_at),
            read_native_person_label(query, row.from)?,
            read_native_person_label(query, row.to)?,
        )
        .unwrap();
        let body = read_utf8(&query.payloads, row.body, "Message body")?;
        if body.is_empty() {
            writeln!(out, "    ").unwrap();
        } else {
            for line in body.lines() {
                writeln!(out, "    {}", line.trim_end_matches('\r')).unwrap();
            }
        }
    }
    Ok((out, shown))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MailSummary {
    claimed_at: Option<i128>,
    from: Option<mail_model::TextHandle>,
    subject: mail_model::TextHandle,
}

/// One attention item per unread, non-spam inbound wire message. Re-observing
/// the same wire through another source is idempotent when its presentation
/// agrees; conflicting parser projections are not silently arbitrated.
///
/// Mail observed through a quiet account (an archive fetched for
/// bookkeeping) is nobody's attention. Quietness is read from the account's
/// current configuration, so a successor that drops it makes the account's
/// old mail attention again. Imported legacy observations name no account
/// and stay attention.
fn native_unread_mail(query: &OrientQuery<'_>, persona: Id) -> Result<BTreeMap<Id, MailSummary>> {
    // A raw exact anchor is a valid observer before its Relations profile
    // arrives. Until then it has no identity component and therefore no
    // Relations-dependent Mail inbox projection.
    if !person_anchors(query.relations).contains(&persona) {
        return Ok(BTreeMap::new());
    }
    let component = IdentityIndex::from_relations(query.relations).component(persona)?;
    let read_wires: BTreeSet<Id> = find!(
        (wire: Id, reader: Id),
        pattern!(query.mail, [{ _?read @
            metadata::tag: &KIND_READ_OBSERVATION,
            mail_read::wire: ?wire,
            mail_read::reader: ?reader,
        }])
    )
    .filter_map(|(wire, reader)| component.contains(&reader).then_some(wire))
    .collect();

    // An account is quiet when it has current configuration heads and every
    // one of them says so: a fork in which any head is an inbox stays loud.
    let mut all_heads_quiet: HashMap<Id, bool> = HashMap::new();
    for (config, account) in find!(
        (config: Id, account: Id),
        pattern!(query.mail, [{ ?config @
            metadata::tag: &KIND_ACCOUNT_CONFIG,
            mail_account::of: ?account,
        }])
    ) {
        let superseded = exists!(pattern!(query.mail, [{ _?successor @
            metadata::tag: &KIND_ACCOUNT_CONFIG,
            mail_account::of: &account,
            metadata::supersedes: &config,
        }]));
        if superseded {
            continue;
        }
        let quiet = exists!(pattern!(query.mail, [{ config @ mail_account::quiet: true }]));
        *all_heads_quiet.entry(account).or_insert(true) &= quiet;
    }
    let quiet_accounts: HashSet<Id> = all_heads_quiet
        .into_iter()
        .filter_map(|(account, quiet)| quiet.then_some(account))
        .collect();

    let mut sources: BTreeSet<(Id, Id)> = find!(
        (source: Id, wire: Id),
        pattern!(query.mail, [{ ?source @
            metadata::tag: &KIND_POP_OBSERVATION,
            mail_observation::wire: ?wire,
        }])
    )
    .collect();
    sources.extend(find!(
        (source: Id, wire: Id),
        pattern!(query.mail, [{ ?source @
            metadata::tag: &KIND_IMAP_OBSERVATION,
            mail_observation::wire: ?wire,
        }])
    ));
    sources.extend(find!(
        (source: Id, wire: Id),
        pattern!(query.mail, [{ ?source @
            metadata::tag: &KIND_IMPORTED_OBSERVATION,
            imported_mail::direction: &IMPORT_RECEIVED,
            mail_observation::wire: ?wire,
        }])
    ));

    let quiet_sources: HashSet<Id> = if quiet_accounts.is_empty() {
        HashSet::new()
    } else {
        find!(
            source: Id,
            temp!((account), and!(
                quiet_accounts.has(account),
                pattern!(query.mail, [{ ?source @ mail_observation::account: ?account }])
            ))
        )
        .collect()
    };

    let mut by_wire = BTreeMap::new();
    for (source, wire) in sources {
        if read_wires.contains(&wire) || quiet_sources.contains(&source) {
            continue;
        }
        let projections: BTreeSet<Id> = find!(
            projection: Id,
            pattern!(query.mail, [{ ?projection @
                metadata::tag: &KIND_PARSED_PROJECTION,
                mail_projection::source: &source,
                mail_projection::recipe: &RECIPE_RFC5322_V1,
            }])
        )
        .collect();
        for projection in projections {
            for (subject, spam) in find!(
                (subject: mail_model::TextHandle, spam: bool),
                pattern!(query.mail, [{ projection @
                    mail_projection::subject: ?subject,
                    mail_projection::spam: ?spam,
                }])
            ) {
                if spam {
                    continue;
                }
                let from = find!(
                    value: mail_model::TextHandle,
                    pattern!(query.mail, [{ projection @ mail_projection::from: ?value }])
                )
                .min_by_key(|value| value.raw);
                let claimed_at = find!(
                    value: IntervalValue,
                    pattern!(query.mail, [{ projection @ mail_projection::claimed_date: ?value }])
                )
                .filter_map(interval_key)
                .min();
                by_wire.entry(wire).or_insert(MailSummary {
                    claimed_at,
                    from,
                    subject,
                });
            }
        }
    }
    Ok(by_wire)
}

/// Logical Teams messages that are attention items for this pile.
///
/// Teams carries no per-reader read state, so the attention set is every
/// present (not deleted) logical message written by somebody other than us;
/// news is that set minus the persona's relational `Presented` ledger. There is
/// no persona gating: one tenant account serves every window sharing this
/// pile, so a colleague's message is addressed to the pile rather than to one
/// window — the same reading as a peer message sent to a group you are in.
///
/// This reads only what the pile already holds. `orient` never calls Graph:
/// `wait` re-arms after every turn, and a network round trip on that path
/// would both slow the common case and rate-limit the tenant. `teams read`
/// remains the only thing that pulls new messages into the pile.
/// One causally current version of a logical Teams message, shared across
/// Orient attention selection and news rendering so Orient agrees with
/// `teams read` and the Teams viewer (`teams::current_messages`).
#[derive(Clone, Debug, Eq, PartialEq)]
struct TeamsVersionState {
    deleted: bool,
    author: Option<Id>,
    author_name: Option<teams_model::TextHandle>,
    content: Option<teams_model::TextHandle>,
    raw: Option<teams_model::TextHandle>,
}

fn teams_current_versions_by_message(
    query: &OrientQuery<'_>,
) -> Result<BTreeMap<Id, Vec<TeamsVersionState>>> {
    let mut by_message: BTreeMap<Id, Vec<TeamsVersionState>> = BTreeMap::new();

    // 1. Evaluate every Teams source through the shared receipt-DAG projection.
    let mut sources = teams_model::source_ids(query.teams);
    for tag in [teams::kind_coverage, teams::kind_legacy_snapshot] {
        sources.extend(find!(
            source: Id,
            pattern!(query.teams, [{
                _?receipt @
                metadata::tag: &tag,
                teams::source: ?source,
            }])
        ));
    }
    for source in sources {
        for record in teams_model::current_messages(query.teams, source)? {
            by_message
                .entry(record.message)
                .or_default()
                .push(TeamsVersionState {
                    deleted: record.deleted,
                    author: record.author,
                    author_name: record.author_names.first().copied(),
                    content: record.content,
                    raw: record.raw,
                });
        }
    }

    // 2. Fallback for unreceipted observations (not covered by any receipt DAG):
    //    preserve every version tied at the newest modification time instead of
    //    picking one by arbitrary id, and let a newer present observation
    //    supersede an older deletion.
    let present_state: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        "present".to_owned().to_blob().get_handle();
    let deleted_state: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        "deleted".to_owned().to_blob().get_handle();

    let mut fallback_obs: BTreeMap<Id, Vec<(i128, Id, bool)>> = BTreeMap::new();
    for (observation, message, modified) in find!(
        (observation: Id, message: Id, modified: IntervalValue),
        pattern!(query.teams, [{
            ?observation @
            metadata::tag: teams::kind_message_observation,
            teams::message: ?message,
            teams::modified_at: ?modified,
        }])
    ) {
        if by_message.contains_key(&message) {
            continue;
        }
        let Some(key) = interval_key(modified) else {
            continue;
        };
        let is_deleted = exists!(pattern!(query.teams, [{
            observation @ teams::message_state: &deleted_state
        }]));
        let is_present = exists!(pattern!(query.teams, [{
            observation @ teams::message_state: &present_state
        }]));
        if !is_deleted && !is_present {
            continue;
        }
        fallback_obs
            .entry(message)
            .or_default()
            .push((key, observation, is_deleted));
    }
    let fallback_tombstones: BTreeSet<Id> = find!(
        message: Id,
        pattern!(query.teams, [{
            _?tombstone @
            metadata::tag: teams::kind_message_tombstone,
            teams::message: ?message,
        }])
    )
    .filter(|message| !by_message.contains_key(message))
    .collect();

    for (message, mut obs) in fallback_obs {
        obs.sort();
        let Some(max_at) = obs.iter().map(|(at, _, _)| *at).max() else {
            continue;
        };
        let mut versions: Vec<TeamsVersionState> = Vec::new();
        for (_, observation, deleted) in obs.into_iter().filter(|(at, _, _)| *at == max_at) {
            let author = find!(
                author: Id,
                pattern!(query.teams, [{ observation @ archive::author: ?author }])
            )
            .min();
            let author_name = find!(
                handle: teams_model::TextHandle,
                pattern!(query.teams, [{ observation @ teams::author_name: ?handle }])
            )
            .min();
            let content = find!(
                handle: teams_model::TextHandle,
                pattern!(query.teams, [{ observation @ archive::content: ?handle }])
            )
            .min();
            let raw = find!(
                handle: teams_model::TextHandle,
                pattern!(query.teams, [{ observation @ teams::message_raw: ?handle }])
            )
            .min();
            let state = TeamsVersionState {
                deleted,
                author,
                author_name,
                content,
                raw,
            };
            if !versions.iter().any(|kept| {
                kept.deleted == state.deleted
                    && kept.author == state.author
                    && kept.author_name == state.author_name
                    && kept.content == state.content
            }) {
                versions.push(state);
            }
        }
        if fallback_tombstones.contains(&message) && !versions.iter().any(|v| v.deleted) {
            versions.push(TeamsVersionState {
                deleted: true,
                author: None,
                author_name: None,
                content: None,
                raw: None,
            });
        }
        by_message.insert(message, versions);
    }

    Ok(by_message)
}

fn native_teams_messages(query: &OrientQuery<'_>) -> Result<BTreeSet<Id>> {
    // Author entities for the account this pile posts as. An author's
    // `teams::user_id` and an auth profile's `teams::auth_user_id` are both
    // content-derived UTF8String handles, so equal Graph user ids are equal
    // handle values and the join needs no blob reads.
    let own_authors: BTreeSet<Id> = find!(
        author: Id,
        pattern!(query.teams, [
            {
                ?author @
                metadata::tag: archive::kind_author,
                teams::source: _?source,
                teams::user_id: _?user,
            },
            {
                _?profile @
                metadata::tag: teams::kind_auth_profile,
                teams::source: _?source,
                teams::auth_user_id: _?user,
            }
        ])
    )
    .collect();

    // Our own sends come back through the next delta pull. They must not wake
    // anybody, exactly as a persona's own peer sends and goal edits do not
    // wake its watcher. Attribution is also what separates a message from
    // Graph's authorless chat events (`<systemEventMessage/>` for a member
    // added, a chat renamed, ...): news is somebody writing to us, so an
    // unattributed observation is never news, and can never be mistaken for a
    // colleague when we cannot even check it against our own account.
    let mut visible = BTreeSet::new();
    for (message, versions) in teams_current_versions_by_message(query)? {
        let present: Vec<&TeamsVersionState> = versions.iter().filter(|v| !v.deleted).collect();
        if present.is_empty() {
            continue;
        }
        let any_own = present
            .iter()
            .any(|v| v.author.is_some_and(|author| own_authors.contains(&author)));
        let any_attributed = present.iter().any(|v| v.author.is_some());
        if any_attributed && !any_own {
            visible.insert(message);
        }
    }
    Ok(visible)
}

fn teams_news_versions(
    query: &OrientQuery<'_>,
    message: Id,
    cache: &mut Option<BTreeMap<Id, Vec<TeamsVersionState>>>,
) -> Result<Vec<(String, String, String)>> {
    if cache.is_none() {
        *cache = Some(teams_current_versions_by_message(query)?);
    }
    let versions = cache
        .as_ref()
        .and_then(|by_message| by_message.get(&message))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_concurrent_deletion = versions.iter().any(|v| v.deleted);
    let present: Vec<&TeamsVersionState> = versions.iter().filter(|v| !v.deleted).collect();
    if present.is_empty() {
        return Ok(vec![(
            "(unknown)".to_owned(),
            String::new(),
            "(no content)".to_owned(),
        )]);
    }
    let total = present.len();
    let mut rendered = Vec::with_capacity(total);
    for (idx, version) in present.into_iter().enumerate() {
        let author = version
            .author_name
            .map(|handle| read_utf8(&query.payloads, handle, "Teams author display name"))
            .transpose()?
            .unwrap_or_else(|| "(unknown)".to_owned());
        let content = version
            .content
            .map(|handle| read_utf8(&query.payloads, handle, "Teams message content"))
            .transpose()?
            .map(|body| {
                let raw = version.raw.and_then(|handle| {
                    read_utf8(&query.payloads, handle, "Teams raw message").ok()
                });
                crate::teams::operations::message_content_with_forwards(&body, raw.as_deref())
            })
            .unwrap_or_else(|| "(no content)".to_owned());
        let mark = match (total > 1, has_concurrent_deletion) {
            (false, false) => String::new(),
            (true, false) => format!(" (version {} of {total})", idx + 1),
            (false, true) => " (concurrent deletion also observed)".to_owned(),
            (true, true) => format!(
                " (version {} of {total}; concurrent deletion also observed)",
                idx + 1
            ),
        };
        rendered.push((author, mark, content));
    }
    Ok(rendered)
}

/// Discord messages that are attention items for the reader whose own
/// identities and groups are `addressees`.
///
/// Scoped like Teams: Discord carries no per-reader read state, so the
/// attention set is every message somebody other than this pile's bot
/// wrote, and news is that set minus the persona's `Presented` ledger. One
/// bot serves every window sharing this pile, so a message is for every
/// reader, unless its channel is addressed to somebody
/// ([`discord::kind_channel_addressing`]): then it is for the people the
/// channel is addressed to, and nobody else. A channel whose current
/// addressing names nobody is for everybody again. The
/// bot's messages are recognised by the account facts its intake (from READY)
/// and `discord send` record; a message edited or observed again is the same
/// anchor, so it is news once. As with Teams, news is somebody writing: a
/// system notice (a pin, a member joining) is not, though Discord gives it an
/// author. One notice is news all the same: somebody coming into or leaving
/// the voice channel `discord live` is in, which a window wants to know of as
/// it wants to know what is said there.
///
/// And news is what was heard: a message sent in a channel at or after the
/// moment `discord live`'s intake hears the channel from, which intake
/// records in the collection with what it stores. Who stored the message does
/// not matter: one sent while intake was down is news when `discord pull`
/// brings it in. A channel's history is never news, although `discord pull`
/// stores it just as intake stores what it hears, and neither is a channel
/// intake never heard: reading history wakes no window, then or when a
/// window first reads Discord.
///
/// A sentence somebody finished in the voice channel while they went on
/// speaking ([`discord::kind_heard_sentence`]) is news by its own id, heard
/// as a message is, until the utterance it belongs to is stored: that holds
/// the sentence with the rest, and is news itself.
fn native_discord_messages(query: &OrientQuery<'_>, addressees: &HashSet<Id>) -> BTreeSet<Id> {
    let addressing = discord_model::channel_addressing(query.discord);
    let mut channel_ids: HashMap<Id, Vec<discord_model::TextHandle>> = HashMap::new();
    for (channel, handle) in find!(
        (channel: Id, handle: discord_model::TextHandle),
        pattern!(query.discord, [{ ?channel @ discord::channel_id: ?handle }])
    ) {
        channel_ids.entry(channel).or_default().push(handle);
    }
    // A channel is the reader's when nobody in particular is its addressee
    // or the reader is one. Joined on the channel's Discord id, the way the
    // addressing names it.
    let for_reader = |channel: Id| {
        let mut named = channel_ids
            .get(&channel)
            .into_iter()
            .flatten()
            .filter_map(|handle| addressing.get(handle))
            .flat_map(|addressing| addressing.addressees.iter())
            .peekable();
        named.peek().is_none() || named.any(|addressee| addressees.contains(addressee))
    };
    let own: BTreeSet<Id> = find!(
        user: Id,
        pattern!(query.discord, [{
            _?account @
            metadata::tag: discord::kind_bot_account,
            discord::user: ?user,
        }])
    )
    .collect();
    let presence: BTreeSet<Id> = find!(
        anchor: Id,
        or!(
            pattern!(query.discord, [{ ?anchor @ metadata::tag: discord::kind_voice_joined }]),
            pattern!(query.discord, [{ ?anchor @ metadata::tag: discord::kind_voice_left }]),
        )
    )
    .collect();
    let utterances: HashSet<Id> = find!(
        anchor: Id,
        pattern!(query.discord, [{ ?anchor @ metadata::tag: discord::kind_utterance }])
    )
    .collect();
    let notices: BTreeSet<Id> = find!(
        anchor: Id,
        pattern!(query.discord, [{
            _?notice @
            metadata::tag: discord::kind_system_notice,
            discord::message: ?anchor,
        }])
    )
    .filter(|anchor| !presence.contains(anchor))
    .collect();
    // A line published in an exclusive voice period
    // ([`discord::kind_exclusive_message`]) notifies the recipients bound onto
    // it and nobody else, whatever the request says or whether it is here at
    // all: the recipients were fixed when `discord live` published it. An
    // anchor with any exclusive observation is exclusive as a whole, so a
    // later shared observation of it (a restart publishing it again) never
    // widens it; the reader must be a recipient of every exclusive
    // observation.
    // Sentences count too: an utterance's audience is the intersection over
    // every exclusive observation of it, its finished sentences and its
    // final alike, so no observation hands a reader text another withheld.
    // The periods as this reader sees them: an exclusive line is presented
    // only when the publisher that applied each of its periods published it
    // (one `discord live` per guild is the supported deployment).
    let periods: BTreeMap<Id, discord_model::ExclusivePeriod> =
        discord_model::exclusive_periods(query.discord)
            .into_iter()
            .map(|period| (period.id, period))
            .collect();
    // An ordinary voice line any part of whose known span (from its
    // utterance's start to when it was seen or heard) fell in an applied
    // period of its channel was not published by that period's publisher,
    // which publishes only exclusive lines there and withholds any line
    // crossing the period's edges (a stale, second or pre-upgrade writer
    // did): it is nobody's, never widened.
    let in_period = |channel: Id, from: i128, to: i128| {
        !periods.is_empty()
            && channel_ids
                .get(&channel)
                .into_iter()
                .flatten()
                .any(|handle| {
                    periods
                        .values()
                        .any(|period| period.channel_id == *handle && period.touches(from, to))
                })
    };
    // When an utterance began, as its anchor says: the start of the span of
    // each of its sentences.
    let began = |utterance: Id| {
        find!(
            start: IntervalValue,
            pattern!(query.discord, [{ utterance @ metadata::created_at: ?start }])
        )
        .filter_map(interval_key)
        .min()
    };
    let voice_anchor = |anchor: Id| presence.contains(&anchor) || utterances.contains(&anchor);
    let mut exclusive: BTreeMap<Id, bool> = BTreeMap::new();
    for tag in [
        discord::kind_exclusive_message,
        discord::kind_exclusive_sentence,
    ] {
        for (observation, anchor) in find!(
            (observation: Id, anchor: Id),
            pattern!(query.discord, [{
                ?observation @
                metadata::tag: &tag,
                discord::message: ?anchor,
            }])
        ) {
            let for_reader = exclusive_for_reader(query, observation, addressees, &periods);
            let entry = exclusive.entry(anchor).or_insert(true);
            *entry = *entry && for_reader;
        }
    }
    let exclusive_sentence =
        |sentence: Id| exclusive_for_reader(query, sentence, addressees, &periods);
    let stored_ordinary: HashSet<Id> = find!(
        utterance: Id,
        pattern!(query.discord, [{
            _?observation @
            metadata::tag: archive::kind_message,
            discord::message: ?utterance,
        }])
    )
    .collect();
    let stored_exclusive: HashSet<Id> = if exclusive.is_empty() {
        HashSet::new()
    } else {
        find!(
            utterance: Id,
            pattern!(query.discord, [{
                _?observation @
                metadata::tag: discord::kind_exclusive_message,
                discord::message: ?utterance,
            }])
        )
        .collect()
    };
    // A shared sentence gives way to its utterance's final, and to any
    // exclusive observation of the utterance (which never widens).
    let stored =
        |utterance: Id| stored_ordinary.contains(&utterance) || exclusive.contains_key(&utterance);
    // An exclusive sentence gives way to its utterance's final, either kind.
    let stored_final = |utterance: Id| {
        stored_ordinary.contains(&utterance) || stored_exclusive.contains(&utterance)
    };
    let mut intake_heard_from: HashMap<Id, Vec<i128>> = HashMap::new();
    for (channel, heard) in find!(
        (channel: Id, heard: IntervalValue),
        pattern!(query.discord, [{
            _?intake @
            metadata::tag: discord::kind_intake,
            discord::channel: ?channel,
            discord::heard_from: ?heard,
        }])
    ) {
        if let Some(heard) = interval_key(heard) {
            intake_heard_from.entry(channel).or_default().push(heard);
        }
    }
    let heard_line = |channel: Id, created: IntervalValue| {
        let Some(created) = interval_key(created) else {
            return false;
        };
        intake_heard_from
            .get(&channel)
            .into_iter()
            .flatten()
            .any(|&heard| created >= heard)
    };
    let exclusive_messages: Vec<Id> = find!(
        (anchor: Id, channel: Id, author: Id, created: IntervalValue),
        pattern!(query.discord, [{
            _?observation @
            metadata::tag: discord::kind_exclusive_message,
            discord::message: ?anchor,
            discord::channel: ?channel,
            archive::author: ?author,
            metadata::created_at: ?created,
        }])
    )
    .filter(|&(anchor, channel, author, created)| {
        exclusive.get(&anchor) == Some(&true)
            && !own.contains(&author)
            && !notices.contains(&anchor)
            && heard_line(channel, created)
    })
    .map(|(anchor, ..)| anchor)
    .collect();
    let exclusive_sentences: Vec<Id> = find!(
        (sentence: Id, utterance: Id, channel: Id, author: Id, created: IntervalValue),
        pattern!(query.discord, [{
            ?sentence @
            metadata::tag: discord::kind_exclusive_sentence,
            discord::message: ?utterance,
            discord::channel: ?channel,
            archive::author: ?author,
            metadata::created_at: ?created,
        }])
    )
    .filter(|&(sentence, utterance, channel, author, created)| {
        exclusive_sentence(sentence)
            && exclusive.get(&utterance) == Some(&true)
            && !own.contains(&author)
            && !stored_final(utterance)
            && heard_line(channel, created)
    })
    .map(|(sentence, ..)| sentence)
    .collect();
    find!(
        (anchor: Id, channel: Id, author: Id, created: IntervalValue, heard: IntervalValue),
        pattern!(query.discord, [
            {
                _?observation @
                metadata::tag: archive::kind_message,
                discord::message: ?anchor,
                discord::channel: ?channel,
                archive::author: ?author,
                metadata::created_at: ?created,
            },
            {
                _?intake @
                metadata::tag: discord::kind_intake,
                discord::channel: ?channel,
                discord::heard_from: ?heard,
            },
        ])
    )
    .filter(|(anchor, channel, author, created, heard)| {
        matches!(
            (interval_key(*created), interval_key(*heard)),
            (Some(created), Some(heard)) if created >= heard
        )
            && !own.contains(author)
            && !notices.contains(anchor)
            && !exclusive.contains_key(anchor)
            && !(voice_anchor(*anchor)
                && interval_key(*created).is_some_and(|at| in_period(*channel, at, at)))
            && for_reader(*channel)
    })
    .map(|(anchor, ..)| anchor)
    .chain(
        find!(
            (sentence: Id, utterance: Id, channel: Id, author: Id, created: IntervalValue, heard: IntervalValue),
            pattern!(query.discord, [
                {
                    ?sentence @
                    metadata::tag: discord::kind_heard_sentence,
                    discord::message: ?utterance,
                    discord::channel: ?channel,
                    archive::author: ?author,
                    metadata::created_at: ?created,
                },
                {
                    _?intake @
                    metadata::tag: discord::kind_intake,
                    discord::channel: ?channel,
                    discord::heard_from: ?heard,
                },
            ])
        )
        .filter(|&(_, utterance, channel, author, created, heard)| {
            matches!(
                (interval_key(created), interval_key(heard)),
                (Some(created), Some(heard)) if created >= heard
            )
                && !own.contains(&author)
                && for_reader(channel)
                && !stored(utterance)
                && !interval_key(created).is_some_and(|heard| {
                    in_period(channel, began(utterance).unwrap_or(heard).min(heard), heard)
                })
        })
        .map(|(sentence, ..)| sentence),
    )
    .chain(exclusive_messages)
    .chain(exclusive_sentences)
    .collect()
}

/// Whether an exclusive line (a [`discord::kind_exclusive_message`]
/// observation or a [`discord::kind_exclusive_sentence`]) is for the reader
/// whose own identities and groups are `addressees`: it names the reader,
/// names at least one period, and was published by the one publisher that
/// applied each period it names, as this reader sees them. A line naming
/// nobody (withheld), a period this reader cannot see applied yet (deferred
/// until it can), a period applied by more than one publisher, or a line
/// from another publisher is for nobody.
fn exclusive_for_reader(
    query: &OrientQuery<'_>,
    line: Id,
    addressees: &HashSet<Id>,
    periods: &BTreeMap<Id, discord_model::ExclusivePeriod>,
) -> bool {
    let named = find!(
        addressee: Id,
        pattern!(query.discord, [{ line @ discord::addressee: ?addressee }])
    )
    .any(|addressee| addressees.contains(&addressee));
    let publishers: Vec<Id> = find!(
        publisher: Id,
        pattern!(query.discord, [{ line @ discord::publisher: ?publisher }])
    )
    .collect();
    let [publisher] = publishers.as_slice() else {
        return false;
    };
    let mut named_periods = find!(
        period: Id,
        pattern!(query.discord, [{ line @ discord::exclusive_period: ?period }])
    )
    .peekable();
    named
        && named_periods.peek().is_some()
        && named_periods.all(|period| {
            periods.get(&period).is_some_and(|period| {
                period.applied_publishers.len() == 1
                    && period.applied_publishers.contains(publisher)
            })
        })
}

/// The exclusive voice notices for the reader whose own identities and
/// groups are `addressees`, when a period does not notify it, never what was
/// said: one line while a request is pending (no `discord live` has applied
/// it, so voice there is still shared), one once it is applied (the channel
/// notifies only its recipients), and one once it has ended, which says the
/// channel is shared again only when no other applied period stands there.
/// A recipient gets none.
fn discord_exclusive_notices(
    query: &OrientQuery<'_>,
    addressees: &HashSet<Id>,
    now: i128,
) -> Result<Vec<AttentionEvent>> {
    let periods = discord_model::exclusive_periods(query.discord);
    let mut events = Vec::new();
    for period in &periods {
        if period
            .recipients
            .iter()
            .any(|recipient| addressees.contains(recipient))
        {
            continue;
        }
        let channel = read_utf8(&query.payloads, period.channel_id, "Discord channel id")?;
        let whom = period
            .recipients
            .iter()
            .map(|recipient| {
                read_native_person_label(query, *recipient).unwrap_or_else(|_| fmt_id(*recipient))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let whom = if whom.is_empty() {
            "nobody".to_owned()
        } else {
            whom
        };
        let end = exclusive_time_text(period.end);
        let ended = now >= period.end;
        match period.applied_at {
            None if !ended => {
                // Another applied period holding the channel now: this one
                // waits behind it, and voice there is not shared meanwhile.
                let held = periods.iter().any(|other| {
                    other.id != period.id
                        && other.channel_id == period.channel_id
                        && other.covers(now)
                });
                let detail = if held {
                    format!(
                        "[voice] channel {channel}: exclusive notifications requested for {whom} \
                         until {end}, pending behind the period that holds the channel now"
                    )
                } else {
                    format!(
                        "[voice] channel {channel}: exclusive notifications requested for {whom} \
                         until {end}, pending (not applied by discord live yet; voice there is \
                         still shared)"
                    )
                };
                events.push(AttentionEvent::DiscordExclusive {
                    event: period.id,
                    detail,
                });
            }
            None => {}
            Some(applied) => events.push(AttentionEvent::DiscordExclusive {
                event: exclusive_event(period.id, b"applied"),
                detail: format!(
                    "[voice] channel {channel} notifies only {whom} from {} until {end}",
                    exclusive_time_text(applied)
                ),
            }),
        }
        if ended {
            let another = periods.iter().any(|other| {
                other.id != period.id && other.channel_id == period.channel_id && other.covers(now)
            });
            let detail = match (period.applied_at, another) {
                (None, _) => format!(
                    "[voice] channel {channel}: the exclusive request for {whom} ended {end} \
                     without being applied"
                ),
                (Some(_), true) => format!(
                    "[voice] channel {channel}: exclusive notifications for {whom} ended {end}"
                ),
                (Some(_), false) => format!(
                    "[voice] channel {channel} is shared again: exclusive notifications for \
                     {whom} ended {end}"
                ),
            };
            events.push(AttentionEvent::DiscordExclusive {
                event: exclusive_event(period.id, b"ended"),
                detail,
            });
        }
    }
    Ok(events)
}

fn exclusive_time_text(tai_nanoseconds: i128) -> String {
    hifitime::Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(tai_nanoseconds))
        .to_gregorian_str(hifitime::TimeScale::UTC)
}

/// The id a period's `stage` (applied, ended) is presented under: derived
/// from the period, so each is news once, whatever brought it, and needs no
/// record of its own.
fn exclusive_event(period: Id, stage: &[u8]) -> Id {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"faculties orient: discord exclusive voice period ");
    hasher.update(stage);
    hasher.update(period.as_ref());
    let digest = hasher.finalize();
    let mut raw = [0u8; 16];
    raw.copy_from_slice(&digest.as_bytes()[..16]);
    Id::new(raw).unwrap_or(period)
}

/// The newest observation of one Discord message, as worth printing when it
/// turns up as news: every distinct version at the newest time Discord gave
/// it, since the message is news once and a version left out of that one
/// report would never be presented. Ordinarily there is one.
///
/// Versions are told apart as `discord read` tells them apart (its
/// `select_messages`): by the whole semantic state of an observation, whose
/// attachments are attachment entities, Discord's attachment id and declared
/// size part of their identity; never by what is printed of them.
struct DiscordMessageDetail {
    author: String,
    channel: String,
    /// Somebody coming into or leaving the voice channel, when the message is
    /// that notice: presented as the event, never as its (empty) content.
    presence: Option<discord_model::Presence>,
    /// A sentence finished while its speaker went on
    /// ([`discord::kind_heard_sentence`]), not a message: presented as said
    /// by somebody still speaking.
    still_speaking: bool,
    /// When the newest observation says the message was created: for a
    /// presence notice, when the change was seen; for a sentence, when it
    /// was heard.
    created: Option<IntervalValue>,
    /// Whether it was said in a voice channel (an utterance) or is somebody
    /// coming into or leaving one, rather than written.
    voice: bool,
    /// The Discord message ids its anchor asserts (ordinarily one), sorted:
    /// what `discord send` takes to reply to it. Something said in a voice
    /// channel has none ([`discord::kind_utterance`]).
    message_ids: Vec<String>,
    versions: Vec<DiscordVersion>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct DiscordVersion {
    content: String,
    speaker: String,
    replying: String,
    attachments: Vec<DiscordAttachment>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct DiscordAttachment {
    name: String,
    /// Its stored content, unless it was too large to store.
    stored: Option<crate::files::ContentHandle>,
    /// The size Discord declared for one too large to store.
    size: Option<u64>,
}

/// What `discord read` tells two observations of one message apart by: its
/// content, author, channel, times, reply and attachment entities.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
struct DiscordState {
    content: BTreeSet<discord_model::TextHandle>,
    author: BTreeSet<Id>,
    channel: BTreeSet<Id>,
    created: BTreeSet<IntervalValue>,
    edited: BTreeSet<IntervalValue>,
    reply_to: BTreeSet<Id>,
    attachments: BTreeSet<Id>,
    speaker_person: BTreeSet<Id>,
    speaker_unknown: bool,
    speaker_unknown_reason: BTreeSet<discord_model::TextHandle>,
}

fn discord_author(query: &OrientQuery<'_>, author: Id) -> Result<Option<String>> {
    let names = find!(
        handle: discord_model::TextHandle,
        pattern!(query.discord, [{
            _?profile @
            metadata::tag: discord::kind_user_profile,
            discord::user: author,
            archive::author_name: ?handle,
        }])
    )
    .chain(find!(
        handle: discord_model::TextHandle,
        pattern!(query.discord, [{ author @ discord::user_id: ?handle }])
    ))
    .next();
    names
        .map(|handle| read_utf8(&query.payloads, handle, "Discord author name"))
        .transpose()
}

fn discord_message_detail(query: &OrientQuery<'_>, anchor: Id) -> Result<DiscordMessageDetail> {
    // A sentence heard while its speaker went on is its own one observation.
    let still_speaking = exists!(pattern!(query.discord, [{
        anchor @ metadata::tag: discord::kind_heard_sentence,
    }])) || exists!(pattern!(query.discord, [{
        anchor @ metadata::tag: discord::kind_exclusive_sentence,
    }]));
    // Newest by Discord's own version time: the edit, else the creation.
    let observations: Vec<(i128, Id)> = if still_speaking {
        find!(
            created: IntervalValue,
            pattern!(query.discord, [{ anchor @ metadata::created_at: ?created }])
        )
        .filter_map(|created| Some((interval_key(created)?, anchor)))
        .collect()
    } else {
        [archive::kind_message, discord::kind_exclusive_message]
            .into_iter()
            .flat_map(|tag| {
                find!(
                    (observation: Id, created: IntervalValue),
                    pattern!(query.discord, [{
                        ?observation @
                        metadata::tag: &tag,
                        discord::message: anchor,
                        metadata::created_at: ?created,
                    }])
                )
                .collect::<Vec<_>>()
            })
            .filter_map(|(observation, created)| {
                let edited = find!(
                    edited: IntervalValue,
                    pattern!(query.discord, [{ observation @ archive::edited_at: ?edited }])
                )
                .filter_map(interval_key)
                .max();
                Some((edited.or(interval_key(created))?, observation))
            })
            .collect()
    };
    let latest = observations
        .iter()
        .map(|(time, _)| *time)
        .max()
        .ok_or_else(|| anyhow!("Discord message [{}] has no observation", fmt_id(anchor)))?;
    let newest: BTreeSet<Id> = observations
        .into_iter()
        .filter(|(time, _)| *time == latest)
        .map(|(_, observation)| observation)
        .collect();
    let first = *newest.first().expect("the latest time has an observation");
    let created = find!(
        created: IntervalValue,
        pattern!(query.discord, [{ first @ metadata::created_at: ?created }])
    )
    .filter(|created| interval_key(*created).is_some())
    .min_by_key(|created| interval_key(*created));

    let author = find!(
        author: Id,
        pattern!(query.discord, [{ first @ archive::author: ?author }])
    )
    .next();
    let author = author
        .map(|id| discord_author(query, id))
        .transpose()?
        .flatten()
        .unwrap_or_else(|| "(unknown)".to_owned());
    let channel = find!(
        handle: discord_model::TextHandle,
        pattern!(query.discord, [
            { first @ discord::channel: _?channel },
            { _?channel @ discord::channel_id: ?handle },
        ])
    )
    .next()
    .map(|handle| read_utf8(&query.payloads, handle, "Discord channel id"))
    .transpose()?
    .unwrap_or_else(|| "(unknown)".to_owned());
    let mut versions: BTreeMap<DiscordState, DiscordVersion> = BTreeMap::new();
    for observation in newest {
        let state = DiscordState {
            content: find!(
                handle: discord_model::TextHandle,
                pattern!(query.discord, [{ observation @ archive::content: ?handle }])
            )
            .collect(),
            author: find!(
                author: Id,
                pattern!(query.discord, [{ observation @ archive::author: ?author }])
            )
            .collect(),
            channel: find!(
                channel: Id,
                pattern!(query.discord, [{ observation @ discord::channel: ?channel }])
            )
            .collect(),
            created: find!(
                created: IntervalValue,
                pattern!(query.discord, [{ observation @ metadata::created_at: ?created }])
            )
            .collect(),
            edited: find!(
                edited: IntervalValue,
                pattern!(query.discord, [{ observation @ archive::edited_at: ?edited }])
            )
            .collect(),
            reply_to: find!(
                reply: Id,
                pattern!(query.discord, [{ observation @ archive::reply_to: ?reply }])
            )
            .collect(),
            attachments: find!(
                attachment: Id,
                pattern!(query.discord, [{ observation @ archive::attachment: ?attachment }])
            )
            .collect(),
            speaker_person: find!(
                person: Id,
                pattern!(query.discord, [{ observation @ discord::speaker_person: ?person }])
            )
            .collect(),
            speaker_unknown: exists!(pattern!(query.discord, [{
                observation @ metadata::tag: discord::kind_speaker_unknown,
            }])),
            speaker_unknown_reason: find!(
                reason: discord_model::TextHandle,
                pattern!(query.discord, [{ observation @ discord::speaker_unknown_reason: ?reason }])
            )
            .collect(),
        };
        if versions.contains_key(&state) {
            continue;
        }
        let speaker =
            discord_model::read_speaker_attribution(query.discord, &query.payloads, observation)
                .map(|attribution| format!(" {}", attribution.format_badge()))
                .unwrap_or_default();
        let content = state
            .content
            .first()
            .map(|handle| read_utf8(&query.payloads, *handle, "Discord message content"))
            .transpose()?
            .unwrap_or_default();
        let mut attachments = Vec::new();
        for &attachment in &state.attachments {
            let name = find!(
                name: discord_model::TextHandle,
                pattern!(query.discord, [{ attachment @ archive::attachment_name: ?name }])
            )
            .next()
            .map(|name| read_utf8(&query.payloads, name, "Discord attachment name"))
            .transpose()?
            .unwrap_or_else(|| "(unnamed)".to_owned());
            let stored = find!(
                stored: crate::files::ContentHandle,
                pattern!(query.discord, [
                    { attachment @ archive::attachment_file: _?file },
                    { _?file @ file::content: ?stored },
                ])
            )
            .next();
            let size = find!(
                size: Inline<inlineencodings::U256BE>,
                pattern!(query.discord, [{ attachment @ archive::attachment_size_bytes: ?size }])
            )
            .find_map(|size| u64::try_from_inline(&size).ok());
            attachments.push(DiscordAttachment { name, stored, size });
        }
        attachments.sort();
        // A reply belongs to this version. Never fetch a quotation from
        // another channel or scan the whole user directory for a live line.
        let replying = discord_model::render::reply_context(
            &discord_model::operations::resolve_reply_targets(
                query.discord,
                &query.payloads,
                &state.reply_to,
                |parent| {
                    state.channel.len() == 1
                        && state.channel.iter().any(|channel| {
                            exists!(
                                pattern!(query.discord, [{ parent @ discord::channel: channel }])
                            )
                        })
                },
                |id| discord_author(query, id).ok().flatten(),
            ),
        );
        versions.insert(
            state,
            DiscordVersion {
                content,
                speaker,
                replying,
                attachments,
            },
        );
    }
    let mut versions: Vec<DiscordVersion> = versions.into_values().collect();
    versions.sort();
    let presence = [
        discord_model::Presence::Joined,
        discord_model::Presence::Left,
    ]
    .into_iter()
    .find(|presence| {
        let tag = presence.tag();
        exists!(pattern!(query.discord, [{ anchor @ metadata::tag: &tag }]))
    });
    let voice = presence.is_some()
        || exists!(pattern!(query.discord, [{ anchor @ metadata::tag: discord::kind_utterance }]));
    let message_ids: BTreeSet<String> = find!(
        handle: discord_model::TextHandle,
        pattern!(query.discord, [{ anchor @ discord::message_id: ?handle }])
    )
    .map(|handle| read_utf8(&query.payloads, handle, "Discord message id"))
    .collect::<Result<_>>()?;
    Ok(DiscordMessageDetail {
        author,
        channel,
        presence,
        still_speaking,
        created,
        voice,
        message_ids: message_ids.into_iter().collect(),
        versions,
    })
}

/// The [`NewsForm::Stream`] form of one version of a Discord message:
/// `[voice] <speaker> at <time>: <whole text>` for something said in a voice
/// channel, `[text] <author> at <time> (id <message id>): <whole text>` for
/// something written ([`discord_when`]), each stored attachment with the
/// `files get` that writes its bytes out. Somebody coming into or leaving the
/// voice channel is `[voice] <name> joined the voice channel at <time>` (or
/// left). The channel's numeric id is left out: the window acts on who said
/// what and when, not where Discord files it; the message id stays, because
/// replying to the message takes it.
///
/// A direct message reads as `[text]` too: the pile does not record whether
/// a channel belongs to a guild (intake knows, from the gateway's
/// `guild_id`, and does not store it), so a DM cannot be told apart here.
fn discord_stream_text(detail: &DiscordMessageDetail, version: &DiscordVersion) -> String {
    let place = if detail.voice { "voice" } else { "text" };
    if let Some(presence) = detail.presence {
        return format!(
            "[{place}] {} {} the voice channel{}",
            detail.author,
            presence.verb(),
            discord_at(detail)
        );
    }
    let mut text = format!(
        "[{place}] {}{}{}{}:",
        detail.author,
        version.speaker,
        discord_when(detail),
        version.replying
    );
    let content = version.content.trim();
    if !content.is_empty() {
        text.push(' ');
        text.push_str(content);
    }
    for attachment in &version.attachments {
        let name = &attachment.name;
        let what = match (attachment.stored, attachment.size) {
            (Some(content), _) => format!(
                "files get files:{} @-",
                crate::files::content_hash_hex(content)
            ),
            (None, Some(size)) => format!("{size} bytes, too large to store"),
            (None, None) => "not stored".to_owned(),
        };
        text.push_str(&format!(" (attachment {name}: {what})"));
    }
    let count = detail.versions.len();
    if count > 1 {
        text.push_str(&format!(" (one of {count} versions with the same time)"));
    }
    text
}

/// The `News:` line of one version of a Discord message, everything there
/// is to read of it at once: its author, channel, reply context, when it was written and
/// its Discord message id ([`discord_when`]), its whole text, which of
/// how many versions at the newest time it is when there are more, and per
/// attachment (on a line of its own) the `files get` that writes its stored
/// bytes out, or the size Discord declared for one too large to store.
/// Somebody coming into or leaving the voice channel is printed as that
/// event, never as text they wrote ([`discord_presence_text`]).
fn discord_news_text(detail: &DiscordMessageDetail, version: &DiscordVersion) -> String {
    if let Some(presence) = detail.presence {
        return format!("Discord: {}\n", discord_presence_text(detail, presence));
    }
    let count = detail.versions.len();
    let of = if count > 1 {
        format!(" (one of {count} versions with the same time)")
    } else {
        String::new()
    };
    let speaking = if detail.still_speaking {
        " (still speaking)"
    } else {
        ""
    };
    let mut text = format!(
        "Discord message from {}{} in channel {}{}{of}{speaking}{}: {}\n",
        detail.author,
        version.speaker,
        detail.channel,
        discord_when(detail),
        version.replying,
        version.content
    );
    // The bytes are in the pile, stored with the message; `files get` with
    // `@-` writes them out by content hash.
    for attachment in &version.attachments {
        let name = &attachment.name;
        match (attachment.stored, attachment.size) {
            (Some(content), _) => text.push_str(&format!(
                "  attachment {name}: files get files:{} @-\n",
                crate::files::content_hash_hex(content)
            )),
            (None, Some(size)) => text.push_str(&format!(
                "  attachment {name}: {size} bytes, too large to store\n"
            )),
            (None, None) => text.push_str(&format!("  attachment {name}: not stored\n")),
        }
    }
    text
}

/// ` at <time> (id <message id>)`: when a Discord message was written (said,
/// heard, or seen), in UTC as `discord read` prints it, and the id
/// `discord send` replies to. A window that wakes after a gap reads news
/// written long before it is read; without the time, yesterday's request
/// reads as today's. Either clause is left out when the message has none:
/// something said in a voice channel has no Discord id.
fn discord_when(detail: &DiscordMessageDetail) -> String {
    let mut text = discord_at(detail);
    if !detail.message_ids.is_empty() {
        text.push_str(&format!(" (id {})", detail.message_ids.join(", ")));
    }
    text
}

/// ` at <time>`: when a Discord message was created, in UTC as `discord
/// read` prints it; empty when no observation says.
fn discord_at(detail: &DiscordMessageDetail) -> String {
    detail
        .created
        .map(|created| {
            format!(
                " at {}",
                crate::discord::operations::format_interval(created)
            )
        })
        .unwrap_or_default()
}

/// `<name> joined the voice channel <id> at <time>` (or left): what
/// somebody did, and when it was seen. The time is part of the event, since
/// a report can hold several changes of one member, and a window may read
/// it long after they happened.
fn discord_presence_text(
    detail: &DiscordMessageDetail,
    presence: discord_model::Presence,
) -> String {
    format!(
        "{} {} the voice channel {}{}",
        detail.author,
        presence.verb(),
        detail.channel,
        discord_at(detail)
    )
}

/// Discord messages in the order they were written, said or seen: by when
/// they were created (Discord's time for a message, when an utterance began,
/// when a presence change was seen), then by anchor. Anchors are hashes and
/// say nothing of time, and for one member coming into and leaving the voice
/// channel the order is what tells whether they are there now.
/// When a Discord message (or a heard sentence) was created: the earliest
/// creation its observations claim.
fn discord_created(query: &OrientQuery<'_>, anchor: Id) -> Option<Epoch> {
    discord_line_created(query, anchor)
        .into_iter()
        .filter_map(|created| created.try_from_inline::<(Epoch, Epoch)>().ok())
        .map(|(from, _)| from)
        .min()
}

/// Every creation time a Discord line's observations claim: a message's
/// (exclusive or shared) by its anchor, a sentence's (exclusive or shared)
/// by its own id.
fn discord_line_created(query: &OrientQuery<'_>, anchor: Id) -> Vec<IntervalValue> {
    let mut created = Vec::new();
    for tag in [archive::kind_message, discord::kind_exclusive_message] {
        created.extend(find!(
            created: IntervalValue,
            pattern!(query.discord, [{
                _?observation @
                metadata::tag: &tag,
                discord::message: anchor,
                metadata::created_at: ?created,
            }])
        ));
    }
    for tag in [
        discord::kind_heard_sentence,
        discord::kind_exclusive_sentence,
    ] {
        created.extend(find!(
            created: IntervalValue,
            pattern!(query.discord, [{
                anchor @
                metadata::tag: &tag,
                metadata::created_at: ?created,
            }])
        ));
    }
    created
}

fn discord_in_order(query: &OrientQuery<'_>, anchors: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut timed: Vec<(Option<i128>, Id)> = anchors
        .into_iter()
        .map(|anchor| {
            let created = discord_line_created(query, anchor)
                .into_iter()
                .filter_map(interval_key)
                .min();
            (created, anchor)
        })
        .collect();
    timed.sort();
    timed.into_iter().map(|(_, anchor)| anchor).collect()
}

/// Render the same unread native Mail projection that drives `orient wait`.
fn render_native_mail(
    query: &OrientQuery<'_>,
    persona: Option<Id>,
    limit: usize,
) -> Result<(String, BTreeSet<Id>)> {
    use std::fmt::Write as _;

    let mut out = String::new();
    let Some(persona) = persona else {
        writeln!(out, "Mail:").unwrap();
        writeln!(
            out,
            "- Unavailable: no persona (pass --persona <label-or-hex> or set $PERSONA)"
        )
        .unwrap();
        return Ok((out, BTreeSet::new()));
    };

    let mut rows = native_unread_mail(query, persona)?
        .into_iter()
        .collect::<Vec<_>>();
    rows.sort_by_key(|(wire, summary)| {
        (
            std::cmp::Reverse(summary.claimed_at),
            std::cmp::Reverse(*wire),
        )
    });

    writeln!(
        out,
        "Mail (unread for {}):",
        read_native_person_label(query, persona)?
    )
    .unwrap();
    if rows.is_empty() {
        writeln!(out, "- None").unwrap();
        return Ok((out, BTreeSet::new()));
    }
    let now = now_key()?;
    let mut shown = BTreeSet::new();
    for (wire, summary) in rows.into_iter().take(limit) {
        shown.insert(wire);
        let age = summary
            .claimed_at
            .map(|at| format_age(now, at))
            .unwrap_or_else(|| "?".to_owned());
        let from = summary
            .from
            .map(|handle| read_utf8(&query.payloads, handle, "Mail From"))
            .transpose()?
            .unwrap_or_else(|| "(no From)".to_owned());
        let subject = read_utf8(&query.payloads, summary.subject, "Mail subject")?;
        writeln!(out, "- [{}] {} {} — {}", fmt_id(wire), age, from, subject,).unwrap();
    }
    Ok((out, shown))
}

fn latest_goal_status<R: BlobStoreGet + triblespace::prelude::BlobStoreList>(
    query: &GoalsQuery<'_, R>,
    goal: Id,
) -> Result<Option<(Id, String, IntervalValue)>> {
    find!(
        (event: Id, status: goals::TextHandle, at: IntervalValue),
        and!(
            pattern!(query.goals, [{ ?event @
                metadata::tag: &KIND_STATUS_ID,
                board::status_of: &goal,
                board::status: ?status,
                metadata::created_at: ?at,
            }]),
            query.goals_status.has(event),
        )
    )
    .next()
    .map(|(event, status, at)| {
        Ok((
            event,
            read_utf8(&query.payloads, status, "Goals status")?,
            at,
        ))
    })
    .transpose()
}

/// The Goals section of `orient wake`, `orient goals` and `orient show`.
///
/// A payload read that `unreadable` accepts (one that cannot be had in this
/// observation) costs only what depends on it, and is said in the section: a
/// goal whose winning status text is unreadable cannot be placed in Doing or
/// Todo and is named under "Not placed"; an unreadable title or tag is shown
/// as unreadable on the goal's row. Any other error still fails the section.
fn render_native_goals_goals<R: BlobStoreGet + triblespace::prelude::BlobStoreList>(
    query: &GoalsQuery<'_, R>,
    doing_limit: usize,
    todo_limit: usize,
    unreadable: &crate::storage::Unreadable<'_>,
) -> Result<(String, BTreeSet<Id>)> {
    use std::fmt::Write as _;

    let goals = ids_of_kind(query.goals, KIND_GOAL_ID);
    // The same priority relation the Goals board reads: the current
    // priority snapshots, plus child before parent. A cycle shares the final tier; the board notes it, wake does
    // not repeat that here.
    let ranks = goals::priority_ranks(
        goals.iter().copied(),
        &goals::goal_priority_edges(query.goals),
    );
    let mut doing = Vec::<(usize, i128, Id, Option<Id>)>::new();
    let mut todo = Vec::<(usize, i128, Id, Option<Id>)>::new();
    let mut unplaced = Vec::<String>::new();
    for task in goals {
        let status = match latest_goal_status(query, task) {
            Ok(status) => status,
            Err(error) => match unreadable(&error) {
                Some(reason) => {
                    unplaced.push(format!(
                        "- [{}] status not readable in this snapshot ({reason})",
                        fmt_id(task)
                    ));
                    continue;
                }
                None => return Err(error),
            },
        };
        let (status_event, status, status_at) = status
            .map(|(event, value, at)| (Some(event), value.to_ascii_lowercase(), interval_key(at)))
            .unwrap_or_else(|| (None, "todo".to_owned(), None));
        let created = find!(
            at: IntervalValue,
            pattern!(query.goals, [{ task @ metadata::created_at: ?at }])
        )
        .filter_map(interval_key)
        .min()
        .unwrap_or(0);
        let key = status_at.unwrap_or(created);
        let rank = ranks.get(&task).copied().unwrap_or(usize::MAX);
        match status.as_str() {
            "doing" => doing.push((rank, key, task, status_event)),
            "todo" => todo.push((rank, key, task, status_event)),
            _ => {}
        }
    }
    let compare = |left: &(usize, i128, Id, Option<Id>), right: &(usize, i128, Id, Option<Id>)| {
        left.0
            .cmp(&right.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| left.2.cmp(&right.2))
    };
    doing.sort_by(compare);
    todo.sort_by(compare);

    let mut out = String::new();
    let mut shown = BTreeSet::new();
    let not_placed = |out: &mut String| {
        if !unplaced.is_empty() {
            writeln!(out, "Not placed ({}):", unplaced.len()).unwrap();
            for line in &unplaced {
                writeln!(out, "{line}").unwrap();
            }
        }
    };
    let row = |task: Id| goal_row(query, task, unreadable, None);
    writeln!(out, "Goals:").unwrap();
    if doing.is_empty() && todo.is_empty() {
        writeln!(out, "- No goals.").unwrap();
        not_placed(&mut out);
        return Ok((out, shown));
    }
    writeln!(
        out,
        "Doing ({} of {}):",
        doing.len().min(doing_limit),
        doing.len()
    )
    .unwrap();
    if doing.is_empty() {
        writeln!(out, "- None").unwrap();
    } else {
        for (_, _, task, status_event) in doing.into_iter().take(doing_limit) {
            shown.insert(task);
            shown.extend(status_event);
            writeln!(out, "{}", row(task)?).unwrap();
        }
    }
    writeln!(
        out,
        "Todo ({} of {}):",
        todo.len().min(todo_limit),
        todo.len()
    )
    .unwrap();
    if todo.is_empty() {
        writeln!(out, "- None").unwrap();
    } else {
        for (_, _, task, status_event) in todo.into_iter().take(todo_limit) {
            shown.insert(task);
            shown.extend(status_event);
            writeln!(out, "{}", row(task)?).unwrap();
        }
    }
    not_placed(&mut out);
    Ok((out, shown))
}

/// One goal's wake row: `- [id] title #tags`. An unreadable title or tag that
/// `unreadable` accepts is said on the row; any other error fails it. `skip`
/// leaves one tag out, for a section that already names it.
fn goal_row<R: BlobStoreGet + triblespace::prelude::BlobStoreList>(
    query: &GoalsQuery<'_, R>,
    task: Id,
    unreadable: &crate::storage::Unreadable<'_>,
    skip: Option<&str>,
) -> Result<String> {
    let title = match native_task_title(query, task) {
        Ok(title) => title,
        Err(error) => match unreadable(&error) {
            Some(reason) => format!("(title not readable: {reason})"),
            None => return Err(error),
        },
    };
    // Each tag is asked about on its own, so every unreadable tag name
    // surfaces in one pass rather than one per presentable render.
    let mut tags = Vec::new();
    let mut unread = Vec::new();
    for handle in find!(
        tag: goals::TextHandle,
        pattern!(query.goals, [{ task @ board::tag: ?tag }])
    ) {
        match read_utf8(&query.payloads, handle, "Goals tag") {
            Ok(tag) if Some(tag.as_str()) == skip => {}
            Ok(tag) => tags.push(tag),
            Err(error) => match unreadable(&error) {
                Some(reason) => unread.push(reason),
                None => return Err(error),
            },
        }
    }
    let mut tags = render_tags(&tags);
    if !unread.is_empty() {
        tags.push_str(&format!(
            " ({} tag(s) not readable: {})",
            unread.len(),
            unread.join("; ")
        ));
    }
    Ok(format!("- [{}] {title}{tags}", fmt_id(task)))
}

/// The tag that makes a goal a long horizon of the wake's own.
const HORIZON_TAG: &str = "horizon";

/// When a goal last moved: its newest status event or note, whatever the
/// event's status word. A goal with neither falls back to its creation time;
/// `None` when no time on it decodes.
fn goal_last_moved<R: BlobStoreGet + triblespace::prelude::BlobStoreList>(query: &GoalsQuery<'_, R>, goal: Id) -> Option<i128> {
    find!(
        at: IntervalValue,
        pattern!(query.goals, [{ _?event @
            metadata::tag: &KIND_STATUS_ID,
            board::status_of: &goal,
            metadata::created_at: ?at,
        }])
    )
    .chain(find!(
        at: IntervalValue,
        pattern!(query.goals, [{ _?event @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            metadata::created_at: ?at,
        }])
    ))
    // Status events written before `status_of` named their goal through
    // `board::task`; they are still movements.
    .chain(find!(
        at: IntervalValue,
        pattern!(query.goals, [{ _?event @
            metadata::tag: &KIND_STATUS_ID,
            board::task: &goal,
            metadata::created_at: ?at,
        }])
    ))
    .filter_map(interval_key)
    .max()
    .or_else(|| {
        find!(
            at: IntervalValue,
            pattern!(query.goals, [{ goal @ metadata::created_at: ?at }])
        )
        .filter_map(interval_key)
        .min()
    })
}

/// "last moved N days ago", in hours under a day.
fn moved_ago(now: i128, at: Option<i128>) -> String {
    let Some(at) = at else {
        return "last moved: no readable time".to_owned();
    };
    let seconds = (now.saturating_sub(at) / 1_000_000_000).max(0);
    let (count, unit) = if seconds >= 60 * 60 * 24 {
        (seconds / (60 * 60 * 24), "day")
    } else {
        (seconds / (60 * 60), "hour")
    };
    if count == 0 {
        return "last moved less than an hour ago".to_owned();
    }
    let plural = if count == 1 { "" } else { "s" };
    format!("last moved {count} {unit}{plural} ago")
}

/// The Horizons section of `orient wake`: every goal tagged `horizon` whose
/// current status is not done, the one that has gone longest without moving
/// first, so an idle moment can ask which of them moves today. All of them
/// are shown. Under each row, its newest note's first line: a goal's title is
/// its identity and cannot change, so where a horizon stands lives in its
/// notes, and the wake has to show it. With none, the section is the empty
/// string, not an empty header. A status that cannot be read is said rather
/// than guessed at.
fn render_native_horizons<R: BlobStoreGet + triblespace::prelude::BlobStoreList>(
    query: &GoalsQuery<'_, R>,
    unreadable: &crate::storage::Unreadable<'_>,
) -> Result<String> {
    use std::fmt::Write as _;

    let mut rows = Vec::<(Option<i128>, Id)>::new();
    let mut unplaced = Vec::<String>::new();
    for goal in find!(
        goal: Id,
        pattern!(query.goals, [{ ?goal @
            metadata::tag: &KIND_GOAL_ID,
            board::tag: HORIZON_TAG,
        }])
    )
    .collect::<BTreeSet<_>>()
    {
        match latest_goal_status(query, goal) {
            Ok(Some((_, status, _))) if status.eq_ignore_ascii_case("done") => continue,
            Ok(_) => rows.push((goal_last_moved(query, goal), goal)),
            Err(error) => match unreadable(&error) {
                Some(reason) => unplaced.push(format!(
                    "- [{}] status not readable in this snapshot ({reason})",
                    fmt_id(goal)
                )),
                None => return Err(error),
            },
        }
    }
    let mut out = String::new();
    if rows.is_empty() && unplaced.is_empty() {
        return Ok(out);
    }
    // Oldest movement first; a goal with no readable time leads.
    rows.sort();
    let now = now_key()?;
    writeln!(out, "Horizons ({}, longest unmoved first):", rows.len()).unwrap();
    for (at, goal) in rows {
        let row = goal_row(query, goal, unreadable, Some(HORIZON_TAG))?;
        writeln!(out, "{row} — {}", moved_ago(now, at)).unwrap();
        if let Some(note) = newest_note_line(query, goal, unreadable)? {
            writeln!(out, "    {note}").unwrap();
        }
    }
    for line in unplaced {
        writeln!(out, "{line}").unwrap();
    }
    Ok(out)
}

/// How many characters of a note's first line a Horizons row shows.
const NOTE_LINE_CHARS: usize = 160;

/// A goal's newest note as one line: `newest note (3 Dec 2026): <first
/// line>`, the date in UTC and the first non-empty line cut to
/// [`NOTE_LINE_CHARS`] characters. Notes at the same time are not an error;
/// the larger note id is taken, and of one note's several bodies the larger
/// handle. A note whose time does not decode is skipped, as in `goals show`.
/// `None` when the goal has no note; a body that `unreadable` accepts is said.
fn newest_note_line<R: BlobStoreGet + triblespace::prelude::BlobStoreList>(
    query: &GoalsQuery<'_, R>,
    goal: Id,
    unreadable: &crate::storage::Unreadable<'_>,
) -> Result<Option<String>> {
    let newest = find!(
        (note: Id, handle: goals::TextHandle, at: IntervalValue),
        pattern!(query.goals, [{ ?note @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            board::note: ?handle,
            metadata::created_at: ?at,
        }])
    )
    .filter_map(|(note, handle, at)| {
        let (lower, _): (Epoch, Epoch) = at.try_from_inline().ok()?;
        Some((interval_key(at)?, note, handle, lower))
    })
    .max_by_key(|(key, note, handle, _)| (*key, *note, handle.raw));
    let Some((_, _, handle, at)) = newest else {
        return Ok(None);
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day, ..) = at.to_gregorian_utc();
    let date = format!(
        "{day} {} {year}",
        MONTHS[usize::from(month.clamp(1, 12)) - 1]
    );
    let line = match read_utf8(&query.payloads, handle, "Goals note") {
        Ok(text) => match text.lines().map(str::trim).find(|line| !line.is_empty()) {
            Some(line) if line.chars().count() > NOTE_LINE_CHARS => {
                format!(
                    "{}…",
                    line.chars().take(NOTE_LINE_CHARS).collect::<String>()
                )
            }
            Some(line) => line.to_owned(),
            None => "(empty)".to_owned(),
        },
        Err(error) => match unreadable(&error) {
            Some(reason) => format!("(not readable: {reason})"),
            None => return Err(error),
        },
    };
    Ok(Some(format!("newest note ({date}): {line}")))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DueHabit {
    label: String,
    nudge: String,
    /// The second this due began: the last completion plus the cooldown, or 0
    /// for an intention never completed. It is the identity of one due event,
    /// so a fresh completion and the due that follows it are a new event.
    since: i64,
    /// Addressed to the observing persona.
    targeted: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct HabitObservation {
    due: BTreeMap<Id, DueHabit>,
    attention: BTreeMap<Id, String>,
    /// Rendered neutral readings for explicit evaluated overviews only. No
    /// keyed shadow state, alert, receipt or producer lease is retained here.
    /// String equality observes changes to the displayed values as well.
    deferred: String,
    /// Intentions addressed to the observing persona.
    targeted: BTreeSet<Id>,
    /// Earliest completion-relative deadline that can change a cooling row.
    next_cooldown_at: Option<i64>,
}

/// Whether an intention addresses the observer. Attention routing is a fact
/// on the intention, not its author: an intention with no target addresses
/// everyone, and one with targets addresses exactly those. Without an
/// observer, only global intentions apply.
fn habit_addresses(facts: &FactArchive, habit: Id, persona: Option<Id>) -> bool {
    !habit_is_targeted(facts, habit)
        || persona.is_some_and(|persona| {
            exists!(pattern!(facts, [{ habit @ habit_attrs::persona: &persona }]))
        })
}

fn habit_is_targeted(facts: &FactArchive, habit: Id) -> bool {
    exists!(pattern!(facts, [{ habit @ habit_attrs::persona: _?target }]))
}

/// Prepare only the selected Habit evaluation inputs. No scripts run here:
/// a missing payload can safely retry this read against the same frozen facts.
///
/// The rows are [`habits::rows`]' own, for the intentions addressing this
/// observer, so the watcher, `habit list` and `habit due` read one liveness,
/// state, completion history and set of readings. Targeting is decided before
/// any payload is read.
fn prepare_habits(
    snapshot: &FacultySnapshot,
    facts: &FactArchive,
    persona: Option<Id>,
) -> Result<(Vec<habits::HabitRow>, HabitObservation)> {
    let rows = habits::rows_where(snapshot, facts, |habit| {
        habit_addresses(facts, habit, persona)
    })?;
    let observation = HabitObservation {
        targeted: rows
            .iter()
            .map(|row| row.id)
            .filter(|habit| habit_is_targeted(facts, *habit))
            .collect(),
        ..HabitObservation::default()
    };
    Ok((rows, observation))
}

/// Evaluate once after payload preparation succeeds. The wall clock and
/// directory stay explicit so a wait can observe temporal edges without an
/// append, and an acquisition retry cannot repeat a condition script.
fn observe_habits(
    (rows, mut observation): (Vec<habits::HabitRow>, HabitObservation),
    place: &habits::ConditionPlace,
    now_secs: i64,
) -> Result<HabitObservation> {
    for row in rows {
        let state = habits::evaluate(&row, now_secs, place);
        match &state {
            habits::State::Due => {
                let since = row
                    .next_cooldown_at()
                    .map_err(anyhow::Error::msg)?
                    .unwrap_or(0);
                // Several readings of one definition: it is due when any is,
                // and the first due reading in `habits::rows` order speaks for
                // it, the same one `habit due` announces.
                observation.due.entry(row.id).or_insert(DueHabit {
                    label: row.label.clone(),
                    nudge: row.nudge.clone(),
                    since,
                    targeted: observation.targeted.contains(&row.id),
                });
            }
            habits::State::Cooling => {
                if let Some(deadline) = row
                    .next_cooldown_at()
                    .map_err(anyhow::Error::msg)?
                    .filter(|deadline| *deadline > now_secs)
                {
                    observation.next_cooldown_at = Some(
                        observation
                            .next_cooldown_at
                            .map_or(deadline, |seen| seen.min(deadline)),
                    );
                }
            }
            habits::State::Forked(heads) => {
                observation.attention.insert(
                    row.id,
                    format!(
                        "{} [{:x}] has conflicting state heads: {}",
                        row.label,
                        row.id,
                        heads
                            .iter()
                            .map(|(id, state)| format!("{id:x}={}", state.as_str()))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
            habits::State::Unparseable(error) | habits::State::Failed(error) => {
                observation.attention.insert(
                    row.id,
                    format!("{} [{:x}] {}: {error}", row.label, row.id, state.word()),
                );
            }
            habits::State::Deferred(pending) => {
                use std::fmt::Write as _;
                writeln!(
                    observation.deferred,
                    "- {} [{:x}]: {pending}",
                    row.label, row.id
                )
                .unwrap();
            }
            habits::State::Waiting | habits::State::Paused => {}
        }
    }
    Ok(observation)
}

/// List the live intentions addressing the observer without evaluating any
/// condition. Liveness is habits' own; only labels are read, and a label that
/// cannot be read is named as such rather than failing the overview.
fn render_passive_habits<R: BlobStoreList + BlobStoreGet>(
    reader: &R,
    facts: &FactArchive,
    persona: Option<Id>,
) -> String {
    use std::fmt::Write as _;
    let mut text = String::from("Habits (passive; conditions not evaluated):\n");
    let mut count = 0;
    for habit in habits::live_definition_ids(facts) {
        if !habit_addresses(facts, habit, persona) {
            continue;
        }
        let labels: BTreeSet<habits::TextHandle> = find!(
            label: habits::TextHandle,
            pattern!(facts, [{ habit @ habit_attrs::label: ?label }])
        )
        .collect();
        for label in labels {
            let label = read_utf8(reader, label, "Habit label")
                .unwrap_or_else(|_| "(label unavailable)".to_owned());
            writeln!(text, "- [{}] {label} (not evaluated)", fmt_id(habit)).unwrap();
            count += 1;
        }
    }
    if count == 0 {
        text.push_str("- None\n");
    }
    text
}

fn render_native_habits(observation: &HabitObservation) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    writeln!(out, "Habits due:").unwrap();
    if observation.due.is_empty() {
        writeln!(out, "- None").unwrap();
    } else {
        for (id, habit) in &observation.due {
            writeln!(out, "- [{}] {}: {}", fmt_id(*id), habit.label, habit.nudge).unwrap();
        }
    }
    if !observation.attention.is_empty() {
        writeln!(out, "Habit attention:").unwrap();
        for warning in observation.attention.values() {
            writeln!(out, "- {warning}").unwrap();
        }
    }
    if !observation.deferred.is_empty() {
        writeln!(out, "Habits deferred (verdict unknown):").unwrap();
        out.push_str(&observation.deferred);
    }
    out
}

fn newly_due(previous: &HabitObservation, current: &HabitObservation) -> Vec<(Id, DueHabit)> {
    current
        .due
        .iter()
        .filter(|(id, habit)| {
            previous
                .due
                .get(*id)
                .is_none_or(|seen| seen.since != habit.since)
        })
        .map(|(id, habit)| (*id, habit.clone()))
        .collect()
}

fn newly_needing_attention(
    previous: &HabitObservation,
    current: &HabitObservation,
) -> Vec<(Id, String)> {
    current
        .attention
        .iter()
        .filter(|(id, warning)| previous.attention.get(*id) != Some(*warning))
        .map(|(id, warning)| (*id, warning.clone()))
        .collect()
}

fn push_due_news(out: &mut String, due: &[(Id, DueHabit)]) {
    use std::fmt::Write as _;
    // The label is the habit's name and `push_due_detail` spells out the nudge
    // directly below, so the hex id only cost the reader tokens.
    for (_, habit) in due {
        writeln!(out, "News: habit became due: {}", habit.label).unwrap();
    }
}

fn push_due_detail(out: &mut String, due: &[(Id, DueHabit)]) {
    use std::fmt::Write as _;
    if due.is_empty() {
        return;
    }
    writeln!(out, "\nHabits newly due:").unwrap();
    for (_, habit) in due {
        writeln!(out, "- {}: {}", habit.label, habit.nudge).unwrap();
    }
}

/// What this frame has to say about intentions: every due event not yet
/// receipted, plus warnings for intentions that newly need attention.
///
/// Due-ness is decided by RECEIPT, not by comparing against the previous
/// observation. A transition comparison answers "did this change since I last
/// looked", which is the wrong question -- an intention that fell due while
/// nothing was looking never transitions in any observation anyone holds, and
/// so was silently lost. Attention warnings keep the transition form because
/// they describe a change of condition rather than an occurrence to present.
fn render_habit_transitions(
    previous: &HabitObservation,
    current: &HabitObservation,
    presented: &FactArchive,
    recipient: Id,
) -> Option<(Rendered, Vec<(Id, i64)>)> {
    use std::fmt::Write as _;
    let (due, events) =
        render_due_habits_unreceipted(current, presented, recipient).unwrap_or_default();
    let attention = newly_needing_attention(previous, current);
    if due.is_empty() && attention.is_empty() {
        return None;
    }
    let mut out = Rendered::default();
    // The warning already names the habit and its id, so it *is* the reason;
    // the separate attention block below it only repeated the same string.
    for (_, warning) in &attention {
        writeln!(out.text, "News: habit needs attention: {warning}").unwrap();
        push_stream_line(
            &mut out.stream,
            &format!("habit needs attention: {warning}"),
        );
    }
    out.text.push_str(&due.text);
    out.stream.push_str(&due.stream);
    Some((out, events))
}

/// Every due intention this persona has not already been shown, and the due
/// events to receipt for having shown them.
///
/// This replaces two mechanisms that both existed only because the answer to
/// "has this persona seen this already?" was being inferred from process-local
/// state. A fresh `orient wait` has no such state, so an arm could either stay
/// quiet (losing an intention whose due instant fell between one wait's exit
/// and the next arm) or repeat everything unsatisfied. The old split reported
/// only intentions addressed to the observing persona at arm and left shared
/// ones to whoever saw the transition -- which resolves to NOBODY exactly when
/// the transition happened in the gap. Observed 2026-09-18:
/// `work-ledger-grooming` (`every 7d`, addressed to everyone) went due
/// unobserved and would have sat due for a week.
///
/// A receipt answers it as a fact instead, the way it already does for
/// messages: each due event has a stable identity derived from
/// `(habit, since)`, so presenting it is recorded and a rearmed watcher simply
/// does not present it again. Completion ends the due event; the next
/// recurrence has a later `since`, hence a different identity, and is
/// presented once more.
fn render_due_habits_unreceipted(
    current: &HabitObservation,
    presented: &FactArchive,
    recipient: Id,
) -> Option<(Rendered, Vec<(Id, i64)>)> {
    let due: Vec<(Id, DueHabit)> = current
        .due
        .iter()
        .filter(|(id, habit)| !habit_due_presented(presented, recipient, **id, habit.since))
        .map(|(id, habit)| (*id, habit.clone()))
        .collect();
    if due.is_empty() {
        return None;
    }
    let presented_now = due.iter().map(|(id, habit)| (*id, habit.since)).collect();
    let mut out = Rendered::default();
    push_due_news(&mut out.text, &due);
    push_due_detail(&mut out.text, &due);
    for (_, habit) in &due {
        push_stream_line(
            &mut out.stream,
            &format!("habit became due: {}: {}", habit.label, habit.nudge),
        );
    }
    Some((out, presented_now))
}

/// The receipts that decide whether a frame's due occurrences are news now.
///
/// A frame's own presentations are pinned at the snapshot its selection
/// started from. A wait keeps one selection across clock and health cuts, so
/// by the time it completes, this wait may already have presented one of its
/// due occurrences and that report's receipt been committed: by this wait,
/// or by a host's confirmation of the claim. Rendering against the frame's
/// receipts presented the same (habit, due_at) a second time (goal fd482429).
///
/// Only when the frame would present a due occurrence: decide against the
/// stored receipt projection at the newest snapshot. A receipt's writer (this
/// wait, or its host's confirmation of the claim) ensures that projection as
/// it commits, so a receipt this host wrote is already there; reading it does
/// no upkeep. A receipt whose bytes are still elsewhere stays unattached until
/// the host's maintainer attaches it, and may let an occurrence repeat
/// meanwhile. The frame's facts stay pinned: what is due, its labels and its
/// news are the frame's; only "already presented" reads newer. `None` means
/// the frame's own receipts decide.
fn newest_presentations(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
    habits: &HabitObservation,
    frame: &FactArchive,
    recipient: Id,
) -> Result<Option<ReceiptObservation>> {
    if render_due_habits_unreceipted(habits, frame, recipient).is_none() {
        return Ok(None);
    }
    let snapshot = pile.snapshot()?;
    Ok(Some(sources.presentations.observe(&snapshot)?))
}

/// Re-check directed news against the newest presentation receipts before
/// emitting a `Ready` frame (goal be7db830, symmetric with
/// [`newest_presentations`] for habits in fd482429).
///
/// A wait keeps one in-flight `WaitSelection` across clock and health cuts, so
/// its pinned `presentations` view can predate a receipt committed while that
/// selection was in flight. When `news` is a `Report` and the newest receipt
/// projection has moved ahead of the frame's presentations with any event in
/// `news` already presented, recompute `prepare_news_batch` over the frame's
/// pinned source facts using the newest receipt view.
async fn refresh_news_against_newest_presentations(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
    observation: &mut OrientObservation,
    persona_id: Id,
    news: News,
) -> Result<News> {
    let News::Report {
        recipient,
        ref events,
        ..
    } = news
    else {
        return Ok(news);
    };
    let snapshot = pile.snapshot()?;
    if observation.facts.presentations.is_current(&snapshot) {
        return Ok(news);
    }
    let newest = sources.presentations.observe(&snapshot)?;
    let newest_view = newest.view();
    if !events
        .iter()
        .any(|event| event_presented(newest_view, recipient, *event))
    {
        return Ok(news);
    }
    let budget = if sources.claimed {
        CLAIMED_NEWS_BYTES
    } else {
        usize::MAX
    };
    let recomputed = read(pile, &observation.snapshot, |reader| {
        let mut query = observation.query(reader);
        query.presentations = newest_view;
        let updated = prepare_news_batch(&query, persona_id, &mut None, budget)?;
        Ok((reader.clone(), updated))
    })
    .await;
    match recomputed {
        Ok((reader, updated)) => {
            observation.snapshot = reader;
            Ok(updated)
        }
        Err(error) if is_payload_pending(&error) => Ok(News::Quiet),
        Err(error) => Err(error),
    }
}

/// Has this observer already been shown this intention's due occurrence?
///
/// An ordinary join on what identifies the occurrence -- the intention and the
/// instant its due began. The receipt collection is private to this signing
/// key, so the observer is the descriptor's authority and needs no clause.
fn event_presented(presented: &FactArchive, recipient: Id, event: Id) -> bool {
    find!(
        receipt: Id,
        pattern!(presented, [{ ?receipt @ presentation::event: &event }])
    )
    .any(|receipt| receipt_counts_for(presented, receipt, recipient))
}

/// Does this receipt speak for `recipient`? A receipt names the persona it was
/// presented to. One naming nobody was written before receipts named their
/// recipient, or imported from the legacy ledger: it cannot say whom it was
/// for, so it counts for every persona of this signer, exactly as it did when
/// it was written. Nobody is presented an old history again.
fn receipt_counts_for(presented: &FactArchive, receipt: Id, recipient: Id) -> bool {
    exists!(pattern!(presented, [{ receipt @ presentation::persona: &recipient }]))
        || !exists!(pattern!(presented, [{ receipt @ presentation::persona: _?anyone }]))
}

fn habit_due_presented(presented: &FactArchive, recipient: Id, habit: Id, since: i64) -> bool {
    let Ok(due_at) = clock::point(Epoch::from_tai_seconds(since as f64)) else {
        return false;
    };
    find!(
        receipt: Id,
        pattern!(presented, [{ ?receipt @
            presentation::habit: &habit,
            presentation::due_at: &due_at,
        }])
    )
    .any(|receipt| receipt_counts_for(presented, receipt, recipient))
}

#[derive(Debug)]
struct PersonaNotFound(String);

impl std::fmt::Display for PersonaNotFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "no person matches '{}'", self.0)
    }
}

impl std::error::Error for PersonaNotFound {}

fn is_persona_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<PersonaNotFound>().is_some()
}

fn resolve_native_persona(query: &OrientQuery<'_>, input: &str) -> Result<Id> {
    resolve_resident_persona(query.relations, &query.payloads, input)
}

fn resolve_resident_persona<R: BlobStoreList + BlobStoreGet>(
    facts: &FactArchive,
    reader: &R,
    input: &str,
) -> Result<Id> {
    let input = input.trim();
    if let Some(id) = Id::from_hex(input) {
        // Exact anchors remain useful before a profile has arrived.
        return Ok(id);
    }
    if input.is_empty() {
        bail!("empty person selector");
    }
    let wanted = relations::lookup_key(input);
    let mut settled = Vec::new();
    let mut forked = Vec::new();
    for person in person_anchors(facts) {
        let heads = profile_heads(facts, person);
        let mut matched = false;
        for handle in profile_lookup_handles(facts, person) {
            let value = read_utf8(reader, handle, "Relations profile selector")?;
            if relations::lookup_key(&value) == wanted {
                matched = true;
                break;
            }
        }
        if !matched || lifecycle_retired(facts, person)? == Some(true) {
            continue;
        }
        if heads.len() == 1 && lifecycle_retired(facts, person)?.is_some() {
            settled.push(person);
        } else {
            forked.push(person);
        }
    }
    if !forked.is_empty() {
        bail!(
            "cannot resolve person '{input}': unreconciled Relations state on {}",
            forked
                .iter()
                .map(|id| fmt_id(*id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    match settled.as_slice() {
        [person] => Ok(*person),
        [] => Err(PersonaNotFound(input.to_owned()).into()),
        _ => bail!(
            "multiple people match '{input}': {}",
            settled
                .iter()
                .map(|id| fmt_id(*id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn native_person_label_handle(
    query: &OrientQuery<'_>,
    person: Id,
) -> Result<Option<relations::TextHandle>> {
    let heads = profile_heads(query.relations, person);
    let [head] = heads.as_slice() else {
        return Ok(None);
    };
    let head = *head;
    Ok(find!(
        handle: relations::TextHandle,
        pattern!(query.relations, [{ head @ metadata::name: ?handle }])
    )
    .min_by_key(|handle| handle.raw))
}

fn read_native_person_label(query: &OrientQuery<'_>, person: Id) -> Result<String> {
    native_person_label_handle(query, person)?
        .map(|handle| read_utf8(&query.payloads, handle, "Relations person label"))
        .transpose()
        .map(|label| label.unwrap_or_else(|| fmt_id(person)))
}

fn persona_keys(query: &OrientQuery<'_>, persona: Id) -> Result<HashSet<String>> {
    profile_lookup_handles(query.relations, persona)
        .into_iter()
        .map(|handle| {
            read_utf8(&query.payloads, handle, "Relations persona selector")
                .map(|value| value.to_ascii_lowercase())
        })
        .collect()
}

/// Every Relations group whose mention addresses `persona`.
///
/// Attention is a conservative read projection, not a mutation precondition:
/// a legitimate fork in one group must not disable every watcher. We therefore
/// inspect each maximal snapshot independently, and a group addresses the
/// persona when any one of its heads contains it. Settled same-person
/// components still participate in membership, while an exact id without a
/// Relations person record simply belongs to no group yet.
fn persona_groups<P: TriblePattern>(facts: &P, persona: Id) -> Result<BTreeSet<Id>> {
    if !person_anchors(facts).contains(&persona) {
        return Ok(BTreeSet::new());
    }
    let equivalent = IdentityIndex::from_relations(facts).component(persona)?;
    Ok(group_anchors(facts)
        .into_iter()
        .filter(|group| {
            group_head_ids(facts, *group).into_iter().any(|head| {
                group_members(facts, head)
                    .iter()
                    .any(|member| equivalent.contains(member))
            })
        })
        .collect())
}

fn insert_note_goal(notes: &mut BTreeMap<Id, (Id, bool)>, note_id: Id, goal_id: Id, mention: bool) {
    notes
        .entry(note_id)
        .and_modify(|(existing, mentioned)| {
            if goal_id < *existing {
                *existing = goal_id;
            }
            *mentioned |= mention;
        })
        .or_insert((goal_id, mention));
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum CollectionSyncIssue {
    ComparisonUnavailable,
    DivergenceStalled,
    Recovered,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct CollectionSyncGroup {
    observer: String,
    peer_scope: String,
    issue: CollectionSyncIssue,
}

impl CollectionSyncGroup {
    fn reason(&self, collections: usize) -> String {
        let issue = match self.issue {
            CollectionSyncIssue::ComparisonUnavailable => {
                "collection comparisons unavailable beyond progress grace"
            }
            CollectionSyncIssue::DivergenceStalled => {
                "collections remain divergent without observed progress beyond grace"
            }
            CollectionSyncIssue::Recovered => {
                "collections recovered and converged at observed pairwise roots"
            }
        };
        format!(
            "swarm health: observer [{}] collection sync{}: {collections} {issue}",
            self.observer, self.peer_scope
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AttentionEvent {
    // Keep the selected attribution through rendering. A new lookup by id
    // alone could choose a different sender on a mixed envelope.
    Message(NativeMessage),
    Mail(Id),
    Teams(Id),
    /// A Discord message, by its stable anchor.
    Discord(Id),
    /// A voice channel that notifies others only, or is shared again
    /// ([`discord::kind_exclusive_voice_request`]): the line a non-recipient
    /// gets instead
    /// of what is said there.
    DiscordExclusive {
        event: Id,
        detail: String,
    },
    Goal {
        event: Id,
        goal: Id,
        status: String,
    },
    Note {
        note: Id,
        goal: Id,
        /// The note `@`-mentions the reader or one of its groups.
        mention: bool,
    },
    /// A goal whose title `@`-mentions the reader or one of its groups,
    /// presented once under the goal's own id.
    GoalMention {
        goal: Id,
    },
    Health {
        event: Id,
        detail: String,
        collection_group: Option<CollectionSyncGroup>,
    },
    ServiceFailure {
        event: Id,
        detail: String,
    },
    /// Another window's news path stopped beating, exited, or recovered.
    NewsPath {
        event: Id,
        window: Id,
        detail: String,
    },
}

impl AttentionEvent {
    fn id(&self) -> Id {
        match self {
            Self::Message(row) => row.id,
            Self::Mail(id) | Self::Teams(id) | Self::Discord(id) => *id,
            Self::Goal { event, .. } => *event,
            Self::Note { note, .. } => *note,
            Self::GoalMention { goal } => *goal,
            Self::Health { event, .. }
            | Self::ServiceFailure { event, .. }
            | Self::NewsPath { event, .. }
            | Self::DiscordExclusive { event, .. } => *event,
        }
    }

    fn reason(&self) -> String {
        match self {
            Self::Message(row) => format!("new message [{}]", fmt_id(row.id)),
            Self::Mail(id) => format!("new mail [{}]", fmt_id(*id)),
            Self::Teams(id) => format!("new Teams message [{}]", fmt_id(*id)),
            Self::Discord(id) => format!("new Discord message [{}]", fmt_id(*id)),
            Self::Goal {
                event,
                goal,
                status,
            } if event == goal => format!("new goal [{}] ({status})", fmt_id(*goal)),
            Self::Goal { goal, status, .. } => {
                format!("goal [{}] is now {status}", fmt_id(*goal))
            }
            Self::Note {
                note,
                goal,
                mention,
            } => format!(
                "new note [{}] on goal [{}]{}",
                fmt_id(*note),
                fmt_id(*goal),
                if *mention { " mentions you" } else { "" }
            ),
            Self::GoalMention { goal } => format!("goal [{}] mentions you", fmt_id(*goal)),
            Self::Health { detail, .. } => format!("swarm health: {detail}"),
            Self::ServiceFailure { detail, .. } => format!("native service failure: {detail}"),
            Self::NewsPath { detail, .. } | Self::DiscordExclusive { detail, .. } => detail.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct AttentionView {
    events: BTreeMap<Id, AttentionEvent>,
}

impl AttentionView {
    fn insert(&mut self, event: AttentionEvent) {
        self.events.entry(event.id()).or_insert(event);
    }

    fn ids(&self) -> impl ExactSizeIterator<Item = Id> + '_ {
        self.events.keys().copied()
    }

    fn messages_only(&self) -> bool {
        !self.events.is_empty()
            && self
                .events
                .values()
                .all(|e| matches!(e, AttentionEvent::Message(_)))
    }

    /// Everything this observer has not already been shown.
    ///
    /// An ordinary join against the receipt facts. It used to be a membership
    /// test against a set of ids, which answers only "is THIS id present" and
    /// so obliged every caller to have an id in hand before it could ask --
    /// fine for a message, which is a record with an identity, and the reason
    /// a habit's due occurrence had to be given a derived one it did not want.
    fn pending(&self, presented: &FactArchive, recipient: Id) -> Self {
        if self.events.len() <= 16 {
            return Self {
                events: self
                    .events
                    .iter()
                    .filter(|(event, _)| !event_presented(presented, recipient, **event))
                    .map(|(event, detail)| (*event, detail.clone()))
                    .collect(),
            };
        }
        // Almost every receipt names its recipient; bulk-resolve those in one
        // indexed join and only check legacy persona-less receipts for events
        // not yet covered.
        let presented_for_recipient: HashSet<Id> = find!(
            event: Id,
            pattern!(presented, [{ _?receipt @
                presentation::persona: &recipient,
                presentation::event: ?event,
            }])
        )
        .collect();
        Self {
            events: self
                .events
                .iter()
                .filter(|(event, _)| {
                    !presented_for_recipient.contains(*event)
                        && !event_presented(presented, recipient, **event)
                })
                .map(|(event, detail)| (*event, detail.clone()))
                .collect(),
        }
    }

    fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

fn merge_payload_deps(into: &ObservedStore<FacultySnapshot>, deps: &StoreDependencies) {
    let tracker = into.tracker();
    let mut read_set = tracker.lock().expect("payload read-set is not poisoned");
    read_set.blobs.union(deps.blobs.clone());
    read_set.records.union(deps.records.clone());
    read_set.locators.union(deps.locators.clone());
    read_set.capability_proofs |= deps.capability_proofs;
    read_set.all_records |= deps.all_records;
    read_set.all_blobs |= deps.all_blobs;
}

fn scoped_query<'a>(query: &'a OrientQuery<'a>) -> OrientQuery<'a> {
    OrientQuery {
        addressed_only: query.addressed_only,
        messages: query.messages,
        mail: query.mail,
        teams: query.teams,
        discord: query.discord,
        goals: query.goals,
        relations: query.relations,
        habits: query.habits,
        presentations: query.presentations,
        goals_status: query.goals_status,
        payloads: ObservedStore::new(query.payloads.clone().into_inner()),
    }
}

fn load_goals_attention(
    query: &OrientQuery<'_>,
    persona_id: Id,
    own_identities: &HashSet<Id>,
    addressees: &HashSet<Id>,
) -> Result<Vec<AttentionEvent>> {
    let mut events = Vec::new();
    // A goal is assigned to a persona by carrying one of its own labels as a
    // tag; a group name used as a tag is only a topic. Groups, and people
    // without an assignment, are addressed by `@mention` alone, and writing
    // on a goal subscribes nobody to it.
    let assignment_keys = persona_keys(query, persona_id)?;
    let matching_tag_handles =
        matching_goal_tag_handles(query, own_identities, &assignment_keys, addressees)?;

    let mut assigned_goals = HashSet::new();
    if !matching_tag_handles.is_empty() {
        for id in find!(
            id: Id,
            temp!((tag), and!(
                SortedSlice::new_unchecked(&matching_tag_handles).has(tag),
                pattern!(query.goals, [{ ?id @
                    metadata::tag: &KIND_GOAL_ID,
                    board::tag: ?tag,
                }])
            ))
        ) {
            if !assigned_goals.insert(id) {
                continue;
            }
            match latest_goal_status(&query.goals(), id)? {
                Some((event, status, _)) => {
                    let authored = exists!((by: Id), and!(
                        own_identities.has(by),
                        pattern!(query.goals, [{ event @ board::by: ?by }])
                    ));
                    if !authored {
                        events.push(AttentionEvent::Goal {
                            event,
                            goal: id,
                            status,
                        });
                    }
                }
                None => events.push(AttentionEvent::Goal {
                    event: id,
                    goal: id,
                    status: "todo".to_owned(),
                }),
            }
        }
    }

    // A goal has no author of its own: `goals add` attributes the status
    // event it writes at the goal's creation time, so that event's actor is
    // the goal's author.
    for (goal, _) in find!(
        (goal: Id, target: Id),
        and!(
            addressees.has(target),
            pattern!(query.goals, [{ ?goal @
                metadata::tag: &KIND_GOAL_ID,
                board::mention: ?target,
            }])
        )
    ) {
        let own_goal = exists!((by: Id), and!(
            own_identities.has(by),
            pattern!(query.goals, [
                { goal @ metadata::created_at: _?at },
                { _?event @
                    metadata::tag: &KIND_STATUS_ID,
                    board::status_of: &goal,
                    board::by: ?by,
                    metadata::created_at: _?at,
                },
            ])
        ));
        if !own_goal {
            events.push(AttentionEvent::GoalMention { goal });
        }
    }

    for (note, (goal, mention)) in visible_notes(
        query,
        own_identities,
        &matching_tag_handles,
        addressees,
        &assigned_goals,
    )? {
        events.push(AttentionEvent::Note {
            note,
            goal,
            mention,
        });
    }
    Ok(events)
}

/// Derive the exact attention-event set visible to one persona from the
/// current source collections. This is deliberately an ephemeral query view;
/// durable state consists only of receipt facts in the zooid's collection.
fn load_attention_view(query: &OrientQuery<'_>, persona_id: Id) -> Result<AttentionView> {
    let mut cache = None;
    load_attention_view_cached(query, persona_id, &mut cache)
}

fn load_attention_view_cached(
    query: &OrientQuery<'_>,
    persona_id: Id,
    cache: &mut Option<CachedAttention>,
) -> Result<AttentionView> {
    let slot = match cache {
        Some(existing)
            if existing.persona == persona_id
                && existing.addressed_only == query.addressed_only =>
        {
            existing
        }
        other => other.insert(CachedAttention::new(persona_id, query.addressed_only)),
    };

    let mut view = AttentionView::default();
    // Attribution is relational: settled same-person anchors are also self.
    // An absent actor remains unknown, never inferred from a shared signing key.
    let own_identities: HashSet<Id> = IdentityIndex::from_relations(query.relations)
        .component(persona_id)?
        .into_iter()
        .collect();

    if let Some(slice) = &slot.messages {
        merge_payload_deps(&query.payloads, &slice.payloads);
        for event in slice.events.iter() {
            view.insert(event.clone());
        }
    } else {
        let scoped = scoped_query(query);
        let events: Vec<AttentionEvent> = unread_messages(&scoped, persona_id)?
            .into_iter()
            .filter(|row| {
                !query.addressed_only
                    || !exists!(pattern!(query.messages, [{
                        row.id @ local_message::group_snapshot: _?s
                    }]))
            })
            .map(AttentionEvent::Message)
            .collect();
        let deps = scoped.payloads.dependencies();
        merge_payload_deps(&query.payloads, &deps);
        for event in &events {
            view.insert(event.clone());
        }
        slot.messages = Some(CachedAttentionSlice {
            events: std::sync::Arc::new(events),
            payloads: std::sync::Arc::new(deps),
        });
    }
    if query.addressed_only {
        return Ok(view);
    }

    if let Some(slice) = &slot.mail {
        merge_payload_deps(&query.payloads, &slice.payloads);
        for event in slice.events.iter() {
            view.insert(event.clone());
        }
    } else {
        let scoped = scoped_query(query);
        let events: Vec<AttentionEvent> = native_unread_mail(&scoped, persona_id)?
            .into_keys()
            .map(AttentionEvent::Mail)
            .collect();
        let deps = scoped.payloads.dependencies();
        merge_payload_deps(&query.payloads, &deps);
        for event in &events {
            view.insert(event.clone());
        }
        slot.mail = Some(CachedAttentionSlice {
            events: std::sync::Arc::new(events),
            payloads: std::sync::Arc::new(deps),
        });
    }

    if let Some(slice) = &slot.teams {
        merge_payload_deps(&query.payloads, &slice.payloads);
        for event in slice.events.iter() {
            view.insert(event.clone());
        }
    } else {
        let scoped = scoped_query(query);
        let events: Vec<AttentionEvent> = native_teams_messages(&scoped)?
            .into_iter()
            .map(AttentionEvent::Teams)
            .collect();
        let deps = scoped.payloads.dependencies();
        merge_payload_deps(&query.payloads, &deps);
        for event in &events {
            view.insert(event.clone());
        }
        slot.teams = Some(CachedAttentionSlice {
            events: std::sync::Arc::new(events),
            payloads: std::sync::Arc::new(deps),
        });
    }

    // Who may address the reader: its own identities and its groups.
    let mut addressees = own_identities.clone();
    addressees.extend(persona_groups(query.relations, persona_id)?);

    if let Some(slice) = &slot.discord {
        merge_payload_deps(&query.payloads, &slice.payloads);
        for event in slice.events.iter() {
            view.insert(event.clone());
        }
    } else {
        let scoped = scoped_query(query);
        let events: Vec<AttentionEvent> = native_discord_messages(&scoped, &addressees)
            .into_iter()
            .map(AttentionEvent::Discord)
            .collect();
        let deps = scoped.payloads.dependencies();
        merge_payload_deps(&query.payloads, &deps);
        for event in &events {
            view.insert(event.clone());
        }
        slot.discord = Some(CachedAttentionSlice {
            events: std::sync::Arc::new(events),
            payloads: std::sync::Arc::new(deps),
        });
    }

    // Exclusive voice notices depend on `now_key()` (period end transitions),
    // so they are always evaluated live against the current clock.
    for notice in discord_exclusive_notices(query, &addressees, now_key()?)? {
        view.insert(notice);
    }

    if let Some(slice) = &slot.goals {
        merge_payload_deps(&query.payloads, &slice.payloads);
        for event in slice.events.iter() {
            view.insert(event.clone());
        }
    } else {
        let scoped = scoped_query(query);
        let events = load_goals_attention(&scoped, persona_id, &own_identities, &addressees)?;
        let deps = scoped.payloads.dependencies();
        merge_payload_deps(&query.payloads, &deps);
        for event in &events {
            view.insert(event.clone());
        }
        slot.goals = Some(CachedAttentionSlice {
            events: std::sync::Arc::new(events),
            payloads: std::sync::Arc::new(deps),
        });
    }

    Ok(view)
}

fn presentation_collection_for_write(
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    collection: Collection<SimpleArchive>,
) -> Result<Collection<SimpleArchive>> {
    // Retain the root selected for this observation; never re-resolve a
    // private default at the point of presentation.
    require_presentation_write(pile, collection, signer)?;
    Ok(collection)
}

fn require_presentation_write(
    pile: &mut impl FacultyAccess,
    collection: Collection<SimpleArchive>,
    signer: &NodeKey,
) -> Result<()> {
    let key = match signer {
        NodeKey::Legacy(key) => key,
        NodeKey::Keyed(node) => {
            return pile.with_local(|local| {
                Authored::new(local, signer).check_keyed_write(collection, node)
            });
        }
    };
    if !collection
        .writer_is_admitted(&pile.snapshot()?, key.verifying_key())
        .context("check Orient presentation WRITE admission")?
    {
        bail!("Orient presentation collection requires WRITE to record Presented receipts");
    }
    Ok(())
}

fn save_presentations(
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    collection: Collection<SimpleArchive>,
    recipient: Id,
    events: impl IntoIterator<Item = Id>,
) -> Result<()> {
    let fragment = orient_model::receipt_fragment(recipient, events, clock::point_now()?);
    if fragment.facts().is_empty() {
        return Ok(());
    }
    let collection = presentation_collection_for_write(pile, signer, collection)?;
    commit_ensured(
        pile,
        signer,
        collection,
        fragment,
        "Orient presentation facts",
    )
}

/// Commit `fragment` and ensure the collection's derived views, as every
/// writer does, inside ONE local borrow: either both happen or neither, so a
/// cancellation (an observer stopping) cannot leave a committed receipt or
/// news-path record unattached. Readers do no upkeep, so this is what makes a
/// receipt count at the next observation. Resident only: the bytes were just
/// written here. A key that is not the store's host attaches nothing
/// ([`crate::storage::ensure_downstream`]); that host's maintainer does.
pub(super) fn commit_ensured(
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    collection: Collection<SimpleArchive>,
    fragment: Fragment,
    what: &str,
) -> Result<()> {
    pile.with_local(|local| {
        let mut writer = Authored::new(local, signer);
        writer
            .commit(collection, fragment)
            .with_context(|| format!("commit {what}"))?;
        writer
            .ensure_downstream(collection)
            .with_context(|| format!("{what} committed, but ensuring its derived views failed"))
    })
}

async fn cmd_baseline(
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    persona: Option<&str>,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
) -> Result<BaselineReceipt> {
    let Some(input) = persona else {
        bail!("baseline requires a persona (pass --persona <label-or-hex> or set $PERSONA)");
    };
    async {
        let health = HealthSources::open(routing, pile, signer, health_max_age)
            .await?
            .with_service_events(pile, signer, service_events_collection)
            .await?
            .observe(pile)?;
        let health_report = health.attention();
        let sources = OrientSources::open(routing, pile, signer, false).await?;
        let observation = observe_current_sources_acquiring(pile, &sources).await?;
        let (persona, events) = read(pile, &observation.snapshot, |reader| {
            let query = observation.query(reader);
            let persona = resolve_native_persona(&query, input)?;
            let view = load_attention_view(&query, persona)?;
            Ok((
                persona,
                view.ids()
                    .chain(health.recipient_attention(persona, &health_report).ids())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>(),
            ))
        })
        .await?;
        save_presentations(
            pile,
            signer,
            sources.presentations.source,
            persona,
            events.iter().copied(),
        )?;
        Ok(BaselineReceipt {
            persona,
            events: events.len(),
        })
    }
    .await
}

async fn cmd_show(
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    place: &habits::ConditionPlace,
    persona: Option<&str>,
    message_limit: usize,
    doing_limit: usize,
    todo_limit: usize,
    evaluate_habits: bool,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
    quota: &str,
    record_presented: bool,
    output: &mut Out<'_>,
) -> Result<()> {
    use std::fmt::Write as _;

    async {
        let health_sources = HealthSources::open(routing, pile, signer, health_max_age)
            .await?
            .with_service_events(pile, signer, service_events_collection)
            .await?;
        let health = health_sources.observe_acquiring(pile).await?;
        let health_report = health.report_acquiring().await?;
        for note in &health.notes {
            output.note(note.clone())?;
        }
        write_complete_report(
            output,
            &health_report.text,
            "local swarm health overview",
            &mut |_| {},
        )
        .await?;
        if let Some(input) = persona.filter(|_| record_presented) {
            match health.persona_acquiring(pile, input).await {
                Ok(recipient) => save_presentations(
                    pile,
                    signer,
                    health_sources.presentations.source,
                    recipient,
                    health_report.attention.ids(),
                )?,
                Err(error) if is_payload_pending(&error) || is_persona_not_found(&error) => {}
                Err(error) => return Err(error),
            }
        }
        let sources = OrientSources::open(routing, pile, signer, true).await?;
        let instant = clock::now()?;
        let snapshot = pile.snapshot()?;
        let seed_fact = health.reusable_rank9_fact(health_sources.health_rank9_handle(), &snapshot);
        let observation =
            observe_snapshot_acquiring_seeded(snapshot, &sources, true, seed_fact).await?;
        let (persona_id, messages, mail, habits, goals, shown) =
            read(pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                let persona_id = persona
                    .map(|input| resolve_native_persona(&query, input))
                    .transpose()?;
                let (messages, message_events) =
                    render_native_messages(&query, persona_id, message_limit)?;
                let (mail, mail_events) = render_native_mail(&query, persona_id, message_limit)?;
                let habits = if evaluate_habits {
                    Some(prepare_habits(
                        reader,
                        query
                            .habits
                            .expect("Show opens the Habit source collection"),
                        persona_id,
                    )?)
                } else {
                    None
                };
                // Show has its own pending path for a missing payload; it
                // stays strict here.
                let (goals, goal_events) =
                    render_native_goals_goals(&query.goals(), doing_limit, todo_limit, &|_| None)?;
                let shown = match persona_id {
                    Some(persona) => {
                        let candidates: BTreeSet<_> =
                            load_attention_view(&query, persona)?.ids().collect();
                        message_events
                            .into_iter()
                            .chain(mail_events)
                            .chain(goal_events)
                            .filter(|event| candidates.contains(event))
                            .collect::<Vec<_>>()
                    }
                    None => Vec::new(),
                };
                Ok((persona_id, messages, mail, habits, goals, shown))
            })
            .await?;
        let habits = match habits {
            Some(habits) => {
                render_native_habits(&observe_habits(habits, place, epoch_seconds(instant))?)
            }
            None => render_passive_habits(
                &observation.snapshot,
                observation
                    .facts
                    .habits
                    .as_ref()
                    .expect("Show opens Habits")
                    .view(),
                persona_id,
            ),
        };

        for note in &observation.notes {
            output.note(note.clone())?;
        }
        let mut report = String::new();
        writeln!(report, "Orient").unwrap();
        report.push_str(&messages);
        report.push_str(&mail);
        report.push('\n');
        report.push_str(&habits);
        report.push_str(&goals);
        report.push_str(quota);

        write_complete_report(output, &report, "Orient overview", &mut |_| {}).await?;

        if let Some(recipient) = persona_id.filter(|_| record_presented) {
            save_presentations(pile, signer, sources.presentations.source, recipient, shown)?;
        }
        Ok(())
    }
    .await
}

/// The latest Quota readings as an overview section, or nothing.
///
/// Quota is a glance, never an input the overview depends on: a host with no
/// routed Quota collection, or one holding no readings, omits the section, and
/// a failed read is one line rather than a failed overview.
fn quota_section(
    routing: &Storage,
    writer: &mut Authored<'_>,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
) -> String {
    if !matches!(routing.collection_handle(QUOTA_SCOPE_ID), Ok(Some(_))) {
        return String::new();
    }
    match clock::tai_nanoseconds_now().and_then(|now| {
        crate::quota::operations::Quota::with_storage(routing.clone()).show_in(writer, runtime, now)
    }) {
        Ok(view) => crate::quota::render::section(&view),
        Err(error) => format!("Quota:\n- (unreadable: {error:#})\n"),
    }
}

/// The [`NewsForm::Report`] form of one event: its `News:` line, carrying
/// everything there is to read of it, so that each item is printed once. A
/// message is `new message [<short id>] from <sender> at <time>: <body>` (the
/// id is what `message ack` takes, the time when it was sent); Mail its sender
/// and subject; Teams its author and text; a Discord message every distinct
/// version at its newest time ([`discord_news_text`]); every other event its
/// [`news_line`].
///
/// Bodies are read strictly, as the stream form reads them: a body not yet
/// here withholds the report rather than shortening it.
fn news_report_entry(
    query: &OrientQuery<'_>,
    event: &AttentionEvent,
    persona_id: Id,
    mail: &mut Option<BTreeMap<Id, MailSummary>>,
    teams: &mut Option<BTreeMap<Id, Vec<TeamsVersionState>>>,
) -> Result<String> {
    Ok(match event {
        AttentionEvent::Message(row) => {
            let from = read_native_person_label(query, row.from)?;
            let body = read_utf8(&query.payloads, row.body, "Message body")?;
            format!(
                "News: new message [{}] from {from}{}: {body}\n",
                fmt_short_id(row.id),
                message_sent(query, row.id)
            )
        }
        AttentionEvent::Mail(wire) => {
            if mail.is_none() {
                *mail = Some(native_unread_mail(query, persona_id)?);
            }
            let summary = mail
                .as_ref()
                .and_then(|summaries| summaries.get(wire))
                .ok_or_else(|| {
                    anyhow!("new Mail wire {} vanished from current view", fmt_id(*wire))
                })?;
            let from = summary
                .from
                .map(|handle| read_utf8(&query.payloads, handle, "Mail From"))
                .transpose()?
                .unwrap_or_else(|| "(no From)".to_owned());
            let subject = read_utf8(&query.payloads, summary.subject, "Mail subject")?;
            format!("News: {} from {from} — {subject}\n", event.reason())
        }
        AttentionEvent::Teams(message) => {
            let mut text = String::new();
            for (author, mark, content) in teams_news_versions(query, *message, teams)? {
                text.push_str(&format!(
                    "News: new Teams message from {author}{mark}: {content}\n"
                ));
            }
            text
        }
        AttentionEvent::Discord(anchor) => {
            let detail = discord_message_detail(query, *anchor)?;
            // Distinct versions that print alike (they differ in a Discord
            // attachment id, say) are counted, and printed once.
            let mut printed = BTreeSet::new();
            let mut text = String::new();
            for version in &detail.versions {
                let line = discord_news_text(&detail, version);
                if printed.insert(line.clone()) {
                    text.push_str("News: ");
                    text.push_str(&line);
                }
            }
            text
        }
        _ => format!("News: {}\n", news_line(query, event)),
    })
}

/// ` at <time>`: when a Message-faculty message was sent, the creation time
/// its envelope records, in UTC as `discord read` prints times. Empty for an
/// envelope that records none. A window that wakes after a gap tells an old
/// message from a new one by it.
fn message_sent(query: &OrientQuery<'_>, message: Id) -> String {
    find!(
        created: IntervalValue,
        pattern!(query.messages, [{ message @ metadata::created_at: ?created }])
    )
    .filter(|created| interval_key(*created).is_some())
    .min_by_key(|created| interval_key(*created))
    .map(|created| {
        format!(
            " at {}",
            crate::discord::operations::format_interval(created)
        )
    })
    .unwrap_or_default()
}

/// Longest preview one `News:` line may carry from a stored body.
///
/// News is an attention channel an agent reads a line at a time, so a bounded
/// first line is the whole point: the body stays in Goals instead of being
/// re-delivered on every wake.
const NEWS_PREVIEW_CHARS: usize = 96;

/// Longest goal title one `News:` line may carry.
const NEWS_TITLE_CHARS: usize = 72;

/// Short, still-actionable form of an id for a News line.
///
/// Goals resolves hex prefixes (`resolve_id_prefix`), so eight characters
/// remain a usable argument to `goals show`/`move`/`note` at a quarter of the
/// tokens a full id costs. The full id is printed wherever no human-readable
/// name accompanies it, because there an exact id is the only thing the reader
/// can act on.
fn fmt_short_id(id: Id) -> String {
    fmt_id(id).chars().take(8).collect()
}

/// The first non-empty line of `text`, clipped to `limit` characters.
///
/// `None` for a body with nothing to show, so callers drop the clause entirely
/// rather than printing an empty preview.
fn clip_line(text: &str, limit: usize) -> Option<String> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next()?;
    let more_lines = lines.next().is_some();
    let clipped: String = first.chars().take(limit).collect();
    let clipped_chars = clipped.chars().count();
    if clipped_chars < first.chars().count() || more_lines {
        Some(format!("{}…", clipped.trim_end()))
    } else {
        Some(clipped)
    }
}

/// Best-effort text behind a handle for a News line.
///
/// An absent or not-yet-acquired blob degrades to no preview. Propagating the
/// error instead would turn a decorative body into a `MissingBlob`, and
/// `prepare_news_once` treats that as a pending payload — withholding the whole
/// report over text the reader never had before.
fn news_text(query: &OrientQuery<'_>, handle: goals::TextHandle, label: &str) -> Option<String> {
    read_utf8(&query.payloads, handle, label).ok()
}

/// How a goal is named in a News line: `[short] "Title"` when a title reads,
/// the full id otherwise.
///
/// Open world: a goal with no `board::title`, or one whose title blob has not
/// arrived, is named by the id the reader can still act on. A placeholder word
/// would be strictly less useful than the identifier it replaced.
fn news_goal_name(query: &OrientQuery<'_>, goal: Id) -> String {
    let title = find!(
        handle: goals::TextHandle,
        pattern!(query.goals, [{ goal @ board::title: ?handle }])
    )
    .next()
    .and_then(|handle| news_text(query, handle, "Goals title"))
    .and_then(|title| clip_line(&title, NEWS_TITLE_CHARS));
    match title {
        Some(title) => format!("[{}] \"{title}\"", fmt_short_id(goal)),
        None => format!("[{}]", fmt_id(goal)),
    }
}

/// ` by <label>` when an event records an acting persona.
///
/// `board::by` is optional attribution with no workflow semantics, so an absent
/// author simply drops the clause.
fn news_actor(query: &OrientQuery<'_>, event: Id) -> String {
    find!(by: Id, pattern!(query.goals, [{ event @ board::by: ?by }]))
        .next()
        .and_then(|by| read_native_person_label(query, by).ok())
        .map(|label| format!(" by {label}"))
        .unwrap_or_default()
}

/// The lane a goal left, when the ledger records one before `current`.
///
/// One point-of-use query over the status events of a single goal — a handful
/// of rows — ordered the way the LWW register orders them, so the predecessor
/// named here is the state the winning event replaced. `None` for a goal whose
/// first status this is.
fn previous_goal_status(query: &OrientQuery<'_>, goal: Id, current: Id) -> Option<String> {
    let mut events: Vec<(i128, Id, goals::TextHandle)> = find!(
        (event: Id, status: goals::TextHandle, at: IntervalValue),
        pattern!(query.goals, [{ ?event @
            metadata::tag: &KIND_STATUS_ID,
            board::status_of: &goal,
            board::status: ?status,
            metadata::created_at: ?at,
        }])
    )
    .filter_map(|(event, status, at)| Some((interval_key(at)?, event, status)))
    .collect();
    events.sort_by_key(|(at, event, _)| (*at, *event));
    let position = events.iter().position(|(_, event, _)| *event == current)?;
    events[..position]
        .last()
        .and_then(|(_, _, status)| read_utf8(&query.payloads, *status, "Goals status").ok())
}

/// The `News:` line for one attention event, carrying the content the reader
/// would otherwise have to run another command to see.
///
/// Every lookup is a point-of-use query keyed on one entity, and this runs only
/// over *pending* events — the handful that are new since the last receipt, not
/// the candidate set. It therefore adds nothing to the per-goal scan
/// `load_attention_view` already performs on every call.
///
/// Messages, Mail, Teams and Discord are printed whole by [`news_report_entry`].
fn news_line(query: &OrientQuery<'_>, event: &AttentionEvent) -> String {
    match event {
        AttentionEvent::Message(row) => match read_native_person_label(query, row.from) {
            Ok(from) => format!("new message [{}] from {from}", fmt_short_id(row.id)),
            Err(_) => event.reason(),
        },
        AttentionEvent::Goal {
            event: status_event,
            goal,
            status,
        } if status_event == goal => {
            format!("new goal {} ({status})", news_goal_name(query, *goal))
        }
        AttentionEvent::Goal {
            event: status_event,
            goal,
            status,
        } => {
            let name = news_goal_name(query, *goal);
            let actor = news_actor(query, *status_event);
            match previous_goal_status(query, *goal, *status_event) {
                Some(previous) if !previous.eq_ignore_ascii_case(status) => {
                    format!("goal {name}: {previous} -> {status}{actor}")
                }
                _ => format!("goal {name} is now {status}{actor}"),
            }
        }
        AttentionEvent::Note {
            note,
            goal,
            mention,
        } => {
            let name = news_goal_name(query, *goal);
            let actor = news_actor(query, *note);
            let mentions = if *mention { " mentions you" } else { "" };
            let note = *note;
            let preview = find!(
                handle: goals::TextHandle,
                pattern!(query.goals, [{ note @ board::note: ?handle }])
            )
            .next()
            .and_then(|handle| news_text(query, handle, "note"))
            .and_then(|body| clip_line(&body, NEWS_PREVIEW_CHARS))
            .map(|body| format!(": {body}"))
            .unwrap_or_default();
            format!("note on {name}{actor}{mentions}{preview}")
        }
        AttentionEvent::GoalMention { goal } => {
            let goal = *goal;
            let actor = find!(
                by: Id,
                pattern!(query.goals, [
                    { goal @ metadata::created_at: _?at },
                    { _?event @
                        metadata::tag: &KIND_STATUS_ID,
                        board::status_of: &goal,
                        board::by: ?by,
                        metadata::created_at: _?at,
                    },
                ])
            )
            .next()
            .and_then(|by| read_native_person_label(query, by).ok())
            .map(|label| format!(" by {label}"))
            .unwrap_or_default();
            format!("goal {}{actor} mentions you", news_goal_name(query, goal))
        }
        AttentionEvent::Discord(_)
        | AttentionEvent::DiscordExclusive { .. }
        | AttentionEvent::Mail(_)
        | AttentionEvent::Teams(_)
        | AttentionEvent::Health { .. }
        | AttentionEvent::ServiceFailure { .. }
        | AttentionEvent::NewsPath { .. } => event.reason(),
    }
}

/// Reborrow an optional claim hook for one call, keeping the hook usable
/// across the loop's later calls.
fn reborrow_claim<'s>(
    claim: &'s mut Option<&mut dyn FnMut(&PresentationClaim) -> Result<()>>,
) -> Option<&'s mut dyn FnMut(&PresentationClaim) -> Result<()>> {
    match claim {
        Some(hook) => Some(&mut **hook),
        None => None,
    }
}

/// The receipt collection a claim was prepared for is no longer the one this
/// storage selects; nothing was recorded, and the delivery stays held.
#[derive(Debug)]
pub struct ReceiptRouteWithdrawn;
impl std::fmt::Display for ReceiptRouteWithdrawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Orient receipt collection is no longer the one the claim was prepared for; nothing recorded",
        )
    }
}
impl std::error::Error for ReceiptRouteWithdrawn {}

/// The exact Presented receipts a consuming delivery records once its report
/// is accepted: the persona it was prepared for, the receipt collection
/// selected for that observation, and the event identities, health episodes
/// and ordinary events alike. A caller keeps it beside its own record of the
/// report's outcome, so an accepted report whose receipt commit never
/// happened can be recorded later with [`Orient::present`] rather than
/// observed and delivered again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PresentationClaim {
    pub observer: Id,
    pub collection: CollectionHandle,
    pub events: Vec<Id>,
    /// Every event was a Message at selection time. Never inferred from
    /// rendered text, a later inbox snapshot, or the absence of other news.
    pub messages_only: bool,
    /// Due occurrences of intentions this report presents: each habit with
    /// the TAI second its due began. They have no event id; their receipts
    /// join on the pair ([`orient_model::habit_receipt_fragment`]).
    pub habits: Vec<(Id, i64)>,
}

enum News {
    Quiet,
    /// `text` is the [`NewsForm::Report`] form, `stream` the
    /// [`NewsForm::Stream`] form of the same events.
    Report {
        /// The persona these events were prepared for, named by their receipts.
        recipient: Id,
        text: String,
        stream: String,
        messages_only: bool,
        events: Vec<Id>,
    },
}

/// A habit report in both forms ([`NewsForm`]). Empty when there is nothing
/// to say, in both at once.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Rendered {
    text: String,
    stream: String,
}

impl Rendered {
    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn form(&self, form: NewsForm) -> &str {
        match form {
            NewsForm::Report => &self.text,
            NewsForm::Stream => &self.stream,
        }
    }
}

/// Append `item` to a stream as exactly one line: a body's own line breaks
/// become ` ¶ `, so a reader that takes each line as one message gets the
/// item whole and in one piece.
fn push_stream_line(out: &mut String, item: &str) {
    let mut first = true;
    for line in item.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if !first {
            out.push_str(" ¶ ");
        }
        out.push_str(line);
        first = false;
    }
    if !first {
        out.push('\n');
    }
}

/// The [`NewsForm::Stream`] form of directed news, in the order the report
/// form gives it: one line per item, every body whole. A Message-faculty message is
/// `<sender> at <time> (message <short id>): <text>`; a Discord message
/// `[voice|text] <speaker> at <time> (id <message id>): <text>`,
/// with the `files get` command for each stored attachment; Mail and Teams
/// carry their sender and subject or text; every other event its `News:`
/// reason, without the prefix.
///
/// It reads exactly what the report's detail reads, with the same strictness,
/// so a body not yet here withholds both forms alike.
fn render_news_stream(
    query: &OrientQuery<'_>,
    events: &[AttentionEvent],
    persona_id: Id,
) -> Result<String> {
    let mut out = String::new();
    let mut mail: Option<BTreeMap<Id, MailSummary>> = None;
    let mut teams: Option<BTreeMap<Id, Vec<TeamsVersionState>>> = None;
    for event in events {
        match event {
            AttentionEvent::Message(row) => {
                let from = read_native_person_label(query, row.from)?;
                let body = read_utf8(&query.payloads, row.body, "Message body")?;
                push_stream_line(
                    &mut out,
                    &format!(
                        "{from}{} (message {}): {body}",
                        message_sent(query, row.id),
                        fmt_short_id(row.id)
                    ),
                );
            }
            AttentionEvent::Mail(wire) => {
                if mail.is_none() {
                    mail = Some(native_unread_mail(query, persona_id)?);
                }
                let summary = mail
                    .as_ref()
                    .and_then(|summaries| summaries.get(wire))
                    .ok_or_else(|| {
                        anyhow!("new Mail wire {} vanished from current view", fmt_id(*wire))
                    })?;
                let from = summary
                    .from
                    .map(|handle| read_utf8(&query.payloads, handle, "Mail From"))
                    .transpose()?
                    .unwrap_or_else(|| "(no From)".to_owned());
                let subject = read_utf8(&query.payloads, summary.subject, "Mail subject")?;
                push_stream_line(
                    &mut out,
                    &format!("{} from {from} — {subject}", event.reason()),
                );
            }
            AttentionEvent::Teams(message) => {
                for (author, mark, content) in teams_news_versions(query, *message, &mut teams)? {
                    push_stream_line(&mut out, &format!("Teams {author}{mark}: {content}"));
                }
            }
            AttentionEvent::Discord(anchor) => {
                let detail = discord_message_detail(query, *anchor)?;
                let mut printed = BTreeSet::new();
                for version in &detail.versions {
                    let line = discord_stream_text(&detail, version);
                    if printed.insert(line.clone()) {
                        push_stream_line(&mut out, &line);
                    }
                }
            }
            _ => push_stream_line(&mut out, &news_line(query, event)),
        }
    }
    Ok(out)
}

async fn write_complete_report(
    output: &mut Out<'_>,
    report: &str,
    description: &str,
    on_delivery: &mut dyn FnMut(super::delivery::DeliveryNotice),
) -> Result<()> {
    // An accepted complete native Part is the delivery boundary. The CLI sink
    // flushes it before returning. A collecting frontend accepts it into its
    // response; this is deliberately not a remote receipt or processing ack.
    super::delivery::complete_report(output, report, description, on_delivery).await
}

fn prepare_news_once(query: &OrientQuery<'_>, persona_id: Id) -> Result<News> {
    let mut cache = None;
    prepare_news_once_cached(query, persona_id, &mut cache)
}

fn prepare_news_once_cached(
    query: &OrientQuery<'_>,
    persona_id: Id,
    cache: &mut Option<CachedAttention>,
) -> Result<News> {
    prepare_news_batch(query, persona_id, cache, usize::MAX)
}

// Leave room for report framing and the delivery nonce. Agy has clipped
// hook input at 48 KiB. Only claimed owners page; ordinary reads keep their
// existing scope. The next observation subtracts exactly the settled events.
const CLAIMED_NEWS_BYTES: usize = 40_000;

/// Messages strictly older than one delivery window (1 hour) fold into a
/// single per-source backlog summary whenever a source has more than
/// [`BACKLOG_VERBATIM_LIMIT`] older messages pending at once. Small older
/// batches (e.g., a few lines missed overnight) and undated messages stay
/// verbatim, and direct colony `Message`s are never summarized.
const BACKLOG_WINDOW_NS: i128 = 3_600 * 1_000_000_000;
const BACKLOG_VERBATIM_LIMIT: usize = 5;
const BACKLOG_MAX_PLACES_LISTED: usize = 5;

enum NewsUnit {
    Single(AttentionEvent),
    BacklogSummary {
        report_line: String,
        stream_line: String,
        events: Vec<Id>,
    },
}

fn format_backlog_places(places: &[String], noun: &str) -> String {
    if places.is_empty() {
        format!("0 named {noun}(s)")
    } else if places.len() <= BACKLOG_MAX_PLACES_LISTED {
        format!("{} {noun}(s) ({})", places.len(), places.join(", "))
    } else {
        let shown = places[..BACKLOG_MAX_PLACES_LISTED].join(", ");
        let more = places.len() - BACKLOG_MAX_PLACES_LISTED;
        format!("{} {noun}(s) ({shown}, +{more} more)", places.len())
    }
}

fn teams_activity_key(query: &OrientQuery<'_>, message: Id) -> Option<i128> {
    let present_state: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        "present".to_owned().to_blob().get_handle();
    let modified = find!(
        at: IntervalValue,
        pattern!(query.teams, [{
            _?observation @
            metadata::tag: teams::kind_message_observation,
            teams::message: message,
            teams::modified_at: ?at,
            teams::message_state: &present_state,
        }])
    )
    .filter_map(interval_key)
    .max();
    if modified.is_some() {
        return modified;
    }
    find!(
        at: IntervalValue,
        pattern!(query.teams, [{
            _?observation @
            metadata::tag: teams::kind_message_observation,
            teams::message: message,
            metadata::created_at: ?at,
            teams::message_state: &present_state,
        }])
    )
    .filter_map(interval_key)
    .max()
}

fn teams_chat_labels(query: &OrientQuery<'_>, messages: &[Id]) -> Vec<String> {
    let mut chats = BTreeSet::new();
    for &message in messages {
        for chat in find!(
            chat: Id,
            pattern!(query.teams, [{ message @ teams::chat: ?chat }])
        ) {
            chats.insert(chat);
        }
    }
    let mut labels = BTreeSet::new();
    for chat in chats {
        let label = find!(
            handle: teams_model::TextHandle,
            pattern!(query.teams, [{ chat @ teams::chat_id: ?handle }])
        )
        .next()
        .and_then(|handle| read_utf8(&query.payloads, handle, "Teams chat id").ok())
        .unwrap_or_else(|| fmt_short_id(chat));
        labels.insert(label);
    }
    labels.into_iter().collect()
}

fn discord_activity_key(query: &OrientQuery<'_>, anchor: Id) -> Option<i128> {
    let mut latest = discord_line_created(query, anchor)
        .into_iter()
        .filter_map(interval_key)
        .max();
    for tag in [archive::kind_message, discord::kind_exclusive_message] {
        for edited in find!(
            edited: IntervalValue,
            pattern!(query.discord, [{
                _?observation @
                metadata::tag: &tag,
                discord::message: anchor,
                archive::edited_at: ?edited,
            }])
        ) {
            if let Some(key) = interval_key(edited) {
                latest = Some(latest.map_or(key, |prev| prev.max(key)));
            }
        }
    }
    latest
}

fn discord_channel_labels(query: &OrientQuery<'_>, anchors: &[Id]) -> Vec<String> {
    let mut channels = BTreeSet::new();
    for &anchor in anchors {
        for channel in find!(
            channel: Id,
            pattern!(query.discord, [{
                _?observation @
                discord::message: anchor,
                discord::channel: ?channel,
            }])
        ) {
            channels.insert(channel);
        }
        for channel in find!(
            channel: Id,
            pattern!(query.discord, [{ anchor @ discord::channel: ?channel }])
        ) {
            channels.insert(channel);
        }
    }
    let mut labels = BTreeSet::new();
    for channel in channels {
        let label = find!(
            handle: discord_model::TextHandle,
            pattern!(query.discord, [{ channel @ discord::channel_id: ?handle }])
        )
        .next()
        .and_then(|handle| read_utf8(&query.payloads, handle, "Discord channel id").ok())
        .unwrap_or_else(|| fmt_short_id(channel));
        labels.insert(label);
    }
    labels.into_iter().collect()
}

fn prepare_news_batch(
    query: &OrientQuery<'_>,
    persona_id: Id,
    cache: &mut Option<CachedAttention>,
    budget: usize,
) -> Result<News> {
    prepare_news_batch_at(query, persona_id, cache, budget, now_key()?)
}

fn prepare_news_batch_at(
    query: &OrientQuery<'_>,
    persona_id: Id,
    cache: &mut Option<CachedAttention>,
    budget: usize,
    now: i128,
) -> Result<News> {
    let candidates = load_attention_view_cached(query, persona_id, cache)?;
    let pending = candidates.pending(query.presentations, persona_id);
    if pending.is_empty() {
        return Ok(News::Quiet);
    }

    let cutoff = now.saturating_sub(BACKLOG_WINDOW_NS);
    let mut messages = Vec::new();
    let mut mail_ids = Vec::new();
    let mut teams_ids = Vec::new();
    let mut other = Vec::new();
    let mut discord_ids = Vec::new();

    for event in pending.events.values() {
        match event {
            AttentionEvent::Message(_) => messages.push(event.clone()),
            AttentionEvent::Mail(wire) => mail_ids.push(*wire),
            AttentionEvent::Teams(message) => teams_ids.push(*message),
            AttentionEvent::Discord(anchor) => discord_ids.push(*anchor),
            _ => other.push(event.clone()),
        }
    }

    let mut units: Vec<NewsUnit> = Vec::new();
    let mut mail: Option<BTreeMap<Id, MailSummary>> = None;

    // 1. Direct colony messages first, never summarized.
    for event in messages {
        units.push(NewsUnit::Single(event));
    }

    // 2. Mail: summarize > BACKLOG_VERBATIM_LIMIT unread messages older than the window.
    if mail_ids.len() > BACKLOG_VERBATIM_LIMIT {
        let summaries = native_unread_mail(query, persona_id)?;
        let mut old: Vec<(i128, Id)> = Vec::new();
        let mut fresh: Vec<Id> = Vec::new();
        for wire in &mail_ids {
            match summaries.get(wire).and_then(|summary| summary.claimed_at) {
                Some(at) if at < cutoff => old.push((at, *wire)),
                _ => fresh.push(*wire),
            }
        }
        mail = Some(summaries);
        if old.len() > BACKLOG_VERBATIM_LIMIT {
            let min_at = old.iter().map(|(at, _)| *at).min().unwrap();
            let max_at = old.iter().map(|(at, _)| *at).max().unwrap();
            let body = format!(
                "Mail backlog: {} older message(s) from {} to {} (use mail_list to inspect)",
                old.len(),
                exclusive_time_text(min_at),
                exclusive_time_text(max_at),
            );
            units.push(NewsUnit::BacklogSummary {
                report_line: format!(
                    "News: {body}
"
                ),
                stream_line: body,
                events: old.into_iter().map(|(_, id)| id).collect(),
            });
            for wire in fresh {
                units.push(NewsUnit::Single(AttentionEvent::Mail(wire)));
            }
        } else {
            for wire in mail_ids {
                units.push(NewsUnit::Single(AttentionEvent::Mail(wire)));
            }
        }
    } else {
        for wire in mail_ids {
            units.push(NewsUnit::Single(AttentionEvent::Mail(wire)));
        }
    }

    // 3. Teams: summarize > BACKLOG_VERBATIM_LIMIT messages older than the window
    // without fetching message bodies.
    if teams_ids.len() > BACKLOG_VERBATIM_LIMIT {
        let mut old: Vec<(i128, Id)> = Vec::new();
        let mut fresh: Vec<Id> = Vec::new();
        for message in &teams_ids {
            match teams_activity_key(query, *message) {
                Some(at) if at < cutoff => old.push((at, *message)),
                _ => fresh.push(*message),
            }
        }
        if old.len() > BACKLOG_VERBATIM_LIMIT {
            let min_at = old.iter().map(|(at, _)| *at).min().unwrap();
            let max_at = old.iter().map(|(at, _)| *at).max().unwrap();
            let old_ids: Vec<Id> = old.into_iter().map(|(_, id)| id).collect();
            let chats = teams_chat_labels(query, &old_ids);
            let places = format_backlog_places(&chats, "chat");
            let body = format!(
                "Teams backlog: {} older message(s) across {places} from {} to {} (use teams_read to inspect)",
                old_ids.len(),
                exclusive_time_text(min_at),
                exclusive_time_text(max_at),
            );
            units.push(NewsUnit::BacklogSummary {
                report_line: format!(
                    "News: {body}
"
                ),
                stream_line: body,
                events: old_ids,
            });
            for message in fresh {
                units.push(NewsUnit::Single(AttentionEvent::Teams(message)));
            }
        } else {
            for message in teams_ids {
                units.push(NewsUnit::Single(AttentionEvent::Teams(message)));
            }
        }
    } else {
        for message in teams_ids {
            units.push(NewsUnit::Single(AttentionEvent::Teams(message)));
        }
    }

    // 4. Other non-Discord events (exclusive notices, goals, notes).
    for event in other {
        units.push(NewsUnit::Single(event));
    }

    // 5. Discord last: summarize > BACKLOG_VERBATIM_LIMIT older messages without
    // reading their content blobs, then render remaining lines in time order.
    if discord_ids.len() > BACKLOG_VERBATIM_LIMIT {
        let mut old: Vec<(i128, Id)> = Vec::new();
        let mut fresh: Vec<Id> = Vec::new();
        for anchor in &discord_ids {
            match discord_activity_key(query, *anchor) {
                Some(at) if at < cutoff => old.push((at, *anchor)),
                _ => fresh.push(*anchor),
            }
        }
        if old.len() > BACKLOG_VERBATIM_LIMIT {
            let min_at = old.iter().map(|(at, _)| *at).min().unwrap();
            let max_at = old.iter().map(|(at, _)| *at).max().unwrap();
            let old_ids: Vec<Id> = old.into_iter().map(|(_, id)| id).collect();
            let channels = discord_channel_labels(query, &old_ids);
            let places = format_backlog_places(&channels, "channel");
            let body = format!(
                "Discord backlog: {} older message(s) across {places} from {} to {} (use discord_read to inspect)",
                old_ids.len(),
                exclusive_time_text(min_at),
                exclusive_time_text(max_at),
            );
            units.push(NewsUnit::BacklogSummary {
                report_line: format!(
                    "News: {body}
"
                ),
                stream_line: body,
                events: old_ids,
            });
            for anchor in discord_in_order(query, fresh) {
                units.push(NewsUnit::Single(AttentionEvent::Discord(anchor)));
            }
        } else {
            for anchor in discord_in_order(query, discord_ids) {
                units.push(NewsUnit::Single(AttentionEvent::Discord(anchor)));
            }
        }
    } else {
        for anchor in discord_in_order(query, discord_ids) {
            units.push(NewsUnit::Single(AttentionEvent::Discord(anchor)));
        }
    }

    let mut text = String::new();
    let mut teams_cache: Option<BTreeMap<Id, Vec<TeamsVersionState>>> = None;
    let mut count = 0;
    for unit in &units {
        let entry = match unit {
            NewsUnit::Single(event) => {
                news_report_entry(query, event, persona_id, &mut mail, &mut teams_cache)?
            }
            NewsUnit::BacklogSummary { report_line, .. } => report_line.clone(),
        };
        // A single large event or summary goes whole, never a partial body with
        // a receipt for the rest. The provider can defer it to stdin.
        if count != 0 && text.len().saturating_add(entry.len()) > budget {
            break;
        }
        text.push_str(&entry);
        count += 1;
        if text.len() >= budget {
            break;
        }
    }

    let selected = &units[..count];
    let mut stream = String::new();
    let mut selected_events = BTreeSet::new();
    let mut messages_only = true;
    for unit in selected {
        match unit {
            NewsUnit::Single(event) => {
                stream.push_str(&render_news_stream(
                    query,
                    std::slice::from_ref(event),
                    persona_id,
                )?);
                selected_events.insert(event.id());
                if !matches!(event, AttentionEvent::Message(_)) {
                    messages_only = false;
                }
            }
            NewsUnit::BacklogSummary {
                stream_line,
                events,
                ..
            } => {
                push_stream_line(&mut stream, stream_line);
                selected_events.extend(events.iter().copied());
                messages_only = false;
            }
        }
    }

    Ok(News::Report {
        recipient: persona_id,
        text,
        stream,
        messages_only,
        events: selected_events.into_iter().collect(),
    })
}

/// Record that these due events were presented to this persona.
///
/// A habit report is not news and must never acknowledge a message body the
/// reader did not see -- that is why the two are receipted separately rather
/// than folded into one fragment. What it DOES acknowledge is itself: the due
/// events it just displayed, so a rearmed watcher does not display them again.
fn commit_habit_receipts(
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    collection: Collection<SimpleArchive>,
    recipient: Id,
    due: &[(Id, i64)],
) -> Result<()> {
    if due.is_empty() {
        return Ok(());
    }
    let mut pairs = Vec::with_capacity(due.len());
    for (habit, since) in due {
        pairs.push((
            *habit,
            clock::point(Epoch::from_tai_seconds(*since as f64))?,
        ));
    }
    let collection = presentation_collection_for_write(pile, signer, collection)?;
    let fragment = orient_model::habit_receipt_fragment(recipient, pairs, clock::point_now()?);
    commit_ensured(
        pile,
        signer,
        collection,
        fragment,
        "Orient habit presentation facts",
    )
}

/// A habit report delivered with directed news, or alone: its text in the
/// frame's form, the persona it was prepared for and the due occurrences it
/// presents. Its receipts are recorded exactly where the news receipts are:
/// after the sink accepts the report, or by the host on its confirmation.
#[derive(Clone, Copy, Debug)]
pub(super) struct HabitPrefix<'a> {
    text: &'a str,
    recipient: Option<Id>,
    due: &'a [(Id, i64)],
}

impl<'a> HabitPrefix<'a> {
    pub(super) const NONE: HabitPrefix<'static> = HabitPrefix {
        text: "",
        recipient: None,
        due: &[],
    };

    fn of(report: &'a Rendered, form: NewsForm, recipient: Id, due: &'a [(Id, i64)]) -> Self {
        Self {
            text: report.form(form),
            recipient: Some(recipient),
            due,
        }
    }
}

async fn apply_prepared_news<S: FacultyAccess>(
    pile: &mut S,
    signer: &NodeKey,
    collection: Collection<SimpleArchive>,
    peek: bool,
    prepared: &News,
    prefix: &str,
    form: NewsForm,
    output: &mut Out<'_>,
    on_delivery: &mut dyn FnMut(&mut S, &NodeKey, super::delivery::DeliveryNotice),
) -> Result<()> {
    apply_prepared_news_claimed(
        pile,
        signer,
        collection,
        peek,
        prepared,
        HabitPrefix {
            text: prefix,
            recipient: None,
            due: &[],
        },
        form,
        output,
        on_delivery,
        None,
        false,
    )
    .await
}

/// [`apply_prepared_news`], handing `on_claim` the exact receipts it will
/// record after acceptance, before any byte of the report reaches `output`:
/// the news events and the due occurrences of `habits`, which comes first in
/// the report or is the whole of it. With `host_records`, the caller records
/// them itself ([`Orient::present`]) once it has established acceptance, so
/// none are committed here: a host whose acceptance is a later confirmation,
/// not the sink's return. Every report a host records is claimed, a
/// habit-only one too.
#[allow(clippy::too_many_arguments)]
async fn apply_prepared_news_claimed<S: FacultyAccess>(
    pile: &mut S,
    signer: &NodeKey,
    collection: Collection<SimpleArchive>,
    peek: bool,
    prepared: &News,
    habits: HabitPrefix<'_>,
    form: NewsForm,
    output: &mut Out<'_>,
    on_delivery: &mut dyn FnMut(&mut S, &NodeKey, super::delivery::DeliveryNotice),
    mut on_claim: Option<&mut dyn FnMut(&PresentationClaim) -> Result<()>>,
    host_records: bool,
) -> Result<()> {
    let (recipient, events, text, description) = match prepared {
        News::Report {
            recipient,
            text,
            stream,
            events,
            ..
        } => {
            if habits.recipient.is_some_and(|habits| habits != *recipient) {
                bail!("a habit report prepared for another persona than its news");
            }
            let text = match form {
                NewsForm::Report => text,
                NewsForm::Stream => stream,
            };
            (
                Some(*recipient),
                events.as_slice(),
                text.as_str(),
                "Orient news report",
            )
        }
        News::Quiet if habits.text.is_empty() => return Ok(()),
        News::Quiet => (habits.recipient, &[][..], "", "Orient habit report"),
    };
    // Do not deliver consuming news that this principal cannot record.
    // Target production authority is independent and may be remote.
    let receipt_collection =
        if !peek && (host_records || !events.is_empty() || !habits.due.is_empty()) {
            Some(presentation_collection_for_write(pile, signer, collection)?)
        } else {
            None
        };
    let recipient = match (recipient, receipt_collection) {
        (Some(recipient), _) => Some(recipient),
        (None, None) => None,
        (None, Some(_)) => bail!("an Orient habit report to record names no recipient"),
    };
    if host_records && receipt_collection.is_none() {
        bail!("a host-recorded Orient delivery must consume (no peek)");
    }
    if let (Some(collection), Some(recipient), Some(on_claim)) =
        (receipt_collection, recipient, on_claim.as_mut())
    {
        on_claim(&PresentationClaim {
            observer: recipient,
            collection: collection.handle(),
            messages_only: matches!(
                prepared,
                News::Report {
                    messages_only: true,
                    ..
                }
            ) && habits.text.is_empty(),
            events: events.to_vec(),
            habits: habits.due.to_vec(),
        })?;
    }
    let mut complete = String::with_capacity(habits.text.len() + text.len());
    complete.push_str(habits.text);
    complete.push_str(text);
    write_complete_report(output, &complete, description, &mut |notice| {
        on_delivery(pile, signer, notice)
    })
    .await?;
    if let (Some(collection), Some(recipient)) =
        (receipt_collection.filter(|_| !host_records), recipient)
    {
        // Observation bytes stay frozen; Presented time is after the
        // accepted output. A failed receipt commit never replays here.
        if !events.is_empty() {
            let fragment = orient_model::receipt_fragment(
                recipient,
                events.iter().copied(),
                clock::point_now()?,
            );
            commit_ensured(
                pile,
                signer,
                collection,
                fragment,
                "Orient presentation facts",
            )?;
        }
        // A habit report is not news and never acknowledges a message body
        // the reader did not see: its own receipts are a separate fragment.
        commit_habit_receipts(pile, signer, collection, recipient, habits.due)?;
    }
    Ok(())
}

/// One-shot `wait`: acquire selected payloads, report pending attention
/// tersely, and only then record presentation. No provider means quiet pending,
/// not acknowledgment of a body the recipient never saw.
async fn cmd_poll(
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    persona: Option<&str>,
    peek: bool,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
    output: &mut Out<'_>,
) -> Result<()> {
    cmd_poll_claimed(
        routing,
        pile,
        signer,
        persona,
        peek,
        health_max_age,
        service_events_collection,
        output,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cmd_poll_claimed(
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    persona: Option<&str>,
    peek: bool,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
    output: &mut Out<'_>,
    mut claim: Option<&mut dyn FnMut(&PresentationClaim) -> Result<()>>,
) -> Result<()> {
    let Some(input) = persona else {
        bail!("poll requires a persona (pass --persona <label-or-hex> or set $PERSONA)");
    };
    async {
        let mut health = HealthSources::open(routing, pile, signer, health_max_age)
            .await?
            .with_service_events(pile, signer, service_events_collection)
            .await?;
        if health
            .poll_in_claimed(
                pile,
                signer,
                input,
                peek,
                NewsForm::Report,
                output,
                reborrow_claim(&mut claim),
                false,
            )
            .await?
            .0
        {
            return Ok(());
        }
        let sources = OrientSources::open(routing, pile, signer, false).await?;
        let snapshot = pile.snapshot()?;
        let seed_fact = health.reusable_rank9_fact(&snapshot);
        let observation =
            match observe_snapshot_acquiring_seeded(snapshot, &sources, true, seed_fact).await {
            Ok(observation) => observation,
            Err(error) if is_preparation_pending(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        let prepared = read(pile, &observation.snapshot, |reader| {
            let query = observation.query(reader);
            let persona = resolve_native_persona(&query, input)?;
            prepare_news_once(&query, persona)
        })
        .await;
        let news = match prepared {
            Ok(prepared) => prepared,
            Err(error) if is_payload_pending(&error) || is_persona_not_found(&error) => {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        // News over what is here says so beside it; a quiet poll stays quiet.
        if matches!(news, News::Report { .. }) {
            for note in &observation.notes {
                output.note(note.clone())?;
            }
        }
        apply_prepared_news_claimed(
            pile,
            signer,
            sources.presentations.source,
            peek,
            &news,
            HabitPrefix::NONE,
            NewsForm::Report,
            output,
            &mut |_, _, _| {},
            reborrow_claim(&mut claim),
            false,
        )
        .await?;
        Ok(())
    }
    .await
}

/// One event of a persona's attention set ([`Orient::attention`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttentionItem {
    /// The event's id: a message's, a Discord message anchor's, a goal
    /// status event's.
    pub id: Id,
    /// Its `News:` lines, as a report shows them.
    pub text: String,
    /// A message: in the set until the persona acknowledges it.
    pub message: bool,
    /// When it happened, where Orient knows: a Discord line's creation.
    pub at: Option<Epoch>,
}

async fn cmd_attention(
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    input: &str,
) -> Result<Option<Vec<AttentionItem>>> {
    let sources = OrientSources::open(routing, pile, signer, false).await?;
    let observation = match observe_current_sources_acquiring(pile, &sources).await {
        Ok(observation) => observation,
        Err(error) if is_preparation_pending(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let items = read(pile, &observation.snapshot, |reader| {
        let query = observation.query(reader);
        let persona = resolve_native_persona(&query, input)?;
        attention_items(&query, persona)
    })
    .await;
    match items {
        Ok(items) => Ok(Some(items)),
        Err(error) if is_payload_pending(&error) || is_persona_not_found(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The attention set in the order a report gives it: Discord last, in the
/// order it happened, everything else by id.
fn attention_items(query: &OrientQuery<'_>, persona: Id) -> Result<Vec<AttentionItem>> {
    let candidates = load_attention_view(query, persona)?;
    let discord = discord_in_order(
        query,
        candidates.events.values().filter_map(|event| match event {
            AttentionEvent::Discord(anchor) => Some(*anchor),
            _ => None,
        }),
    );
    let ordered: Vec<AttentionEvent> = candidates
        .events
        .values()
        .filter(|event| !matches!(event, AttentionEvent::Discord(_)))
        .cloned()
        .chain(discord.into_iter().map(AttentionEvent::Discord))
        .collect();
    let mut mail = None;
    ordered
        .iter()
        .map(|event| {
            Ok(AttentionItem {
                id: event.id(),
                text: news_report_entry(query, event, persona, &mut mail, &mut None)?,
                message: matches!(event, AttentionEvent::Message(_)),
                at: match event {
                    AttentionEvent::Discord(anchor) => discord_created(query, *anchor),
                    _ => None,
                },
            })
        })
        .collect()
}

struct WaitOutcome {
    news_printed: bool,
    view_pending: bool,
    had_ready_frame: bool,
}

struct WaitFrame {
    watermark: FacultySnapshot,
    observation: OrientObservation,
    persona: Id,
    habits: HabitObservation,
    news: News,
}

/// One exact in-flight selection. Clock boundaries poll this handle again;
/// they never replace it with another blocking worker. The owning wait joins
/// it before returning, including on cancellation and publication failure.
struct WaitSelection {
    snapshot: FacultySnapshot,
    control: triblespace::core::repo::async_store::AcquiringReadControl,
    task: tokio::task::JoinHandle<Result<OrientObservation>>,
}

impl WaitSelection {
    #[cfg(test)]
    fn start(
        snapshot: FacultySnapshot,
        sources: &OrientSources,
        previous: Option<&OrientObservation>,
        parent: Option<triblespace::core::repo::async_store::AcquiringReadControl>,
    ) -> Self {
        Self::start_seeded(snapshot, sources, previous, parent, None)
    }

    fn start_seeded(
        snapshot: FacultySnapshot,
        sources: &OrientSources,
        previous: Option<&OrientObservation>,
        parent: Option<triblespace::core::repo::async_store::AcquiringReadControl>,
        seed_fact: Option<(CollectionHandle, OrientFact)>,
    ) -> Self {
        use triblespace::core::repo::async_store::AcquiringReadControl;
        // The wait already races the frame against its absolute deadline.
        // If the worker races that same timer, it can fail a descriptor read
        // just before the owner cancels and joins it, turning a quiet timeout
        // into a failed settlement. Keep cancellation shared across both.
        let control = match parent {
            Some(control) => control.without_deadline(),
            None => AcquiringReadControl::new(None),
        };
        let previous = previous.map(PreviousObservation::from_observation);
        Self {
            task: start_observation(
                snapshot.clone(),
                sources,
                true,
                previous,
                Some(control.clone()),
                seed_fact,
            ),
            snapshot,
            control,
        }
    }
}

/// Test equipment: tells the test each time a selection starts, and holds the
/// first one started after [`SelectionHold::arm`] until the test releases it.
/// Its snapshot is already fixed when it is held, so a test can commit to the
/// pile meanwhile and then let an older selection complete.
#[cfg(test)]
pub(super) struct SelectionHold {
    started: Box<dyn Fn(bool) + Send + Sync>,
    armed: std::sync::atomic::AtomicBool,
    release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

#[cfg(test)]
impl SelectionHold {
    pub(super) fn new(
        started: impl Fn(bool) + Send + Sync + 'static,
        release: std::sync::mpsc::Receiver<()>,
    ) -> Self {
        Self {
            started: Box::new(started),
            armed: std::sync::atomic::AtomicBool::new(false),
            release: std::sync::Mutex::new(Some(release)),
        }
    }

    pub(super) fn arm(&self) {
        self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn enter(&self) {
        let held = self.armed.swap(false, std::sync::atomic::Ordering::SeqCst);
        (self.started)(held);
        if held {
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                // Bounded, so a failed test cannot leave the wait's
                // settlement joining this task forever.
                let _ = release.recv_timeout(Duration::from_secs(60));
            }
        }
    }
}

struct PendingWaitFrame {
    claimed: bool,
    watermark: FacultySnapshot,
    reason: PendingWaitReason,
    /// An exact failed read can make progress when a provider appears even
    /// though the pile prefix is unchanged. Projection absence cannot.
    missing: Option<MissingBlob>,
    /// Keep the actual immutable targets selected before payload acquisition.
    /// Retrying a body or persona label must not replace these target views.
    observation: Option<OrientObservation>,
    /// The persona this observation resolved, once it did.
    persona: Option<Id>,
    /// Habit readiness depends on the Habit source alone: the observation
    /// evaluated at this watermark once persona and Habit payloads were
    /// readable, kept across pure body retries so no condition script reruns,
    /// and cleared whenever persona or preparation is pending again.
    habits: Option<HabitObservation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingWaitReason {
    /// A required descriptor or selected input cannot yet be read.
    Preparation,
    /// The persona selector cannot yet be resolved in this observation.
    PersonaSelection,
    /// The persona is settled, but another selected payload is unavailable.
    Payload,
}

impl PendingWaitFrame {
    fn awaiting_view(watermark: FacultySnapshot, reason: PendingWaitReason) -> Self {
        Self {
            claimed: false,
            watermark,
            reason,
            missing: None,
            observation: None,
            persona: None,
            habits: None,
        }
    }
}

/// Whether anything a preparation could depend on changed: used only while no
/// observation was selected yet (a descriptor or registration still missing),
/// so there is no read-set to scope the check to. Once an observation exists,
/// its own dependencies decide ([`OrientObservation::is_current`]).
fn wait_storage_changed(sampled: &FacultySnapshot, previous: &FacultySnapshot) -> bool {
    let changes = sampled.changes_since(previous);
    // Blob changes stay conservative: a new fallback occurrence can repair a
    // previously unusable member even when no new content hash was added.
    // Generic authority has no clock expiry, and WANT is not a query input.
    changes.contains(StoreChanges::BLOBS)
        || changes.contains(StoreChanges::COLLECTION_RECORDS)
        || changes.contains(StoreChanges::CAPABILITY_PROOFS)
}

fn pending_blob(error: &anyhow::Error) -> Option<MissingBlob> {
    recovery_causes(error).find_map(|source| {
        source.downcast_ref::<MissingBlob>().copied().or_else(|| {
            match source.downcast_ref::<CollectionRealizationError>() {
                Some(CollectionRealizationError::MissingDependency { member }) => {
                    Some(MissingBlob {
                        handle: Inline::new(member.raw),
                    })
                }
                _ => None,
            }
        })
    })
}

enum WaitFrameLoad {
    Pending(PendingWaitFrame),
    Ready(WaitFrame),
    /// No input of the ready observation changed.
    /// Keep the ready observation and its application-time Habit context.
    Retained(FacultySnapshot),
}

impl WaitFrameLoad {
    fn watermark_snapshot(&self) -> &FacultySnapshot {
        match self {
            Self::Pending(pending) => &pending.watermark,
            Self::Ready(frame) => &frame.watermark,
            Self::Retained(snapshot) => snapshot,
        }
    }
}

#[cfg(test)]
async fn load_wait_frame(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
    snapshot: FacultySnapshot,
    pending: &mut Option<PendingWaitFrame>,
    selection: &mut Option<WaitSelection>,
    current: Option<&OrientObservation>,
    place: &habits::ConditionPlace,
    persona_input: &str,
    evaluated_at: Epoch,
) -> Result<WaitFrameLoad> {
    load_wait_frame_seeded(
        pile,
        sources,
        snapshot,
        pending,
        selection,
        current,
        None,
        place,
        persona_input,
        evaluated_at,
    )
    .await
}

async fn load_wait_frame_seeded(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
    snapshot: FacultySnapshot,
    pending: &mut Option<PendingWaitFrame>,
    selection: &mut Option<WaitSelection>,
    current: Option<&OrientObservation>,
    seed_fact: Option<(CollectionHandle, OrientFact)>,
    place: &habits::ConditionPlace,
    persona_input: &str,
    evaluated_at: Epoch,
) -> Result<WaitFrameLoad> {
    // The observation and polling baseline are the same immutable prefix.
    // Later selected-payload acquisition cannot swallow a concurrent append.
    let selected = selection.get_or_insert_with(|| {
        WaitSelection::start_seeded(snapshot, sources, current, pile.read_control(), seed_fact)
    });
    let result = (&mut selected.task)
        .await
        .context("join frozen Orient wait selection");
    let snapshot = selection.take().expect("owned selection").snapshot;
    let observation = match result? {
        Ok(observation) => observation,
        Err(error) if is_preparation_pending(&error) => {
            let mut fresh =
                PendingWaitFrame::awaiting_view(snapshot, PendingWaitReason::Preparation);
            fresh.missing = pending_blob(&error);
            return Ok(WaitFrameLoad::Pending(fresh));
        }
        Err(error) => return Err(error),
    };
    // The fresh frame lives in the caller's slot while its payloads are read,
    // so a boundary that cancels the read keeps what the read had already
    // resolved: the persona and the habit observation.
    let mut fresh = PendingWaitFrame::awaiting_view(snapshot, PendingWaitReason::Payload);
    fresh.claimed = sources.claimed;
    fresh.observation = Some(observation);
    let slot = pending.insert(fresh);
    match resume_wait_payloads(pile, slot, place, persona_input, evaluated_at).await? {
        Some(frame) => {
            pending.take();
            Ok(WaitFrameLoad::Ready(frame))
        }
        None => Ok(WaitFrameLoad::Pending(
            pending.take().expect("pending payload frame"),
        )),
    }
}

/// Retry only the selected immutable inputs. This borrows the cached view so a
/// health deadline can cancel the network read without losing that selection.
async fn resume_wait_payloads<S>(
    pile: &mut S,
    pending: &mut PendingWaitFrame,
    place: &habits::ConditionPlace,
    persona_input: &str,
    instant: Epoch,
) -> Result<Option<WaitFrame>>
where
    S: SnapshotSource<Snapshot = FacultySnapshot>
        + triblespace::core::repo::async_store::AsyncBlobStoreAcquire,
{
    let observation = pending
        .observation
        .as_mut()
        .expect("payload continuation retains its selected views");
    let (persona, reader) = match read(pile, &observation.snapshot, |reader| {
        let persona = resolve_native_persona(&observation.query(reader), persona_input)?;
        Ok((persona, reader.clone()))
    })
    .await
    {
        Ok(persona) => persona,
        Err(error) if is_payload_pending(&error) || is_persona_not_found(&error) => {
            pending.reason = PendingWaitReason::PersonaSelection;
            pending.missing = pending_blob(&error);
            // A different persona would select different intentions.
            pending.persona = None;
            pending.habits = None;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    observation.snapshot = reader;
    pending.persona = Some(persona);
    // Habit readiness comes first and depends on the Habit source alone.
    // Evaluate it once at this watermark; a pure body retry reuses it and
    // reruns no condition script. An observer that opened no Habit source
    // (a passive notification owner) runs no condition and has nothing due.
    if pending.habits.is_none() && observation.facts.habits.is_none() {
        pending.habits = Some(HabitObservation::default());
    }
    if pending.habits.is_none() {
        let prepared = read(pile, &observation.snapshot, |reader| {
            let query = observation.query(reader);
            let habits = prepare_habits(
                reader,
                query
                    .habits
                    .expect("Wait opens the Habit source collection"),
                Some(persona),
            )?;
            Ok((reader.clone(), habits))
        })
        .await;
        let (reader, habits) = match prepared {
            Ok(prepared) => prepared,
            Err(error) if is_payload_pending(&error) => {
                pending.reason = PendingWaitReason::Payload;
                pending.missing = pending_blob(&error);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        // Retain acquired bytes for later timer-driven Habit evaluation. The
        // selected target views and polling watermark remain untouched.
        observation.snapshot = reader;
        pending.habits = Some(observe_habits(habits, place, epoch_seconds(instant))?);
    }
    // News readiness depends on the directed-news bodies. A missing body
    // keeps the frame pending without discarding the habit observation.
    let attention_cache = observation.attention.take();
    let prepared = read(pile, &observation.snapshot, |reader| {
        let query = observation.query(reader);
        let mut cache = attention_cache.clone();
        let budget = if pending.claimed {
            CLAIMED_NEWS_BYTES
        } else {
            usize::MAX
        };
        let news = prepare_news_batch(&query, persona, &mut cache, budget)?;
        Ok((reader.clone(), news, cache))
    })
    .await;
    let (reader, news, cache) = match prepared {
        Ok(prepared) => prepared,
        Err(error) if is_payload_pending(&error) => {
            observation.attention = attention_cache;
            pending.reason = PendingWaitReason::Payload;
            pending.missing = pending_blob(&error);
            return Ok(None);
        }
        Err(error) => {
            observation.attention = attention_cache;
            return Err(error);
        }
    };
    observation.attention = cache;
    observation.snapshot = reader;
    let habits = pending
        .habits
        .take()
        .expect("habit readiness precedes news readiness");
    Ok(Some(WaitFrame {
        watermark: pending.watermark.clone(),
        observation: pending
            .observation
            .take()
            .expect("selected payloads are ready"),
        persona,
        habits,
        news,
    }))
}

fn observe_habits_in_observation(
    observation: &OrientObservation,
    place: &habits::ConditionPlace,
    now_secs: i64,
    persona: Id,
) -> Result<HabitObservation> {
    let Some(facts) = observation.facts.habits.as_ref() else {
        // No Habit source was opened: no condition runs, nothing is due.
        return Ok(HabitObservation::default());
    };
    observe_habits(
        prepare_habits(&observation.snapshot, facts.view(), Some(persona))?,
        place,
        now_secs,
    )
}

/// A timer sweep refreshes the same selected Habit context whose cached
/// evaluation it replaces. A newer pending frame may already have readable
/// habits even while its news body is missing; never copy an evaluation of
/// `current` into that frame. Pure payload retries do not call this function.
fn sweep_wait_habits<'a>(
    current: &'a OrientObservation,
    persona: Id,
    pending: &'a mut Option<PendingWaitFrame>,
    place: &habits::ConditionPlace,
    now_secs: i64,
) -> Result<(HabitObservation, Id, &'a FactArchive)> {
    if let Some(pending) = pending.as_mut() {
        if let (Some(selected_persona), Some(_), Some(observation)) = (
            pending.persona,
            pending.habits.as_ref(),
            pending.observation.as_ref(),
        ) {
            let habits =
                observe_habits_in_observation(observation, place, now_secs, selected_persona)?;
            pending.habits = Some(habits.clone());
            return Ok((
                habits,
                selected_persona,
                observation.facts.presentations.view(),
            ));
        }
    }
    let habits = observe_habits_in_observation(current, place, now_secs, persona)?;
    Ok((habits, persona, current.facts.presentations.view()))
}

/// Selected payload acquisition yields at a local health
/// validity boundary. Completed cache work remains reusable when the caller
/// re-observes health before resuming this attention view.
#[cfg(test)]
async fn load_wait_frame_before_health_deadline(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
    snapshot: FacultySnapshot,
    pending: &mut Option<PendingWaitFrame>,
    selection: &mut Option<WaitSelection>,
    current: Option<&OrientObservation>,
    place: &habits::ConditionPlace,
    persona_input: &str,
    next_health_change: Option<Epoch>,
    evaluated_at: Epoch,
) -> Result<Option<WaitFrameLoad>> {
    load_wait_frame_before_health_deadline_seeded(
        pile,
        sources,
        snapshot,
        pending,
        selection,
        current,
        None,
        place,
        persona_input,
        next_health_change,
        evaluated_at,
    )
    .await
}

async fn load_wait_frame_before_health_deadline_seeded(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
    mut snapshot: FacultySnapshot,
    pending: &mut Option<PendingWaitFrame>,
    selection: &mut Option<WaitSelection>,
    current: Option<&OrientObservation>,
    seed_fact: Option<(CollectionHandle, OrientFact)>,
    place: &habits::ConditionPlace,
    persona_input: &str,
    next_health_change: Option<Epoch>,
    mut evaluated_at: Epoch,
) -> Result<Option<WaitFrameLoad>> {
    let unchanged = selection.is_none()
        && pending.as_ref().is_some_and(|pending| {
            pending.observation.as_ref().map_or_else(
                || !wait_storage_changed(&snapshot, &pending.watermark),
                |observation| observation.is_current(&snapshot),
            )
        });
    if unchanged {
        let cached = pending.as_mut().expect("unchanged pending frame exists");
        if cached.observation.is_some() {
            // A selected observation whose payload read failed or was cut at
            // a boundary is retried; the persona and habits it already
            // resolved are reused.
            let ready = tokio::select! {
                boundary = health::deadline(next_health_change) => {
                    boundary?;
                    return Ok(None);
                }
                frame = resume_wait_payloads(
                    pile, cached, place, persona_input, evaluated_at,
                ) => frame?,
            };
            return Ok(Some(match ready {
                Some(frame) => WaitFrameLoad::Ready(frame),
                None => WaitFrameLoad::Pending(pending.take().expect("pending payload")),
            }));
        }
        if let Some(missing) = cached.missing {
            // An exact preparation dependency can also become available from
            // a new provider. Retry that handle, not the entire preparation.
            let acquired = tokio::select! {
                boundary = health::deadline(next_health_change) => {
                    boundary?;
                    return Ok(None);
                }
                bytes = pile.acquire(missing.handle) => bytes?,
            };
            if acquired.is_none() {
                return Ok(Some(WaitFrameLoad::Pending(
                    pending.take().expect("pending preparation dependency"),
                )));
            }
            // No observation was selected yet. Retry preparation at the
            // prefix containing the acquired dependency, not the old snapshot
            // which necessarily still lacks it. This starts a fresh application
            // evaluation as well; selected-payload retries above keep their time.
            evaluated_at = clock::now()?;
            snapshot = pile.snapshot()?;
        } else {
            // Nothing in this outcome performs I/O: absent projection records
            // or an absent persona require a different store observation.
            return Ok(Some(WaitFrameLoad::Pending(
                pending.take().expect("unchanged pending observation"),
            )));
        }
    }
    tokio::select! {
        boundary = health::deadline(next_health_change) => {
            boundary?;
            Ok(None)
        }
        frame = load_wait_frame_seeded(pile, sources, snapshot, pending, selection, current, seed_fact, place, persona_input, evaluated_at) => frame.map(Some),
    }
}

/// One pass of a wait: read the stored views and select a frame from them.
/// The pass does no upkeep. Each input's writer ensures its derived views as
/// it commits, and the host's maintainer attaches what arrives by sync, so a
/// pass only reads. A ready observation none of whose inputs changed in
/// `snapshot` is retained as it is; anything else is selected again, and a
/// foundation no stored attachment reaches yet is named in the observation's
/// notes rather than read from its raw bytes.
async fn prepare_wait_frame_before_health_deadline(
    pile: &mut impl FacultyAccess,
    sources: &OrientSources,
    snapshot: FacultySnapshot,
    pending: &mut Option<PendingWaitFrame>,
    selection: &mut Option<WaitSelection>,
    current: Option<&OrientObservation>,
    seed_fact: Option<(CollectionHandle, OrientFact)>,
    place: &habits::ConditionPlace,
    persona_input: &str,
    next_health_change: Option<Epoch>,
    timeout_at: Option<tokio::time::Instant>,
    evaluated_at: Epoch,
) -> Result<Option<WaitFrameLoad>> {
    // Reuse only a fully ready view, never a pending payload.
    if pending.is_none() && current.is_some_and(|current| current.is_current(&snapshot)) {
        return Ok(Some(WaitFrameLoad::Retained(snapshot)));
    }
    tokio::select! {
        _ = wait_timeout_deadline(timeout_at) => Ok(None),
        frame = load_wait_frame_before_health_deadline_seeded(
            pile, sources, snapshot, pending, selection, current, seed_fact, place, persona_input,
            next_health_change, evaluated_at,
        ) => frame,
    }
}

/// The command budget is monotonic; wall-clock corrections only affect the
/// health/Habit deadlines, never how long a bounded wait may run.
async fn wait_timeout_deadline(timeout_at: Option<tokio::time::Instant>) {
    match timeout_at {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn cmd_wait(
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    place: &habits::ConditionPlace,
    persona: Option<&str>,
    options: &WaitOptions,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
    output: &mut Out<'_>,
) -> Result<()> {
    cmd_observe(
        false,
        routing,
        pile,
        signer,
        place,
        persona,
        options,
        health_max_age,
        service_events_collection,
        false,
        None,
        output,
        None,
    )
    .await
}

/// Both frontends use the same state machine. Continuous observation does not
/// re-open the pile, re-arm already-due habits, or discard pending reads after
/// a delivery. Successful output still precedes the existing receipt COMMIT.
async fn cmd_observe(
    addressed_only: bool,
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    place: &habits::ConditionPlace,
    persona: Option<&str>,
    options: &WaitOptions,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
    continuous: bool,
    deadline: Option<Instant>,
    output: &mut Out<'_>,
    claim: Option<&mut dyn FnMut(&PresentationClaim) -> Result<()>>,
) -> Result<()> {
    let outcome = observe_wait(
        addressed_only,
        routing,
        pile,
        signer,
        place,
        persona,
        options,
        health_max_age,
        service_events_collection,
        continuous,
        deadline,
        output,
        claim,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .await?;
    if !continuous && !outcome.news_printed {
        output.line(outcome.timeout_text())?;
    }
    Ok(())
}

async fn observe_wait(
    addressed_only: bool,
    routing: &Storage,
    pile: &mut impl FacultyAccess,
    signer: &NodeKey,
    place: &habits::ConditionPlace,
    persona: Option<&str>,
    options: &WaitOptions,
    health_max_age: Duration,
    service_events_collection: Option<CollectionHandle>,
    continuous: bool,
    deadline: Option<Instant>,
    output: &mut Out<'_>,
    mut claim: Option<&mut dyn FnMut(&PresentationClaim) -> Result<()>>,
    #[cfg(test)] quiet_snapshot: Option<&next::quiet_snapshot_test::Rendezvous>,
    #[cfg(test)] selection_hold: Option<&std::sync::Arc<SelectionHold>>,
) -> Result<WaitOutcome> {
    let host_records = claim.is_some();
    use futures_util::FutureExt;
    let Some(persona_input) = persona else {
        bail!("wait requires a persona (pass --persona <label-or-hex> or set $PERSONA)");
    };
    let timeout = deadline
        .map(|end| end.saturating_duration_since(Instant::now()))
        .or(options.timeout);
    let form = options.form;
    let mut health = HealthSources::open(routing, pile, signer, health_max_age)
        .await?
        .with_service_events(pile, signer, service_events_collection)
        .await?;
    health.addressed_only = addressed_only;
    if continuous {
        // A continuous observer is a window's news path and beats for it; a
        // one-shot wait is not one.
        health.start_beating();
    }
    let mut selection = None;
    let result = std::panic::AssertUnwindSafe(async {
        let poll = options.poll_interval.max(Duration::from_millis(1));
        let start = Instant::now();
        let timeout_at = deadline
            .map(tokio::time::Instant::from_std)
            .or_else(|| timeout.map(|timeout| tokio::time::Instant::now() + timeout));
        let mut view_pending;
        let mut next_health_change;
        let mut pending_frame: Option<PendingWaitFrame> = None;
        let mut first_read_spent = false;
        // While directed news is still pending, the persona's own clocks keep
        // running against the pending observation. Their baseline and sweep
        // cadence mirror the ready frame's.
        let mut pending_habits_seen: Option<HabitObservation> = None;
        let mut last_pending_sweep = Instant::now();
        let mut workspace_checked = None;

        let mut sources = loop {
            routing.validate_workspace_checked(
                pile,
                signer.id().host(),
                &mut workspace_checked,
            )?;
            let (fired, deadline) = health
                .poll_in_claimed(
                    pile,
                    signer,
                    persona_input,
                    false,
                    form,
                    output,
                    reborrow_claim(&mut claim),
                    host_records,
                )
                .await?;
            next_health_change = deadline;
            if fired && !continuous {
                return Ok(WaitOutcome {
                    news_printed: true,
                    view_pending: false,
                    had_ready_frame: true,
                });
            }
            tokio::select! {
                _ = wait_timeout_deadline(timeout_at) => return Ok(WaitOutcome {
                    news_printed: false,
                    view_pending: true,
                    had_ready_frame: false,
                }),
                boundary = health::deadline(next_health_change) => { boundary?; }
                sources = OrientSources::open(routing, pile, signer, if addressed_only { HabitSelection::None } else { options.habit_selection() }) => break sources?,
            }
        };
        sources.addressed_only = addressed_only;
        sources.claimed = host_records;
        #[cfg(test)]
        let sources = OrientSources {
            selection_hold: selection_hold.cloned(),
            ..sources
        };
        // Keep the prefix which selected these target views as the polling
        // watermark, including while their lazy payload reads are pending.
        let initial = loop {
            routing.validate_workspace_checked(
                pile,
                signer.id().host(),
                &mut workspace_checked,
            )?;
            let (fired, deadline) = health
                .poll_in_claimed(
                    pile,
                    signer,
                    persona_input,
                    false,
                    form,
                    output,
                    reborrow_claim(&mut claim),
                    host_records,
                )
                .await?;
            next_health_change = deadline;
            if fired && !continuous {
                return Ok(WaitOutcome {
                    news_printed: true,
                    view_pending: false,
                    had_ready_frame: true,
                });
            }
            let evaluated_at = clock::now()?;
            let sampled = pile.snapshot()?;
            let probe = RefreshProbe::begin(
                "ordinary",
                &sampled,
                pending_frame.as_ref().map(|pending| &pending.watermark),
                pending_frame.as_ref(),
            );
            // A pending body fetch yields at the next habit deadline as well
            // as at the health boundary, so the clock gets its turn. The very
            // first read, before any frame is retained, gets one poll interval,
            // so a stalled body cannot keep the persona's clocks unobserved. A
            // retry keeps the health boundary when its baseline has no deadline
            // (empty or script-only intentions) or no baseline exists yet, so a
            // body or preparation payload that answers within its budget lands.
            // So does a view selection cut by the cap: the poll interval is
            // granted once, or a selection slower than one interval never lands.
            let boundary = match pending_habit_deadline(
                continuous,
                pending_frame
                    .as_ref()
                    .and_then(|pending| pending.habits.as_ref()),
                &pending_habits_seen,
            ) {
                Some(deadline) => earliest(next_health_change, Some(deadline)),
                None if pending_frame.is_none() && !first_read_spent => {
                    first_read_spent = true;
                    let first_read = Epoch::from_tai_seconds(
                        clock::now()?.to_tai_seconds() + poll.as_secs_f64(),
                    );
                    earliest(next_health_change, Some(first_read))
                }
                None => next_health_change,
            };
            let seed_fact = health.reusable_rank9_fact(&sampled);
            let attempt = prepare_wait_frame_before_health_deadline(
                pile,
                &sources,
                sampled,
                &mut pending_frame,
                &mut selection,
                None,
                seed_fact,
                place,
                persona_input,
                boundary,
                timeout_at,
                evaluated_at,
            )
            .await;
            if let Some(probe) = &probe {
                probe.frame(None, &attempt);
            }
            if let Some(attempt) = attempt? {
                match attempt {
                    WaitFrameLoad::Ready(frame) => {
                        pending_frame = None;
                        view_pending = false;
                        break frame;
                    }
                    WaitFrameLoad::Pending(pending) => {
                        if matches!(
                            pending.reason,
                            PendingWaitReason::PersonaSelection | PendingWaitReason::Preparation
                        ) {
                            // Stop this context's clock without forgetting a
                            // daemon's already-announced due occurrences.
                            invalidate_pending_habit_context(continuous, &mut pending_habits_seen);
                        }
                        pending_frame = Some(pending);
                    }
                    WaitFrameLoad::Retained(_) => {
                        unreachable!("initial preparation has no ready observation to retain")
                    }
                }
            }
            // A retained frame without a habit observation (its intentions'
            // own payloads are still missing) carries no clock: an older
            // baseline's deadline must not keep cutting its reads.
            if pending_frame
                .as_ref()
                .is_some_and(|pending| pending.habits.is_none())
            {
                invalidate_pending_habit_context(continuous, &mut pending_habits_seen);
            }
            // Whether the read returned pending or was cut at the boundary,
            // the retained frame is what the persona's clocks run against.
            let mut swept: Option<(HabitObservation, Rendered, Vec<(Id, i64)>, Id)> = None;
            if let Some(pending) = pending_frame.as_ref() {
                if let (Some(persona), Some(habits), Some(observation)) = (
                    pending.persona,
                    pending.habits.as_ref(),
                    pending.observation.as_ref(),
                ) {
                    match &pending_habits_seen {
                        None => {
                            // An intention already due when the watcher arms,
                            // shared or addressed, is presented at once, even
                            // while a news body is still pending -- and
                            // receipted, so a rearmed watcher does not present
                            // the same occurrence again.
                            let newest = newest_presentations(
                                pile,
                                &sources,
                                habits,
                                observation.facts.presentations.view(),
                                persona,
                            )?;
                            let (due_report, due_events) = render_due_habits_unreceipted(
                                habits,
                                newest.as_ref().map_or(
                                    observation.facts.presentations.view(),
                                    ReceiptObservation::view,
                                ),
                                persona,
                            )
                            .unwrap_or_default();
                            pending_habits_seen = Some(habits.clone());
                            last_pending_sweep = Instant::now();
                            if !due_report.is_empty() {
                                apply_prepared_news_claimed(
                                    pile,
                                    signer,
                                    sources.presentations.source,
                                    false,
                                    &News::Quiet,
                                    HabitPrefix::of(&due_report, form, persona, &due_events),
                                    form,
                                    output,
                                    &mut health::path_observer(health.news_path_target()),
                                    reborrow_claim(&mut claim),
                                    host_records,
                                )
                                .await?;
                                if !continuous {
                                    return Ok(WaitOutcome {
                                        news_printed: true,
                                        view_pending: true,
                                        had_ready_frame: false,
                                    });
                                }
                            }
                        }
                        Some(seen) => {
                            let now_secs = epoch_seconds(clock::now()?);
                            let cooldown_elapsed = seen
                                .next_cooldown_at
                                .is_some_and(|deadline| now_secs >= deadline);
                            let periodic_condition_check =
                                last_pending_sweep.elapsed() >= Duration::from_secs(60);
                            if cooldown_elapsed || periodic_condition_check {
                                let current_habits = observe_habits_in_observation(
                                    observation,
                                    place,
                                    now_secs,
                                    persona,
                                )?;
                                let newest = newest_presentations(
                                    pile,
                                    &sources,
                                    &current_habits,
                                    observation.facts.presentations.view(),
                                    persona,
                                )?;
                                let (habit_report, due_events) = render_habit_transitions(
                                    seen,
                                    &current_habits,
                                    newest.as_ref().map_or(
                                        observation.facts.presentations.view(),
                                        ReceiptObservation::view,
                                    ),
                                    persona,
                                )
                                .unwrap_or_default();
                                swept = Some((current_habits, habit_report, due_events, persona));
                            } else if continuous {
                                // A newly readable pending frame may contain
                                // a completion or a new due occurrence even
                                // while its directed-news body is unavailable.
                                let newest = newest_presentations(
                                    pile,
                                    &sources,
                                    habits,
                                    observation.facts.presentations.view(),
                                    persona,
                                )?;
                                let (report, due_events) = render_habit_transitions(
                                    seen,
                                    habits,
                                    newest.as_ref().map_or(
                                        observation.facts.presentations.view(),
                                        ReceiptObservation::view,
                                    ),
                                    persona,
                                )
                                .unwrap_or_default();
                                if seen != habits {
                                    swept = Some((habits.clone(), report, due_events, persona));
                                }
                            }
                        }
                    }
                }
            }
            if let Some((current_habits, habit_report, swept_events, recipient)) = swept {
                // The sweep's observation is what the retained frame carries
                // into Ready, so Ready compares against what was last seen and
                // never against the observation its first preparation cached.
                if let Some(pending) = pending_frame.as_mut() {
                    pending.habits = Some(current_habits.clone());
                }
                pending_habits_seen = Some(current_habits);
                last_pending_sweep = Instant::now();
                if !habit_report.is_empty() {
                    // A habit-only report acknowledges no news.
                    apply_prepared_news_claimed(
                        pile,
                        signer,
                        sources.presentations.source,
                        false,
                        &News::Quiet,
                        HabitPrefix::of(&habit_report, form, recipient, &swept_events),
                        form,
                        output,
                        &mut health::path_observer(health.news_path_target()),
                        reborrow_claim(&mut claim),
                        host_records,
                    )
                    .await?;
                    if !continuous {
                        return Ok(WaitOutcome {
                            news_printed: true,
                            view_pending: true,
                            had_ready_frame: false,
                        });
                    }
                }
            }
            view_pending = true;

            if timeout.is_some_and(|timeout| start.elapsed() >= timeout) {
                return Ok(WaitOutcome {
                    news_printed: false,
                    view_pending,
                    had_ready_frame: false,
                });
            }
            let boundary = earliest(
                next_health_change,
                pending_habit_deadline(
                    continuous,
                    pending_frame
                        .as_ref()
                        .and_then(|pending| pending.habits.as_ref()),
                    &pending_habits_seen,
                ),
            );
            let sleep =
                health::until(boundary, clock::now()?).map_or(poll, |delay| delay.min(poll));
            let sleep = timeout.map_or(sleep, |timeout| {
                sleep.min(timeout.saturating_sub(start.elapsed()))
            });
            tokio::time::sleep(sleep).await;
            // The next poll only retries an exact failed payload read unless
            // storage changed. Provider appearance does not require rebuilding
            // an otherwise identical collection observation.
        };

        let mut observed_snapshot = initial.watermark.clone();

        let WaitFrame {
            watermark: _,
            observation: mut current,
            persona: mut persona_id,
            habits: mut habit_seen,
            news,
        } = initial;
        // Due-ness is decided by receipt: whatever this arm presents is
        // receipted, so a rearmed one-shot watcher does not repeat it, and an
        // occurrence already presented is not repeated here.
        let mut last_habit_sweep = Instant::now();
        let mut current_habit_context_valid = true;

        let news = refresh_news_against_newest_presentations(
            pile,
            &sources,
            &mut current,
            persona_id,
            news,
        )
        .await?;
        let initial_report = matches!(news, News::Report { .. });
        // With a baseline taken while news was pending, what fell due since is
        // news at this frame and the fresh observation is kept; without one,
        // an owned intention already due is reported at arm.
        let newest = newest_presentations(
            pile,
            &sources,
            &habit_seen,
            current.facts.presentations.view(),
            persona_id,
        )?;
        let presented = newest
            .as_ref()
            .map_or(current.facts.presentations.view(), ReceiptObservation::view);
        let (arm_report, arm_due_events) = match pending_habits_seen.take() {
            Some(seen) => render_habit_transitions(&seen, &habit_seen, presented, persona_id),
            None => render_due_habits_unreceipted(&habit_seen, presented, persona_id),
        }
        .unwrap_or_default();
        let arm_fired = !arm_report.is_empty();
        // News over what is here says so beside it; a quiet arm stays quiet.
        if initial_report {
            for note in &current.notes {
                output.note(note.clone())?;
            }
        }
        apply_prepared_news_claimed(
            pile,
            signer,
            sources.presentations.source,
            false,
            &news,
            HabitPrefix::of(&arm_report, form, persona_id, &arm_due_events),
            form,
            output,
            &mut health::path_observer(health.news_path_target()),
            reborrow_claim(&mut claim),
            host_records,
        )
        .await?;
        if (initial_report || arm_fired) && !continuous {
            return Ok(WaitOutcome {
                news_printed: true,
                view_pending: false,
                had_ready_frame: true,
            });
        }

        loop {
            if let Some(timeout) = timeout {
                if start.elapsed() >= timeout {
                    return Ok(WaitOutcome {
                        news_printed: false,
                        view_pending,
                        had_ready_frame: true,
                    });
                }
            }
            let sleep = health::until(next_health_change, clock::now()?)
                .map_or(poll, |delay| delay.min(poll));
            let sleep = timeout.map_or(sleep, |timeout| {
                sleep.min(timeout.saturating_sub(start.elapsed()))
            });
            tokio::time::sleep(sleep).await;
            routing.validate_workspace_checked(
                pile,
                signer.id().host(),
                &mut workspace_checked,
            )?;
            #[cfg(test)]
            if let Some(hook) = quiet_snapshot {
                hook.pause(next::quiet_snapshot_test::Boundary::Health)
                    .await?;
            }
            let (fired, deadline) = health
                .poll_in_claimed(
                    pile,
                    signer,
                    persona_input,
                    false,
                    form,
                    output,
                    reborrow_claim(&mut claim),
                    host_records,
                )
                .await?;
            next_health_change = deadline;
            if fired && !continuous {
                return Ok(WaitOutcome {
                    news_printed: true,
                    view_pending: false,
                    had_ready_frame: true,
                });
            }
            let now = clock::now()?;
            #[cfg(test)]
            if let Some(hook) = quiet_snapshot {
                hook.pause(next::quiet_snapshot_test::Boundary::Ordinary)
                    .await?;
            }
            let sampled = pile
                .snapshot()
                // Keep the source: a deadline met while acquiring this refresh
                // is the wait's timeout, and callers find it in the chain. The
                // typed wrapper also lets Next tell a bare cancellation apart.
                .map_err(|error| WaitSnapshotError(error.into()))?;
            // A pass starts only when an input this observation read changed:
            // its stored views, their sources' records, or a payload it
            // consulted. Unrelated appends to the pile start nothing.
            let retained_is_current = current.is_current(&sampled);
            let storage_changed = !retained_is_current;
            let probe = RefreshProbe::begin(
                "ordinary",
                &sampled,
                Some(&observed_snapshot),
                pending_frame.as_ref(),
            );
            let now_secs = epoch_seconds(now);
            let cooldown_elapsed = habit_seen
                .next_cooldown_at
                .is_some_and(|deadline| now_secs >= deadline);
            let periodic_condition_check = last_habit_sweep.elapsed() >= Duration::from_secs(60);
            if !storage_changed && !view_pending && !cooldown_elapsed && !periodic_condition_check {
                if let Some(probe) = &probe {
                    probe.finish("unchanged");
                }
                continue;
            }

            if storage_changed || view_pending {
                // Ready clocks continue to run while a changed source is
                // selected again. An interruption must reach the sweep below.
                let boundary = earliest(
                    next_health_change,
                    earliest(
                        habit_seen
                            .next_cooldown_at
                            .map(|secs| Epoch::from_tai_seconds(secs as f64)),
                        pending_frame
                            .as_ref()
                            .and_then(|pending| pending.habits.as_ref())
                            .and_then(|habits| habits.next_cooldown_at)
                            .map(|secs| Epoch::from_tai_seconds(secs as f64)),
                    ),
                );
                let seed_fact = health.reusable_rank9_fact(&sampled);
                let attempt = prepare_wait_frame_before_health_deadline(
                    pile,
                    &sources,
                    sampled,
                    &mut pending_frame,
                    &mut selection,
                    Some(&current),
                    seed_fact,
                    place,
                    persona_input,
                    boundary,
                    timeout_at,
                    now,
                )
                .await;
                if let Some(probe) = &probe {
                    probe.frame(Some(&current), &attempt);
                }
                let attempt = attempt?;
                if let Some(attempt) = &attempt {
                    observed_snapshot = attempt.watermark_snapshot().clone();
                }
                match attempt {
                    Some(WaitFrameLoad::Retained(_)) => {
                        // Do not reset the Habit evaluation or its sweep
                        // clock. Any deadline crossed meanwhile is still
                        // handled below against this same selected view.
                        view_pending = false;
                    }
                    Some(WaitFrameLoad::Ready(mut candidate)) => {
                        pending_frame = None;
                        view_pending = false;
                        current_habit_context_valid = true;
                        let newest = newest_presentations(
                            pile,
                            &sources,
                            &candidate.habits,
                            candidate.observation.facts.presentations.view(),
                            candidate.persona,
                        )?;
                        let (habit_report, due_events) = render_habit_transitions(
                            &habit_seen,
                            &candidate.habits,
                            newest.as_ref().map_or(
                                candidate.observation.facts.presentations.view(),
                                ReceiptObservation::view,
                            ),
                            candidate.persona,
                        )
                        .unwrap_or_default();
                        let habit_fired = !habit_report.is_empty();
                        candidate.news = refresh_news_against_newest_presentations(
                            pile,
                            &sources,
                            &mut candidate.observation,
                            candidate.persona,
                            candidate.news,
                        )
                        .await?;
                        let ordinary_fired = matches!(candidate.news, News::Report { .. });
                        if ordinary_fired {
                            for note in &candidate.observation.notes {
                                output.note(note.clone())?;
                            }
                        }
                        apply_prepared_news_claimed(
                            pile,
                            signer,
                            sources.presentations.source,
                            false,
                            &candidate.news,
                            HabitPrefix::of(
                                &habit_report,
                                form,
                                candidate.persona,
                                &due_events,
                            ),
                            form,
                            output,
                            &mut health::path_observer(health.news_path_target()),
                            reborrow_claim(&mut claim),
                            host_records,
                        )
                        .await?;
                        if (habit_fired || ordinary_fired) && !continuous {
                            return Ok(WaitOutcome {
                                news_printed: true,
                                view_pending: false,
                                had_ready_frame: true,
                            });
                        }
                        current = candidate.observation;
                        persona_id = candidate.persona;
                        habit_seen = candidate.habits;
                        last_habit_sweep = Instant::now();
                        continue;
                    }
                    Some(WaitFrameLoad::Pending(pending)) => {
                        view_pending = true;
                        if matches!(
                            pending.reason,
                            PendingWaitReason::PersonaSelection | PendingWaitReason::Preparation
                        ) {
                            // Once a formerly resolved selector is absent or
                            // undecidable, the old persona context cannot emit
                            // new time-driven reports.
                            current_habit_context_valid = false;
                        }
                        pending_frame = Some(pending);
                    }
                    // A cut attempt leaves the view pending only when the retained
                    // frame no longer describes the sampled prefix.
                    None => view_pending = view_pending || !retained_is_current,
                }
            } else if let Some(probe) = &probe {
                probe.finish("clock_only");
            }

            // A frame whose persona selection is unresolved remains only a
            // presentation baseline until a readable replacement arrives.
            if !current_habit_context_valid {
                last_habit_sweep = Instant::now();
                continue;
            }
            // Payload acquisition may have crossed a clock boundary
            // after the pre-attempt check above.
            let now_secs = epoch_seconds(clock::now()?);
            let cooldown_elapsed = habit_seen
                .next_cooldown_at
                .is_some_and(|deadline| now_secs >= deadline)
                || pending_frame
                    .as_ref()
                    .and_then(|pending| pending.habits.as_ref())
                    .and_then(|habits| habits.next_cooldown_at)
                    .is_some_and(|deadline| now_secs >= deadline);
            let periodic_condition_check = last_habit_sweep.elapsed() >= Duration::from_secs(60);
            if !cooldown_elapsed && !periodic_condition_check {
                continue;
            }

            // Habit readiness is independent of a selected news body's
            // availability. Sweep the ready pending Habit context when there
            // is one, otherwise retain the last fully readable context.
            let (current_habits, sweep_recipient, sweep_receipts) = sweep_wait_habits(
                &current,
                persona_id,
                &mut pending_frame,
                place,
                now_secs,
            )?;
            let newest = newest_presentations(
                pile,
                &sources,
                &current_habits,
                sweep_receipts,
                sweep_recipient,
            )?;
            let (habit_report, due_events) = render_habit_transitions(
                &habit_seen,
                &current_habits,
                newest
                    .as_ref()
                    .map_or(sweep_receipts, ReceiptObservation::view),
                sweep_recipient,
            )
            .unwrap_or_default();
            let habit_fired = !habit_report.is_empty();
            if habit_fired {
                apply_prepared_news_claimed(
                    pile,
                    signer,
                    sources.presentations.source,
                    false,
                    &News::Quiet,
                    HabitPrefix::of(&habit_report, form, sweep_recipient, &due_events),
                    form,
                    output,
                    &mut health::path_observer(health.news_path_target()),
                    reborrow_claim(&mut claim),
                    host_records,
                )
                .await?;
            }
            habit_seen = current_habits;
            last_habit_sweep = Instant::now();
            if habit_fired && !continuous {
                return Ok(WaitOutcome {
                    news_printed: true,
                    view_pending,
                    had_ready_frame: true,
                });
            }
        }
    })
    .catch_unwind()
    .await;
    let settlement = if let Some(selected) = selection.take() {
        selected.control.cancel();
        // A deadline does not preempt synchronous decoding/query work. This
        // join can therefore outlast the logical deadline, and must remain
        // owned rather than being reported as already settled.
        selected
            .task
            .await
            .context("settle frozen Orient selection")
            .and_then(|result| result.map(|_| ()))
    } else {
        Ok(())
    };
    let result: Result<WaitOutcome> = match result {
        Ok(result) => result,
        Err(panic) => Err(anyhow!("Orient wait panicked: {}", panic_text(&panic))),
    };
    let result = finish_wait_selection(result, settlement);
    match &result {
        // A normal daemon stop can happen at delivery or on any short borrow,
        // including the first health poll after the final sleep. Writing an
        // exit through that same expired control would itself emit a warning.
        Err(error) if error.is::<super::delivery::DeliveryDeadline>() => {}
        Err(error) if continuous && daemon_read_stopped(error, pile.read_control()) => {}
        Err(error) => {
            // Best effort, beside the unchanged error: peers learn why this
            // news path ended. Whether and how the observer exits is not
            // decided here.
            health.record_exit(pile, signer, error, output);
        }
        Ok(_) => {}
    }
    result
}

/// Match the read interruptions handled by daemon_until. A nested selection
/// failure remains an error even when its cause was an interruption.
fn daemon_read_stopped(
    error: &anyhow::Error,
    control: Option<triblespace::core::repo::async_store::AcquiringReadControl>,
) -> bool {
    use triblespace::core::repo::async_store::AcquiringReadInterrupted;
    next::is_deadline(error)
        || (next::is_cancelled(error)
            && matches!(
                control.map(|c| c.check()),
                Some(Err(AcquiringReadInterrupted::Cancelled))
            ))
}

/// Diagnostic context for exactly one snapshot failure, never a combined
/// operation/settlement failure. Preserve its type for the owned Next caller.
#[derive(Debug)]
struct WaitSnapshotError(anyhow::Error);

impl std::fmt::Display for WaitSnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refresh Orient wait snapshot: {}", self.0)
    }
}
impl std::error::Error for WaitSnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// A nested selection that failed after the operation owning it completed.
/// The operation's outcome is this failed settlement. Whatever stopped the
/// selection (a deadline, a missing blob) is diagnostic ancestry: it stays
/// reachable through `source` but never makes this a published timeout, a
/// cancellation or a pending read. [`recovery_causes`] stops here.
#[derive(Debug)]
struct SelectionSettlementError(anyhow::Error);

impl std::fmt::Display for SelectionSettlementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Orient selection failed to settle")
    }
}
impl std::error::Error for SelectionSettlementError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// The causes Orient may base recovery on: retrying, waiting for a blob or
/// publishing a timeout. This is TribleSpace's recovery walk, which stops
/// beneath a Resolution, stopping also at a failed selection settlement.
/// Exact known wrappers are recognised by exact downcasts instead
/// ([`next::is_cancelled`]).
fn recovery_causes(
    error: &anyhow::Error,
) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> + '_ {
    let error: &(dyn std::error::Error + 'static) = error.as_ref();
    triblespace::core::repo::recovery_chain(error)
        .take_while(|cause| !cause.is::<SelectionSettlementError>())
}

fn panic_text(panic: &Box<dyn std::any::Any + Send>) -> &str {
    panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-text panic payload")
}

fn finish_wait_selection<T>(result: Result<T>, settlement: Result<()>) -> Result<T> {
    match settlement {
        // We explicitly canceled this exact nested selection before joining.
        Err(error) if next::is_cancelled(&error) => result,
        Ok(()) => result,
        Err(error) => match result {
            Ok(_) => Err(SelectionSettlementError(error).into()),
            // Do not retain Cancelled as the type of a mixed failure: the
            // owner must not normalize away the other failed settlement.
            Err(operation) => Err(anyhow!(
                "Orient operation failed: {operation:#}; \
                settling its selection also failed: {error:#}"
            )),
        },
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::*;
    use triblespace::core::repo::async_store::AcquiringReadInterrupted;

    #[test]
    fn daemon_read_stop_excludes_unrequested_cancellation_and_failed_settlement() {
        use triblespace::core::repo::async_store::AcquiringReadControl;
        let control = AcquiringReadControl::new(Some(Instant::now()));
        let deadline = anyhow::Error::from(control.check().unwrap_err());
        assert!(daemon_read_stopped(&deadline, Some(control.clone())));
        let cancelled = anyhow::Error::from(AcquiringReadInterrupted::Cancelled);
        assert!(!daemon_read_stopped(&cancelled, Some(control.clone())));
        control.cancel();
        assert!(daemon_read_stopped(&cancelled, Some(control.clone())));
        let failed = finish_wait_selection(Ok(()), Err(deadline)).unwrap_err();
        assert!(!daemon_read_stopped(&failed, Some(control.clone())));
        assert!(!daemon_read_stopped(
            &anyhow!("write failed"),
            Some(control)
        ));
    }

    #[test]
    fn nested_failure_survives_outer_cancellation_after_exact_join() {
        for panic in [false, true] {
            crate::storage::runtime().unwrap().block_on(async {
                let (entered, ready) = std::sync::mpsc::channel();
                let (release, go) = std::sync::mpsc::channel();
                let task = tokio::task::spawn_blocking(move || -> Result<()> {
                    entered.send(()).unwrap();
                    go.recv().unwrap();
                    if panic {
                        panic!("nested selection panic");
                    }
                    anyhow::bail!("nested selection failure");
                });
                ready.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(!task.is_finished());
                release.send(()).unwrap();
                let joined = task
                    .await
                    .context("settle frozen Orient selection")
                    .and_then(|result| result);
                let error = finish_wait_selection::<()>(
                    Err(AcquiringReadInterrupted::Cancelled.into()),
                    joined,
                )
                .unwrap_err();
                assert!(
                    !next::is_cancelled(&error),
                    "mixed failure must not normalize to cancellation"
                );
                let text = format!("{error:#}");
                assert!(text.contains("exact acquisition cancelled"));
                assert!(text.contains(if panic {
                    "nested selection panic"
                } else {
                    "nested selection failure"
                }));
            });
        }
    }

    #[test]
    fn only_nested_cancellation_is_expected_settlement() {
        let canceled = || anyhow::Error::from(AcquiringReadInterrupted::Cancelled);
        assert!(finish_wait_selection(Ok(()), Err(canceled())).is_ok());
        assert!(next::is_cancelled(
            &finish_wait_selection::<()>(Err(canceled()), Ok(())).unwrap_err()
        ));
        assert!(finish_wait_selection(Ok(()), Err(anyhow!("selection failed"))).is_err());
        assert!(
            !next::is_cancelled(&canceled().context("closing storage also failed")),
            "an interruption inside another failure is not bare cancellation"
        );
    }

    #[test]
    fn nested_deadline_settlement_stays_a_failure() {
        let deadline = || {
            anyhow::Error::from(AcquiringReadInterrupted::DeadlineExceeded)
                .context("settle frozen Orient selection")
        };
        for result in [Ok(()), Err(AcquiringReadInterrupted::Cancelled.into())] {
            let error = finish_wait_selection::<()>(result, Err(deadline())).unwrap_err();
            assert!(
                !next::is_cancelled(&error),
                "a nested deadline is not a cancellation: {error:#}"
            );
            assert!(format!("{error:#}").contains("deadline"), "{error:#}");
            assert!(
                !matches!(
                    next::completion(Err(error), false),
                    Ok(next::NextCompletion::CancelledBeforeReport)
                ),
                "a nested deadline must not become CancelledBeforeReport"
            );
        }
        // Alone, the nested deadline stays a failed settlement, not a timeout.
        let error = finish_wait_selection::<()>(Ok(()), Err(deadline())).unwrap_err();
        assert!(!next::is_deadline(&error), "{error:#}");
        assert!(error.is::<SelectionSettlementError>());
        // The deadline is still reachable for diagnostics.
        assert!(error.chain().any(|cause| matches!(
            cause.downcast_ref::<AcquiringReadInterrupted>(),
            Some(AcquiringReadInterrupted::DeadlineExceeded)
        )));
    }
}

impl WaitOutcome {
    fn timeout_text(&self) -> &'static str {
        match (self.view_pending, self.had_ready_frame) {
            (true, true) => {
                "The latest pile prefix does not yet provide a readable attention view; the watcher retained its last readable snapshot."
            }
            (true, false) => "No fully readable attention view became available before wait ended.",
            (false, _) => "No change detected since wait started.",
        }
    }
}

fn render_tags(tags: &[String]) -> String {
    if tags.is_empty() {
        return String::new();
    }
    let mut sorted = tags.to_vec();
    sorted.sort();
    sorted.dedup();
    format!(
        " {}",
        sorted
            .iter()
            .map(|tag| {
                if tag.starts_with('#') {
                    tag.to_string()
                } else {
                    format!("#{}", tag)
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// Everything `orient wake` shows, selected from ONE frozen observation.
///
/// The plain report and `wake --pairs` are two renderings of this one value,
/// so the pairs cannot select a different self than the report would show.
struct WakeSelection {
    /// The memory cover: the charged text, its structured entries, and the
    /// diagnostics kept outside the charged text.
    cover: crate::memory_cover::CoverReport,
    /// Cover-tagged Knowledge beliefs, ordered by title then revision id, and
    /// what could not be read for them.
    beliefs: Option<knowledge_model::CoverBeliefs>,
    topic: knowledge_model::recall::TopicReadings,
    /// The Goals section exactly as `orient goals` prints it.
    goals: String,
    /// Presentations to record: only for a persona, and only after output.
    presented: Option<(Collection<SimpleArchive>, Id, Vec<Id>)>,
}

async fn maintain_wake_source(
    source: &OrientSource,
    store: &mut (impl FacultyAccess + triblespace::core::repo::KeyedAttachStore),
    signer: &NodeKey,
) -> Result<()> {
    match signer {
        NodeKey::Legacy(key) => source.maintain(store, key).await,
        NodeKey::Keyed(key) => {
            // Rank9 depends on this same foundation's Succinct image.
            crate::storage::tolerate_own_lag(
                store
                    .ensure_attached_keyed(source.succinct, key.signer())
                    .await,
            )
            .with_context(|| format!("maintain {} Succinct collection", source.label))?;
            crate::storage::tolerate_own_lag(
                store
                    .ensure_attached_keyed(source.rank9, key.signer())
                    .await,
            )
            .with_context(|| format!("maintain {} Rank9 collection", source.label))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn wake_selection(
    routing: &Storage,
    storage: &mut (impl FacultyAccess + triblespace::core::repo::KeyedAttachStore),
    signer: &NodeKey,
    persona: Option<&str>,
    cover_opts: CoverOpts,
    tint: Option<&WakeTint>,
    doing_limit: usize,
    todo_limit: usize,
) -> Result<WakeSelection> {
    // Register the authorized inputs before freezing one query boundary; the
    // news inputs are read from their stored views, which their writers and
    // the host's maintainer keep. Plain wake still never consults Embeddings.
    enum GoalSources {
        Overview(GoalsSources),
        Attention(OrientSources),
    }
    let goals_source = if cover_opts.about.is_some() && persona.is_none() {
        GoalSources::Overview(GoalsSources::prepare(routing, storage, signer).await?)
    } else {
        let sources = OrientSources::open(routing, storage, signer, false).await?;
        GoalSources::Attention(sources)
    };
    let memory_collection =
        OrientSource::open(routing, storage, signer, MEMORY_SCOPE_ID, "Memory").await?;
    let topic = cover_opts.about.as_deref().map(str::trim).filter(|cue| {
        !cue.is_empty() && cover_opts.budget_chars > knowledge_model::recall::HEADING.len() * 2
    });
    let topic_wanted = topic.is_some();
    maintain_wake_source(&memory_collection, storage, signer).await?;
    // A worker can recall its journal in a workspace without a Knowledge role.
    // When a role is present its exact READ admission still applies.
    let knowledge_omitted = cover_opts.about.is_some()
        && routing
            .collection_routes()
            .is_some_and(|routes| !routes.contains_key(&KNOWLEDGE_SCOPE_ID));
    let knowledge_inputs = if knowledge_omitted {
        None
    } else {
        let knowledge =
            OrientSource::open(routing, storage, signer, KNOWLEDGE_SCOPE_ID, "Knowledge").await?;
        let latest = knowledge_model::latest_for_source(storage, knowledge.source)
            .context("register Knowledge supersession index")?;
        maintain_wake_source(&knowledge, storage, signer).await?;
        crate::storage::tolerate_own_lag(match signer {
            NodeKey::Legacy(key) => storage.maintain_attached(latest, key).await,
            NodeKey::Keyed(key) => storage.ensure_attached_keyed(latest, key.signer()).await,
        })
        .context("maintain Knowledge supersession index")?;
        // Explicit bounded upkeep publishes before the shared wake snapshot.
        // A failed or non-host upkeep never contributes ephemeral index data.
        let index = if topic.is_some() {
            Some(
                async {
                    let target = knowledge_model::recall::topic_index(storage, knowledge.source)?;
                    use triblespace::core::collection::{
                        prepare_attached, prepare_attached_keyed_with, CanonicalAttachment,
                    };
                    use triblespace_search::portable_bm25::PortableBM25Blob;
                    let selected = storage.snapshot()?;
                    let runtime = tokio::runtime::Handle::current();
                    let control = storage.read_control();
                    let reader = move || frozen_reader(selected, runtime, control);
                    let budget = triblespace::core::budget::Budget::SourceBytes(
                        crate::archive_collection::SEARCH_BUILD_BUDGET,
                    );
                    let published = match signer {
                        NodeKey::Legacy(key) => {
                            let worker = key.clone();
                            tokio::task::spawn_blocking(move || {
                                prepare_attached::<PortableBM25Blob, _>(
                                    &reader(),
                                    target,
                                    &worker,
                                    budget,
                                )
                            })
                            .await
                            .context("join bounded Knowledge topic preparation")?
                            .and_then(|work| work.publish(storage, key))
                        }
                        NodeKey::Keyed(key) => {
                            let worker = key.clone();
                            tokio::task::spawn_blocking(move || {
                                prepare_attached_keyed_with::<
                                    CanonicalAttachment<PortableBM25Blob>,
                                    _,
                                >(
                                    &reader(), target, worker.signer(), budget
                                )
                            })
                            .await
                            .context("join bounded Knowledge topic preparation")?
                            .and_then(|work| work.publish_keyed(storage, key.signer()))
                        }
                    };
                    crate::storage::tolerate_own_lag(published)
                        .context("publish bounded Knowledge topic attachments")?;
                    Ok::<_, anyhow::Error>(target)
                }
                .await,
            )
        } else {
            None
        };
        Some((knowledge.rank9, latest, index))
    };
    let snapshot = storage
        .snapshot()
        .map_err(|error| anyhow!("freeze shared wake observation: {error}"))?;
    // Wake renders the requested overview, not unseen news. Its output
    // does not depend on prior Presented facts; recording what this wake
    // shows afterward must not impose a historical receipt-read barrier.
    let frozen = snapshot.clone();
    let runtime = tokio::runtime::Handle::current();
    let control = storage.read_control();
    // The wake reads what is here: a foundation of Memory or
    // Knowledge the acquisition could not bring is named among the cover's
    // diagnostics, not a reason to wake with nothing.
    let (memory_facts, knowledge_view, topic_read, unread_notes) =
        tokio::task::spawn_blocking(move || {
            let reader = frozen_reader(frozen, runtime, control);
            let (memory_facts, unread_memory) =
                crate::storage::acquire_facts_read(&reader, memory_collection.rank9)
                    .context("read selected Memory collection")?
                    .into_parts();
            let mut notes: Vec<String> =
                crate::storage::unread_foundations_note("Memory", &unread_memory)
                    .into_iter()
                    .collect();
            let Some((knowledge_rank9, knowledge_latest, topic_index)) = knowledge_inputs else {
                return Ok((memory_facts, None, None, notes));
            };
            let (knowledge_facts, unread_knowledge) =
                crate::storage::acquire_facts_read(&reader, knowledge_rank9)
                    .context("read selected Knowledge collection")?
                    .into_parts();
            let order = reader.attached_acquiring(knowledge_latest)?;
            let knowledge_order = order
                .view::<triblespace::core::collection::latest::LatestIndex>()
                .context("read selected Knowledge supersession index")?;
            let unread_order = order.residual();
            notes.extend(crate::storage::unread_foundations_note(
                "Knowledge",
                &unread_knowledge,
            ));
            // The supersession index stands on the Knowledge foundations: name
            // it only for one the facts did not miss.
            if unread_order
                .members()
                .any(|member| !unread_knowledge.contains(member))
            {
                notes.extend(crate::storage::unread_foundations_note(
                    "Knowledge supersession index",
                    unread_order,
                ));
            }
            // Query only stored ATTACHes, including those from host upkeep.
            let topic_read = topic_index.map(|target| -> Result<_> {
                let selected = reader.attached_acquiring(target?)?;
                let index = selected.view::<knowledge_model::recall::TopicIndex>()?;
                Ok((index, selected.residual().clone()))
            });
            Ok::<_, anyhow::Error>((
                memory_facts,
                Some((knowledge_facts, knowledge_order)),
                topic_read,
                notes,
            ))
        })
        .await
        .context("join frozen wake input selection")??;
    let mut diagnostics = tint.map(|t| t.diagnostics.clone()).unwrap_or_default();
    diagnostics.extend(unread_notes);
    if let Some(tint) = tint.filter(|t| !t.about.trim().is_empty() && cover_opts.budget_chars > 0) {
        let scorer = if tint.has_memory_scores() {
            "WeMM"
        } else {
            "lexical BM25"
        };
        diagnostics.push(format!("Journal scorer for alternative tellings: {scorer}"));
    }
    if knowledge_omitted {
        diagnostics
            .push("Knowledge recall unavailable: this workspace has no Knowledge role".to_owned());
    }
    let semantic = tint.and_then(|t| t.knowledge_contents.as_deref());
    let lexical = match (topic, topic_read) {
        (Some(topic), Some(Ok((index, unread)))) => {
            if !unread.is_empty() {
                diagnostics.push(format!(
                    "Knowledge topic index: {} source commits pending",
                    unread.len()
                ));
            }
            let needs_postings = match semantic {
                Some(cosines) => knowledge_model::recall::has_unscored_terms(&index, cosines)?,
                None => true,
            };
            if needs_postings {
                knowledge_model::recall::ranked_bodies(&index, topic).unwrap_or_else(|error| {
                    diagnostics.push(format!("Knowledge topic ranking unavailable: {error:#}"));
                    Vec::new()
                })
            } else {
                diagnostics
                    .push("All resident lexical documents with terms have semantic scores".into());
                Vec::new()
            }
        }
        (_, Some(Err(error))) => {
            diagnostics.push(format!("Knowledge topic index unavailable: {error:#}"));
            Vec::new()
        }
        _ => Vec::new(),
    };
    let ranked = match (topic, semantic) {
        (Some(_), Some(cosines)) => {
            let mut supplements: std::collections::BTreeMap<_, _> = lexical
                .into_iter()
                .take(knowledge_model::recall::MAX_INDEX_HITS)
                .collect();
            for (body, _) in cosines.iter() {
                supplements.remove(body);
                if supplements.is_empty() {
                    break;
                }
            }
            let mut scored = knowledge_model::recall::semantic_bodies(cosines);
            diagnostics.push(format!("Knowledge topic scorer: WeMM, {} indexed content handles; {} lexical matches without semantic rows",
                cosines.len(), supplements.len()));
            if !supplements.is_empty() {
                scored.extend(supplements);
                scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            }
            scored
        }
        (Some(_), None) if !knowledge_omitted => {
            diagnostics.push("Knowledge topic scorer: lexical BM25".into());
            lexical
        }
        _ => Vec::new(),
    };
    let (beliefs, mut topic) =
        crate::storage::read_presentable(storage, &snapshot, |reader, unreadable| {
            let Some((knowledge_facts, knowledge_order)) = &knowledge_view else {
                return Ok((None, Default::default()));
            };
            // The standing cover, tinted or not: a task colours the cover,
            // it doesn't remove its shared context (JP, 3 Dec 2026). A
            // topic's readings come beside it and skip what already stands.
            let beliefs = Some(knowledge_model::cover_fragments(
                reader,
                knowledge_facts,
                knowledge_order,
                unreadable,
            )?);
            let pages = if cover_opts.about.is_some() || cover_opts.preferred_author.is_some() {
                knowledge_model::recall::TopicReadings::select(
                    reader,
                    knowledge_facts,
                    knowledge_order,
                    &ranked,
                    &cover_opts,
                    beliefs.is_some(),
                    unreadable,
                )?
            } else {
                Default::default()
            };
            Ok((beliefs, pages))
        })
        .await?;
    if topic_wanted || (cover_opts.preferred_author.is_some() && !topic.pages.is_empty()) {
        diagnostics.push(format!(
            "Knowledge readings: {} of up to {} characters, beside the memory cover's own budget",
            topic.charge,
            knowledge_model::recall::readings_allowance(cover_opts.budget_chars)
        ));
    }
    let mut cover = read(storage, &snapshot, |reader| {
        render_cover_report(&memory_facts, reader, &cover_opts, &mut |_| {
            #[cfg(feature = "wemm")]
            if let Some(cosines) = tint.and_then(|t| t.memory_contents.as_deref()) {
                return Ok(Some(
                    crate::memory::operations::chunk_cosines(&memory_facts, cosines)
                        .into_iter()
                        .map(|(id, score)| (id, score.max(0.0) as f32))
                        .collect(),
                ));
            }
            Ok(tint.and_then(|t| t.scores.clone()))
        })
    })
    .await?;
    cover.diagnostics.extend(diagnostics);
    cover.diagnostics.append(&mut topic.skipped);
    let (goals, presented) = match goals_source {
        GoalSources::Attention(sources) => {
            let observation = start_observation(
                snapshot.clone(),
                &sources,
                false,
                None,
                storage.read_control(),
                None,
            )
            .await
            .context("join frozen Orient input selection")??;
            cover.diagnostics.extend(observation.notes.iter().cloned());
            let persona_id = read(storage, &snapshot, |reader| {
                let query = observation.query(reader);
                persona
                    .map(|input| resolve_native_persona(&query, input))
                    .transpose()
            })
            .await?;

            crate::storage::read_presentable(storage, &snapshot, |reader, unreadable| {
                let query = observation.query(reader);
                let (mut goals, shown) =
                    render_native_goals_goals(&query.goals(), doing_limit, todo_limit, unreadable)?;
                // Horizons follow Doing and Todo. They are an overview, not
                // attention events, so nothing here is recorded as presented.
                goals.push_str(&render_native_horizons(&query.goals(), unreadable)?);
                let shown = match persona_id {
                    Some(persona) => {
                        let candidates: BTreeSet<_> =
                            load_attention_view(&query, persona)?.ids().collect();
                        shown
                            .into_iter()
                            .filter(|event| candidates.contains(event))
                            .collect::<Vec<_>>()
                    }
                    None => Vec::new(),
                };

                Ok((
                    goals,
                    persona_id.map(|persona| (sources.presentations.source, persona, shown)),
                ))
            })
            .await?
        }
        GoalSources::Overview(goals) => {
            let (goals, notes) = goals
                .overview(storage, &snapshot, doing_limit, todo_limit)
                .await?;
            cover.diagnostics.extend(notes);
            (goals, None)
        }
    };
    Ok(WakeSelection {
        cover,
        topic,
        beliefs,
        goals,
        presented,
    })
}

/// `orient wake` — assemble the full wake bundle a fresh face reads to come
/// into itself: the memory cover (coarse → fine over ALL memories), then the
/// cover-tagged knowledge beliefs (the ambient always-true set), then the goals
/// goals. A supplied persona records shown attention events after output
/// acceptance; previous presentation history does not filter this overview.
async fn cmd_wake(
    routing: &Storage,
    storage: &mut FacultyStore,
    signer: &NodeKey,
    persona: Option<&str>,
    options: &WakeOptions,
    record_presented: bool,
    output: &mut Out<'_>,
) -> Result<()> {
    use std::fmt::Write as _;

    let tint = options.tint.as_ref();
    let mut cover = CoverOpts::plain(options.chars);
    cover.about = tint.map(|tint| tint.about.clone());
    cover.preferred_author = options.preferred_author;
    let selection = wake_selection(
        routing,
        storage,
        signer,
        persona,
        cover,
        tint,
        options.doing_limit,
        options.todo_limit,
    )
    .await?;

    let mut report = selection.cover.text;
    if let Some(beliefs) = &selection.beliefs {
        report.push('\n');
        writeln!(report, "Beliefs (cover):").unwrap();
        if beliefs.beliefs.is_empty() && beliefs.unreadable.is_empty() {
            writeln!(report, "- None").unwrap();
        } else {
            for belief in &beliefs.beliefs {
                writeln!(report, "- {}", belief.title).unwrap();
                for line in belief.content.lines() {
                    writeln!(report, "    {line}").unwrap();
                }
            }
            if !beliefs.unreadable.is_empty() {
                writeln!(
                    report,
                    "Not readable in this snapshot ({}):",
                    beliefs.unreadable.len()
                )
                .unwrap();
                for line in &beliefs.unreadable {
                    writeln!(report, "- {line}").unwrap();
                }
            }
        }
    }
    if !selection.topic.pages.is_empty() {
        report.push_str(if tint.is_some() {
            knowledge_model::recall::HEADING
        } else {
            knowledge_model::recall::AUTHOR_HEADING
        });
        for (i, (_, show)) in selection.topic.pages.iter().enumerate() {
            if i > 0 {
                report.push('\n');
            }
            report.push_str(show);
        }
    }
    report.push('\n');
    report.push_str(&selection.goals);

    write_complete_report(output, &report, "Orient wake report", &mut |_| {}).await?;
    if !selection.cover.diagnostics.is_empty() {
        output.line(format!(
            "Memory diagnostics (outside the charged cover text):\n{}",
            selection.cover.diagnostics.join("\n")
        ))?;
    }

    if record_presented {
        if let Some((receipts, recipient, shown)) = selection.presented {
            save_presentations(storage, signer, receipts, recipient, shown)?;
        }
    }
    Ok(())
}

/// One command/result pair of `orient wake --pairs`.
#[derive(Clone, Debug, Eq, PartialEq)]
struct WakePair {
    /// A command the reader could issue: program name and arguments, every
    /// argument from a shell-inert alphabet, so no quoting is ever needed.
    command: String,
    /// Exactly what that command prints to stdout (for an image memory, the
    /// text line before the image part).
    output: String,
    /// For a memory recall only: the recalled memory's range exactly as the
    /// cover text prints it (`<from>..<to>`, TAI, second resolution). Not part
    /// of the command's output: a `memory <id>` recall prints no time, so this
    /// is the consumer's bookkeeping (where the memory sits in lived time),
    /// never something the reader is shown as output.
    range: Option<String>,
    /// For a memory recall only: it stands in a finished piece of the cover
    /// ([`crate::memory_cover::CoverEntry::sealed`]). Such recalls lead the
    /// pairs. A structural hint for a consumer that keeps a prefix, never shown
    /// to the reader, and no promise about text: the consumer compares what it
    /// kept.
    sealed: bool,
    /// For a sealed memory recall only: the bucket level (`0` = youngest
    /// finished bucket, larger = older/coarser bucket) of its finished piece
    /// ([`crate::memory_cover::CoverEntry::sealed_level`]). Present on every
    /// leading sealed recall and absent on everything else, non-increasing in
    /// oldest-first order.
    sealed_level: Option<u32>,
    /// Optional deterministically resolved NVFP4 visual impressions for a memory
    /// recall (handles and metadata only, never base64 bytes).
    visual_impressions: Vec<crate::memory_cover::CoverVisualImpression>,
}

impl WakePair {
    fn new(command: String, output: String) -> Self {
        debug_assert!(
            command.split(' ').all(|word| !word.is_empty()
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-.:".contains(&byte))),
            "wake pair command needs no shell quoting: {command:?}"
        );
        Self {
            command,
            output,
            range: None,
            sealed: false,
            sealed_level: None,
            visual_impressions: Vec::new(),
        }
    }
}

/// The `orient goals` invocation that prints exactly this Goals section.
fn goals_command(doing_limit: usize, todo_limit: usize) -> String {
    format!("orient goals --doing-limit {doing_limit} --todo-limit {todo_limit}")
}

/// The wake selection as command/result pairs, in prefix order: memory
/// recalls, then one `knowledge show` per cover belief revision, then one goals
/// pair.
fn wake_pairs(selection: &WakeSelection, doing_limit: usize, todo_limit: usize) -> Vec<WakePair> {
    let mut pairs = Vec::new();
    for entry in &selection.cover.entries {
        // A range with neither summary nor image prints no recollection; Drive
        // never carried one as a pair, and a recall of it would fail.
        let raw = entry.recall.starts_with("memory raw ");
        let Some(body) = entry.body.as_deref().filter(|body| raw || !body.is_empty()) else {
            continue;
        };
        // Raw text has no terminal framing, including an empty result. The
        // ordinary recall (`memory <range>` or `memory <id>`, whichever resolves
        // to exactly this memory) prints the chunk summary (trailing
        // whitespace trimmed) and one newline, as the cover text renders it. An
        // image memory is the one exception: its recall also emits the image,
        // which a text pair cannot carry, so the pair holds only the
        // placeholder line the cover text shows (as Drive always has).
        debug_assert_eq!(entry.sealed, entry.sealed_level.is_some());
        pairs.push(WakePair {
            range: Some(format!("{}..{}", entry.start, entry.end)),
            sealed: entry.sealed,
            sealed_level: entry.sealed_level,
            visual_impressions: entry.visual_impressions.clone(),
            ..WakePair::new(
                entry.recall.clone(),
                if raw {
                    body.to_owned()
                } else {
                    format!("{body}\n")
                },
            )
        });
    }
    let mut shown = BTreeSet::new();
    for belief in selection.beliefs.iter().flat_map(|group| &group.beliefs) {
        // `knowledge show` prints the title, the revision's identity lines and the
        // content, as plain wake shows a belief's title above its content. It
        // follows the entry's frontier, which is this revision alone unless
        // the entry is forked; a forked head is named exactly instead. One
        // revision id with several title/content projections is ONE pair:
        // `knowledge show` prints them all, under its fork banner.
        // A belief whose `knowledge show` cannot be rendered here has no pair;
        // `CoverBeliefs::unreadable` names it among the diagnostics.
        let Some(show) = &belief.show else {
            continue;
        };
        if !shown.insert(belief.revision) {
            continue;
        }
        let command = if belief.sole_head {
            format!("knowledge show {:x}", belief.revision)
        } else {
            format!("knowledge show --exact {:x}", belief.revision)
        };
        pairs.push(WakePair::new(command, show.clone()));
    }
    for (revision, show) in &selection.topic.pages {
        pairs.push(WakePair::new(
            format!("knowledge show --exact {revision:x}"),
            show.clone(),
        ));
    }
    pairs.push(WakePair::new(
        goals_command(doing_limit, todo_limit),
        selection.goals.clone(),
    ));
    pairs
}

fn serialize_wake_pair(pair: &WakePair) -> serde_json::Value {
    debug_assert!(pair.sealed || pair.sealed_level.is_none());
    let mut object = serde_json::json!({
        "command": pair.command,
        "output": pair.output,
    });
    if let Some(range) = &pair.range {
        object["range"] = serde_json::Value::String(range.clone());
    }
    if pair.sealed {
        object["sealed"] = serde_json::Value::Bool(true);
        if let Some(level) = pair.sealed_level {
            object["sealed_level"] = serde_json::Value::from(level);
        }
    }
    if !pair.visual_impressions.is_empty() {
        object["visual_impressions"] = serde_json::Value::Array(
            pair.visual_impressions
                .iter()
                .map(|imp| {
                    let mut entry = serde_json::json!({
                        "model_root": format!("{:x}", imp.model_root),
                        "payload": crate::memory::format_raw_handle_hex(imp.payload),
                        "codec_version": imp.codec_version,
                        "origin": imp.origin,
                    });
                    if let Some(src) = imp.source_image {
                        entry["source_image"] =
                            serde_json::Value::String(crate::memory::format_raw_handle_hex(src));
                    }
                    entry
                })
                .collect(),
        );
    }
    object
}

/// `orient wake --pairs`: the plain wake selection as JSON lines. Never
/// records presentation. Returns the memory diagnostics, which belong to
/// neither the pairs nor stdout.
async fn cmd_wake_pairs(
    routing: &Storage,
    storage: &mut (impl FacultyAccess + triblespace::core::repo::KeyedAttachStore),
    signer: &NodeKey,
    options: &WakePairsOptions,
    tint: Option<&WakeTint>,
    output: &mut Out<'_>,
) -> Result<Vec<String>> {
    let mut cover_opts = CoverOpts::plain(options.chars);
    cover_opts.chunk_overhead = options.chunk_overhead;
    cover_opts.raw_memory = options.raw_memory;
    cover_opts.about = options.about.clone();
    cover_opts.preferred_author = options.preferred_author;
    cover_opts.neutral_sealed_min_level = options.neutral_sealed_min_level;
    let selection = wake_selection(
        routing,
        storage,
        signer,
        None,
        cover_opts,
        tint,
        options.doing_limit,
        options.todo_limit,
    )
    .await?;
    let mut lines = String::new();
    for pair in wake_pairs(&selection, options.doing_limit, options.todo_limit) {
        let object = serialize_wake_pair(&pair);
        lines.push_str(&serde_json::to_string(&object)?);
        lines.push('\n');
    }
    // An interruption during selection may have left only notes where an
    // acquisition stopped; such a selection is never reported as the wake.
    if let Some(control) = storage.read_control() {
        control.check()?;
    }
    write_complete_report(output, &lines, "Orient wake pairs", &mut |_| {}).await?;
    let mut diagnostics = selection.cover.diagnostics;
    diagnostics.extend(
        selection
            .beliefs
            .into_iter()
            .flat_map(|beliefs| beliefs.unreadable)
            .map(|line| format!("cover beliefs — {line}")),
    );
    Ok(diagnostics)
}

/// `orient goals`: the Goals and Horizons sections of `orient wake`, alone.
/// Maintains its inputs like wake does and never records presentation.
async fn cmd_goals(
    routing: &Storage,
    storage: &mut FacultyStore,
    signer: &NodeKey,
    doing_limit: usize,
    todo_limit: usize,
    output: &mut Out<'_>,
) -> Result<()> {
    let sources = GoalsSources::prepare(routing, storage, signer).await?;
    let snapshot = storage
        .snapshot()
        .map_err(|error| anyhow!("freeze goals observation: {error}"))?;
    let (goals, notes) = sources
        .overview(storage, &snapshot, doing_limit, todo_limit)
        .await?;
    for note in &notes {
        output.note(note.clone())?;
    }
    write_complete_report(output, &goals, "Orient goals", &mut |_| {}).await
}

/// Foreground acquisition needs the same driven Tokio boundary as production.
/// Resident fixtures use this explicit driver rather than a passive executor.
#[cfg(test)]
fn test_storage() -> Storage {
    // Only the routing configuration is consumed by these store-level tests.
    Storage::new(PathBuf::new(), None)
}

#[cfg(test)]
fn save_test_presentations(
    pile: &mut FacultyStore,
    signer: &SigningKey,
    events: impl IntoIterator<Item = Id>,
) -> Result<()> {
    // Receipts naming no recipient: they count for every persona, which is
    // what each test using this helper relied on before receipts named one.
    let collection = ReceiptSource::register(pile, &NodeKey::Legacy(signer.clone()))?.source;
    let fragment = tests::unscoped_receipt_fragment(events, clock::point_now()?);
    if fragment.facts().is_empty() {
        return Ok(());
    }
    let collection =
        presentation_collection_for_write(pile, &NodeKey::Legacy(signer.clone()), collection)?;
    pile.commit(collection, signer, fragment)
        .map_err(|error| anyhow!("commit Orient presentation facts: {error}"))?;
    Ok(())
}

#[cfg(test)]
fn test_block_on<F: std::future::Future>(future: F) -> F::Output {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| runtime.block_on(future))
    } else {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Orient fixture runtime")
            .block_on(future)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn raw_memory_wake_pairs_preserve_one_result_and_image_placeholder() {
        use crate::memory_cover::{CoverEntry, CoverReport};
        for text in [
            "",
            "\n\n",
            " \t",
            "\nleading\n",
            "CRLF\r\n",
            "trailing \t\n",
            "\u{2003}\u{a0}",
            "e\u{301} 🐝\n",
        ] {
            let id = *fucid();
            let command = format!("memory raw {id:x}");
            let entry = CoverEntry {
                start: "2026-01-01T00:00:00".into(),
                end: "2026-01-01T01:00:00".into(),
                chunk: id,
                recall: command.clone(),
                body: Some(text.into()),
                sealed: false,
                sealed_level: None,
                visual_impressions: Vec::new(),
            };
            let selection = WakeSelection {
                cover: CoverReport {
                    text: String::new(),
                    diagnostics: vec![],
                    entries: vec![entry],
                    unavailable_summaries: 0,
                },
                topic: Default::default(),
                beliefs: Some(knowledge_model::CoverBeliefs::default()),
                goals: "Goals:\n".into(),
                presented: None,
            };
            let pairs = wake_pairs(&selection, 5, 5);
            assert_eq!(pairs.len(), 2); // Exactly one recall plus the existing goals pair.
            assert_eq!(pairs[0].command, command);
            assert_eq!(pairs[0].output.as_bytes(), text.as_bytes());
            assert!(pairs[0].range.is_some());
            let mut image = selection;
            image.cover.entries[0].recall = format!("memory {id:x}");
            image.cover.entries[0].body = Some("[image memory @ synthetic range]".into());
            let pairs = wake_pairs(&image, 5, 5);
            assert_eq!(pairs[0].command, format!("memory {id:x}"));
            assert_eq!(pairs[0].output, "[image memory @ synthetic range]\n");
        }
    }

    /// Finished entries become sealed recalls, a leading run, and nothing else
    /// is sealed. One without a body prints no pair and leaves the run whole.
    #[test]
    fn finished_entries_become_a_leading_run_of_sealed_recalls() {
        let entry =
            |k: u8, sealed_level: Option<u32>, body: &str| crate::memory_cover::CoverEntry {
                start: "2026-01-01T00:00:00".into(),
                end: "2026-01-01T01:00:00".into(),
                chunk: Id::new([k; 16]).unwrap(),
                recall: "memory 2026-01-01T00:00:00..2026-01-01T01:00:00".into(),
                body: Some(body.into()),
                sealed: sealed_level.is_some(),
                sealed_level,
                visual_impressions: Vec::new(),
            };
        let selection = WakeSelection {
            cover: crate::memory_cover::CoverReport {
                text: String::new(),
                diagnostics: vec![],
                unavailable_summaries: 0,
                entries: vec![
                    entry(1, Some(2), "old"),
                    entry(2, Some(1), ""),
                    entry(3, Some(0), "older than a day"),
                    entry(4, None, "now"),
                ],
            },
            topic: Default::default(),
            beliefs: Some(knowledge_model::CoverBeliefs::default()),
            goals: "Goals:\n".into(),
            presented: None,
        };
        let pairs = wake_pairs(&selection, 5, 5);
        let sealed: Vec<(bool, Option<u32>)> = pairs
            .iter()
            .map(|pair| (pair.sealed, pair.sealed_level))
            .collect();
        assert_eq!(
            sealed,
            [
                (true, Some(2)),
                (true, Some(0)),
                (false, None),
                (false, None),
            ]
        );
    }

    #[test]
    fn wake_pair_serializes_handle_only_visual_impressions_when_present() {
        let model_root = Id::new([0x33; 16]).unwrap();
        let payload = Inline::new([0x44; 32]);
        let source_image = Inline::new([0x55; 32]);
        let plain = serialize_wake_pair(&WakePair::new("memory abc".into(), "text\n".into()));
        assert!(plain.get("visual_impressions").is_none());

        let mut with_imp = WakePair::new("memory abc".into(), "text\n".into());
        with_imp
            .visual_impressions
            .push(crate::memory_cover::CoverVisualImpression {
                model_root,
                payload,
                source_image: Some(source_image),
                codec_version: "nvfp4-hybrid-allvis-v1".into(),
                origin: "live".into(),
            });
        let rendered = serialize_wake_pair(&with_imp);
        let arr = rendered["visual_impressions"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(
            arr[0]["model_root"].as_str(),
            Some(format!("{model_root:x}").as_str())
        );
        assert_eq!(
            arr[0]["payload"].as_str(),
            Some(crate::memory::format_raw_handle_hex(payload).as_str())
        );
        assert_eq!(
            arr[0]["source_image"].as_str(),
            Some(crate::memory::format_raw_handle_hex(source_image).as_str())
        );
        assert_eq!(
            arr[0]["codec_version"].as_str(),
            Some("nvfp4-hybrid-allvis-v1")
        );
        assert_eq!(arr[0]["origin"].as_str(), Some("live"));
    }

    /// Multi-level sealed recalls serialize both `"sealed": true` and
    /// `"sealed_level": <u32>` monotonically; bodyless finished entries drop
    /// cleanly; unsealed recalls, beliefs, topic pages, and goals carry neither.
    #[test]
    fn wake_pairs_serialize_sealed_levels_and_omit_them_on_non_sealed_pairs() {
        let entry = |k: u8, sealed_level: Option<u32>, body: Option<&str>| {
            crate::memory_cover::CoverEntry {
                start: "2026-01-01T00:00:00".into(),
                end: "2026-01-01T01:00:00".into(),
                chunk: Id::new([k; 16]).unwrap(),
                recall: "memory 2026-01-01T00:00:00..2026-01-01T01:00:00".into(),
                body: body.map(str::to_owned),
                sealed: sealed_level.is_some(),
                sealed_level,
                visual_impressions: Vec::new(),
            }
        };
        let belief_id = Id::new([0x21; 16]).unwrap();
        let topic_id = Id::new([0x22; 16]).unwrap();
        let selection = WakeSelection {
            cover: crate::memory_cover::CoverReport {
                text: String::new(),
                diagnostics: vec![],
                unavailable_summaries: 0,
                entries: vec![
                    entry(1, Some(3), Some("coarse era")),
                    entry(2, Some(3), None),
                    entry(3, Some(2), Some("")),
                    entry(4, Some(2), Some("mid bucket")),
                    entry(5, Some(0), Some("young finished")),
                    entry(6, None, Some("open piece")),
                ],
            },
            beliefs: Some(knowledge_model::CoverBeliefs {
                beliefs: vec![knowledge_model::CoverBelief {
                    revision: belief_id,
                    title: "Standing belief".into(),
                    content: "Belief body.".into(),
                    sole_head: true,
                    show: Some("# Standing belief\n\nBelief body.\n".into()),
                }],
                unreadable: vec![],
            }),
            topic: knowledge_model::recall::TopicReadings {
                pages: vec![(topic_id, "# Topic page\n\nTopic body.\n".into())],
                charge: 0,
                skipped: vec![],
            },
            goals: "Goals:\n".into(),
            presented: None,
        };

        let objects: Vec<serde_json::Value> = wake_pairs(&selection, 5, 5)
            .iter()
            .map(serialize_wake_pair)
            .collect();
        // 3 sealed recalls + 1 unsealed recall + 1 belief + 1 topic page + 1 goals = 7
        assert_eq!(objects.len(), 7);

        let sealed_levels: Vec<u64> = objects[..3]
            .iter()
            .map(|obj| {
                assert_eq!(obj.get("sealed"), Some(&serde_json::Value::Bool(true)));
                obj.get("sealed_level")
                    .and_then(serde_json::Value::as_u64)
                    .expect("sealed recall carries integer sealed_level")
            })
            .collect();
        assert_eq!(sealed_levels, [3, 2, 0]);
        assert!(sealed_levels.windows(2).all(|w| w[0] >= w[1]));

        // Unsealed recall, belief, topic page, and goals omit both markers.
        for obj in &objects[3..] {
            assert!(obj.get("sealed").is_none(), "unexpected sealed on {obj}");
            assert!(
                obj.get("sealed_level").is_none(),
                "unexpected sealed_level on {obj}"
            );
        }
        assert!(objects[3]["range"].is_string());
        assert!(objects[4]["command"]
            .as_str()
            .unwrap()
            .starts_with("knowledge show "));
        assert!(objects[5]["command"]
            .as_str()
            .unwrap()
            .starts_with("knowledge show --exact "));
        assert_eq!(objects[6]["command"], goals_command(5, 5));
    }

    /// Project receipt facts the way the live path does, so tests exercise the
    /// same join rather than a stand-in for it.
    fn receipts_archive(facts: &TribleSet) -> FactArchive {
        use triblespace::core::blob::encodings::succinctarchive::SuccinctArchive;
        FactArchive::new(vec![SuccinctArchive::from(facts)])
    }

    /// No receipts at all: every due occurrence is unpresented.
    fn nothing_presented() -> FactArchive {
        receipts_archive(&TribleSet::new())
    }

    /// A reader for tests whose receipts name no recipient: such receipts
    /// count for every persona, so any recipient reads them the same way.
    pub(super) fn anyone() -> Id {
        Id::new([0xA7; 16]).unwrap()
    }

    /// Receipts as main wrote them, naming no recipient. Tests written before
    /// receipts named their recipient keep exactly their old meaning.
    pub(super) fn unscoped_receipt_fragment(
        events: impl IntoIterator<Item = Id>,
        created_at: Inline<inlineencodings::NsTAIInterval>,
    ) -> Fragment {
        let mut fragment = Fragment::empty();
        for event in events {
            let receipt = entity! {
                metadata::tag: &KIND_PRESENTED,
                presentation::event: &event,
            };
            let id = receipt.root().expect("one receipt entity");
            fragment += receipt;
            fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: &created_at };
        }
        fragment
    }

    pub(super) fn unscoped_habit_receipt_fragment(
        due: impl IntoIterator<Item = (Id, Inline<inlineencodings::NsTAIInterval>)>,
        created_at: Inline<inlineencodings::NsTAIInterval>,
    ) -> Fragment {
        let mut fragment = Fragment::empty();
        for (habit, due_at) in due {
            let receipt = entity! {
                metadata::tag: &KIND_PRESENTED,
                presentation::habit: &habit,
                presentation::due_at: &due_at,
            };
            let id = receipt.root().expect("one habit receipt entity");
            fragment += receipt;
            fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: &created_at };
        }
        fragment
    }

    fn presented_habit_due(due: impl IntoIterator<Item = (Id, i64)>) -> FactArchive {
        let pairs: Vec<_> = due
            .into_iter()
            .map(|(habit, since)| {
                (
                    habit,
                    clock::point(Epoch::from_tai_seconds(since as f64)).unwrap(),
                )
            })
            .collect();
        let fragment = unscoped_habit_receipt_fragment(pairs, clock::point_now().unwrap());
        receipts_archive(&TribleSet::from(fragment))
    }

    fn test_message_event(id: Id) -> AttentionEvent {
        AttentionEvent::Message(NativeMessage {
            id,
            from: anyone(),
            to: anyone(),
            body: Fragment::empty().put("test".to_owned()),
            created_at: 0,
        })
    }

    fn presented(events: impl IntoIterator<Item = Id>) -> FactArchive {
        let fragment = unscoped_receipt_fragment(events, clock::point_now().unwrap());
        receipts_archive(&TribleSet::from(fragment))
    }

    fn due_habit(label: &str, since: i64, targeted: bool) -> DueHabit {
        DueHabit {
            label: label.to_owned(),
            nudge: "do it".to_owned(),
            since,
            targeted,
        }
    }

    #[test]
    fn daemon_pending_recovery_keeps_seen_occurrence_but_not_an_unreadable_clock() {
        let habit = *fucid();
        let mut due = HabitObservation::default();
        due.due
            .insert(habit, due_habit("owned reminder", 100, true));
        due.next_cooldown_at = Some(200);
        assert!(render_due_habits_unreceipted(&due, &nothing_presented(), anyone()).is_some());
        let mut seen = Some(due.clone());
        // All initial-pending invalidation sites use this boundary. Losing
        // inputs must stop their clock, not turn recovery into another arm.
        invalidate_pending_habit_context(true, &mut seen);
        assert_eq!(pending_habit_deadline(true, None, &seen), None);
        // Unchanged since the baseline, but still unreceipted, so still
        // reported: what decides is whether this observer has been SHOWN the
        // occurrence, not whether it changed since something it happens to
        // hold in memory.
        assert!(render_habit_transitions(
            seen.as_ref().unwrap(),
            &due,
            &nothing_presented(),
            anyone()
        )
        .is_some());
        assert_eq!(
            pending_habit_deadline(true, Some(&due), &seen),
            Some(Epoch::from_tai_seconds(200.0))
        );
        let mut next = due.clone();
        next.due
            .insert(habit, due_habit("owned reminder", 300, true));
        assert!(render_habit_transitions(
            seen.as_ref().unwrap(),
            &next,
            &nothing_presented(),
            anyone()
        )
        .is_some());
        invalidate_pending_habit_context(false, &mut seen);
        assert!(seen.is_none(), "one-shot rearm semantics remain unchanged");
    }

    #[test]
    fn a_fresh_completion_makes_the_next_due_a_new_event() {
        let habit = Id::new([7; 16]).unwrap();
        let mut previous = HabitObservation::default();
        previous.due.insert(habit, due_habit("tick", 100, true));
        let mut current = HabitObservation::default();
        current.due.insert(habit, due_habit("tick", 100, true));
        assert!(
            newly_due(&previous, &current).is_empty(),
            "the same due event is not news twice"
        );
        current.due.insert(habit, due_habit("tick", 1300, true));
        assert_eq!(
            newly_due(&previous, &current).len(),
            1,
            "the due after a fresh completion is a new event"
        );
    }

    #[test]
    fn a_due_occurrence_is_reported_until_its_receipt_exists_then_never_again() {
        let owned = Id::new([8; 16]).unwrap();
        let shared = Id::new([9; 16]).unwrap();
        let mut armed = HabitObservation::default();

        // A SHARED intention is reported. It used to stay a quiet baseline on
        // the reasoning that whoever saw its transition would take it -- but
        // when the due instant falls between one wait's exit and the next arm
        // NOBODY sees the transition, so that resolved to nobody, silently.
        // `work-ledger-grooming` (every 7d, addressed to everyone) was lost
        // exactly this way on 2026-09-18.
        armed
            .due
            .insert(shared, due_habit("work-ledger-grooming", 700, false));
        let (shared_report, shared_events) =
            render_due_habits_unreceipted(&armed, &nothing_presented(), anyone())
                .expect("a shared due occurrence is reported");
        assert!(shared_report.text.contains("work-ledger-grooming"));
        assert_eq!(shared_events, vec![(shared, 700)]);

        armed.due.insert(owned, due_habit("cc-tick", 1300, true));
        let (both, events) = render_due_habits_unreceipted(&armed, &nothing_presented(), anyone())
            .expect("both due occurrences are reported");
        assert!(both.text.contains("News: habit became due: cc-tick"));
        assert!(both.text.contains("work-ledger-grooming"));
        // The stream form: one line per due occurrence, its nudge on it.
        assert_eq!(both.stream.lines().count(), 2, "{}", both.stream);
        assert!(both
            .stream
            .lines()
            .any(|line| line.starts_with("habit became due: cc-tick: ")));
        assert_eq!(events.len(), 2);

        // Receipting ONE occurrence silences exactly that one. Targeting has
        // nothing to do with it; being shown does.
        let seen_shared = presented_habit_due([(shared, 700)]);
        let (only_owned, owned_events) =
            render_due_habits_unreceipted(&armed, &seen_shared, anyone())
                .expect("the unreceipted occurrence is still reported");
        assert!(only_owned.text.contains("cc-tick"));
        assert!(!only_owned.text.contains("work-ledger-grooming"));
        assert_eq!(owned_events, vec![(owned, 1300)]);

        // Receipt both and the watcher is quiet, however often it rearms.
        let seen_both = presented_habit_due([(shared, 700), (owned, 1300)]);
        assert!(render_due_habits_unreceipted(&armed, &seen_both, anyone()).is_none());
        assert!(render_due_habits_unreceipted(&armed, &seen_both, anyone()).is_none());

        // A fresh due of the SAME habit is a different occurrence: later
        // `since`, so the old receipt does not cover it.
        let mut again = HabitObservation::default();
        again.due.insert(owned, due_habit("cc-tick", 1900, true));
        let (recurred, _) = render_due_habits_unreceipted(&again, &seen_both, anyone())
            .expect("a later due occurrence is presented again");
        assert!(recurred.text.contains("cc-tick"));
    }

    use super::super::cli::{parse_wait_target, WaitTarget};
    use super::*;
    use crate::schemas::habit::{
        KIND_HABIT_ID, KIND_STATE_ID as KIND_HABIT_STATE_ID, STATE_PAUSED,
    };
    use std::fs;
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use triblespace::core::blob::encodings::succinctarchive::{
        OrderedUniverse, SuccinctArchive, UnionArchive,
    };
    use triblespace::core::blob::{Blob, IntoBlob};
    use triblespace::core::collection::{
        records::empty_metadata_handle, CollectionCommit, CollectionRecord, CollectionStore,
    };
    use triblespace::core::repo::{StorageClose, WantRead};

    fn write_report_to_writer(
        writer: &mut impl Write,
        report: &str,
        description: &str,
    ) -> Result<()> {
        let mut emit = |part| {
            let crate::out::Part::Text { text } = part else {
                bail!("expected report text")
            };
            writer.write_all(text.as_bytes())?;
            writer.flush()?;
            Ok(())
        };
        pollster::block_on(write_complete_report(
            &mut Out::new(&mut emit),
            report,
            description,
            &mut |_| {},
        ))
    }
    fn apply_news_to_writer(
        pile: &mut FacultyStore,
        signer: &SigningKey,
        _persona: Id,
        peek: bool,
        news: &News,
        prefix: &str,
        writer: &mut impl Write,
    ) -> Result<()> {
        let mut emit = |part| {
            let crate::out::Part::Text { text } = part else {
                bail!("expected report text")
            };
            writer.write_all(text.as_bytes())?;
            writer.flush()?;
            Ok(())
        };
        let collection = ReceiptSource::register(pile, &NodeKey::Legacy(signer.clone()))?.source;
        pollster::block_on(apply_prepared_news(
            pile,
            &NodeKey::Legacy(signer.clone()),
            collection,
            peek,
            news,
            prefix,
            NewsForm::Report,
            &mut Out::new(&mut emit),
            &mut |_, _, _| {},
        ))
    }

    static NEXT_TEST_PILE: AtomicU64 = AtomicU64::new(0);

    struct TestPile {
        dir: PathBuf,
        path: PathBuf,
        signer: SigningKey,
    }

    impl TestPile {
        fn node(&self) -> NodeKey {
            NodeKey::Legacy(self.signer.clone())
        }

        fn new() -> Self {
            // Run isolated tests with collection override environment cleared by the runner.
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = NEXT_TEST_PILE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "faculties-orient-succinct-{}-{nonce}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("test.pile");
            fs::File::create(&path).unwrap();
            let signer = SigningKey::from_bytes(&[7; 32]);
            Self { dir, path, signer }
        }
    }

    impl Drop for TestPile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn id(byte: u8) -> Id {
        Id::new([byte; 16]).unwrap()
    }

    fn archive(facts: &TribleSet) -> FactArchive {
        UnionArchive::new(vec![SuccinctArchive::<OrderedUniverse>::from(facts)])
    }

    #[test]
    fn resident_wake_keeps_standing_beliefs_and_prefers_its_own_work_on_rollover() {
        use clap::Parser;

        let (fixture, key, own, other, successor) = test_block_on(async {
            let fixture = TestPile::new();
            let key = fixture.dir.join("orient.key");
            let signer = crate::storage::initialize_signer(&fixture.path, Some(&key)).unwrap();
            let mut pile = open_store_as(&fixture.path, signer.verifying_key()).unwrap();
            let routing = test_storage();
            let signer = &signer;
            let memory = OrientSource::open(
                &routing,
                &mut pile,
                &NodeKey::Legacy(signer.clone()),
                MEMORY_SCOPE_ID,
                "Memory",
            )
            .await
            .unwrap();
            let knowledge = OrientSource::open(
                &routing,
                &mut pile,
                &NodeKey::Legacy(signer.clone()),
                KNOWLEDGE_SCOPE_ID,
                "Knowledge",
            )
            .await
            .unwrap();
            let own = *ufoid();
            let other = *ufoid();
            let other_writer = other;
            let piece = (crate::memory_cover::PIECE_NS / 1_000_000_000) as f64;
            let mut journal = Fragment::empty();
            for (text, start, end, writer) in [
                (
                    format!("Other memory. {}", "a".repeat(150)),
                    0.0,
                    0.93 * piece,
                    Some(other),
                ),
                (
                    format!("Own memory. {}", "b".repeat(150)),
                    256.0,
                    0.93 * piece + 256.0,
                    Some(own),
                ),
                (
                    "Other distinct memory".into(),
                    3.0 * piece + 10.0,
                    3.0 * piece + 20.0,
                    Some(other),
                ),
                (
                    "Legacy shared memory".into(),
                    7.0 * piece + 10.0,
                    7.0 * piece + 20.0,
                    None,
                ),
            ] {
                let (chunk, id) = crate::memory::chunk_fragment(crate::memory::ChunkDraft {
                    content: crate::memory::ChunkDraftContent::Text(text),
                    start_at: mention_moment(start),
                    end_at: mention_moment(end),
                    tags: Default::default(),
                    references: Default::default(),
                    about_exec_result: None,
                    about_archive_message: None,
                    observed_at: Default::default(),
                    aliases: Default::default(),
                    corrects: None,
                })
                .unwrap();
                journal += chunk;
                if let Some(writer) = writer {
                    journal += entity! { ExclusiveId::force_ref(&id) @ archive::author: writer };
                }
            }
            pile.commit(memory.source, signer, journal).unwrap();
            let people_source = OrientSource::open(
                &routing,
                &mut pile,
                &NodeKey::Legacy(signer.clone()),
                RELATIONS_SCOPE_ID,
                "Relations",
            )
            .await
            .unwrap();
            let mut people = Fragment::empty();
            for (person, label) in [(own, "astrolabe-keeper"), (other, "instrument-peer")] {
                people += relations::person_fragment(
                    person,
                    relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .0;
            }
            pile.commit(people_source.source, signer, people).unwrap();
            crate::storage::ensure_downstream(&mut pile, people_source.source, signer)
                .await
                .unwrap();

            let (mut wiki, signer_author) = knowledge_model::author_record(&signer.verifying_key());
            let (tag, cover_tag, _) = knowledge_model::tag_record("cover").unwrap();
            wiki += tag;
            let mut publish = |title: &str, content: String, standing, writer| {
                let (revision, id) =
                    knowledge_model::revision_record(knowledge_model::RevisionDraft {
                        title: title.into(),
                        content,
                        tags: if standing {
                            BTreeSet::from([cover_tag])
                        } else {
                            BTreeSet::new()
                        },
                        predecessors: BTreeSet::new(),
                        author: signer_author,
                        authored_at: mention_moment(0.0),
                    })
                    .unwrap();
                wiki += revision;
                if let Some(writer) = writer {
                    wiki +=
                        crate::schemas::wiki::authorship_fragment(id, Some(writer), None).unwrap();
                }
            };
            for number in 0..6 {
                publish(
                    &format!("Standing belief {number}"),
                    format!("The astrolabe belief {number}."),
                    true,
                    Some(own),
                );
            }
            publish(
                "Relevant shared reading",
                format!("An astrolabe measures altitude. {}", "s".repeat(500)),
                false,
                None,
            );
            publish(
                "Other ordinary reading",
                "An unrelated reminder.".into(),
                false,
                Some(other),
            );
            publish(
                "Own reading",
                "Read the dated instrument receipt.".into(),
                false,
                Some(own),
            );
            pile.commit(knowledge.source, signer, wiki).unwrap();

            let mut render = async |preferred_author, brief: Option<&'static str>| {
                let mut report = String::new();
                cmd_wake(
                    &routing,
                    &mut pile,
                    &NodeKey::Legacy(signer.clone()),
                    None,
                    &WakeOptions {
                        chars: 2_000,
                        preferred_author,
                        tint: brief.map(|brief| WakeTint {
                            about: brief.into(),
                            keep_standing_beliefs: true,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    false,
                    &mut Out::new(&mut |part| {
                        let crate::out::Part::Text { text } = part else {
                            bail!("expected wake text")
                        };
                        report.push_str(&text);
                        Ok(())
                    }),
                )
                .await
                .unwrap();
                report
            };

            let ordinary = render(None, None).await;
            let first = render(None, Some("astrolabe")).await;
            let successor = render(Some(own), Some("astrolabe")).await;
            let repeated = render(Some(own), Some("astrolabe")).await;
            let without_brief = render(Some(own), None).await;
            let other = render(Some(other), Some("astrolabe")).await;
            let unknown = render(Some(*ufoid()), Some("astrolabe")).await;
            let signer_only = render(Some(signer_author), Some("astrolabe")).await;
            for wake in [&ordinary, &first, &successor, &without_brief, &other] {
                assert!(wake.contains("Legacy shared memory"), "{wake}");
                for number in 0..6 {
                    assert_eq!(
                        wake.matches(&format!("Standing belief {number}")).count(),
                        1,
                        "{wake}"
                    );
                }
            }
            assert!(
                !ordinary.contains("Knowledge (about this topic)"),
                "{ordinary}"
            );
            assert!(
                first.contains("Other memory.") && !first.contains("Own memory."),
                "{first}"
            );
            assert!(
                successor.contains("Own memory.") && !successor.contains("Other memory."),
                "{successor}"
            );
            assert!(
                other.contains("Other memory.") && !other.contains("Own memory."),
                "{other}"
            );
            assert!(
                successor.contains("Own reading") && !first.contains("Own reading"),
                "{successor}"
            );
            assert!(without_brief.contains(knowledge_model::recall::AUTHOR_HEADING));
            assert!(without_brief.contains("Own reading"));
            assert!(
                other.contains("Other ordinary reading") && !other.contains("Own reading"),
                "{other}"
            );
            for wake in [&first, &successor, &other] {
                let (journal, remainder) = wake.split_once("\nBeliefs (cover):").unwrap();
                let (_, readings) = remainder
                    .split_once(knowledge_model::recall::HEADING)
                    .unwrap();
                let (readings, _) = readings.split_once("\nGoals:").unwrap();
                assert!(readings.contains("Relevant shared reading"), "{wake}");
                assert!(journal.chars().count() <= 2_000);
                assert!(knowledge_model::recall::HEADING.len() + readings.chars().count() <= 1_000);
            }
            assert_eq!(successor, repeated);
            assert_eq!(first, unknown);
            assert_eq!(first, signer_only);
            pile.close().unwrap();
            (fixture, key, own, other_writer, successor)
        });
        let orient = |command: &[&str]| -> Result<String> {
            let mut argv = vec![
                "orient",
                "--pile",
                fixture.path.to_str().unwrap(),
                "--key",
                key.to_str().unwrap(),
            ];
            argv.extend(command);
            let cli = super::super::cli::Cli::try_parse_from(argv).unwrap();
            let mut output = String::new();
            super::super::cli::execute(
                cli,
                &mut Out::new(&mut |part| {
                    let crate::out::Part::Text { text } = part else {
                        bail!("expected wake text")
                    };
                    output.push_str(&text);
                    Ok(())
                }),
            )?;
            Ok(output)
        };
        let wake_pairs = |selection: &[&str]| {
            let mut command = vec![
                "--persona",
                "not-an-attention-recipient",
                "wake",
                "--pairs",
                "--raw-memory",
                "--about",
                "astrolabe",
                "--keep-standing-beliefs",
                "--chars",
                "2000",
            ];
            command.extend(selection);
            orient(&command)
        };
        let pairs = |preferred_author: Option<Id>| {
            let author = preferred_author.map(|id| format!("{id:x}"));
            let mut selection = Vec::new();
            if let Some(author) = &author {
                selection.extend(["--preferred-author", author.as_str()]);
            }
            wake_pairs(&selection)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        for (author, recalled, omitted) in [
            (None, "Other memory.", "Own memory."),
            (Some(own), "Own memory.", "Other memory."),
        ] {
            let pairs = pairs(author);
            let recall = |text: &str| {
                pairs
                    .iter()
                    .find(|pair| pair["output"].as_str().unwrap().contains(text))
            };
            assert!(recall(recalled).unwrap()["command"]
                .as_str()
                .unwrap()
                .starts_with("memory raw "));
            assert!(recall(omitted).is_none());
            assert!(recall("Legacy shared memory").is_some());
            assert!(recall("Relevant shared reading").is_some());
            assert_eq!(recall("Own reading").is_some(), author.is_some());
            for number in 0..6 {
                let title = format!("Standing belief {number}");
                assert_eq!(
                    pairs
                        .iter()
                        .filter(|pair| pair["output"].as_str().unwrap().contains(&title))
                        .count(),
                    1
                );
            }
        }

        // `--for` names the person whose recollections come forward: its
        // label or hex resolves through Relations to the same preference.
        let (own_hex, other_hex) = (format!("{own:x}"), format!("{other:x}"));
        let preferred = wake_pairs(&["--preferred-author", &own_hex]).unwrap();
        for selection in [
            &["--for", "astrolabe-keeper"][..],
            &["--for", &own_hex],
            &["--for", "astrolabe-keeper", "--preferred-author", &own_hex],
        ] {
            assert_eq!(wake_pairs(selection).unwrap(), preferred, "{selection:?}");
        }
        assert_ne!(wake_pairs(&[]).unwrap(), preferred);
        for shared in [
            "Other distinct memory",
            "Legacy shared memory",
            "Relevant shared reading",
        ] {
            assert_eq!(
                preferred.matches(shared).count(),
                1,
                "{shared}: {preferred}"
            );
        }
        let refused = wake_pairs(&[
            "--for",
            "astrolabe-keeper",
            "--preferred-author",
            &other_hex,
        ])
        .unwrap_err()
        .to_string();
        assert!(
            refused.contains(&own_hex) && refused.contains(&other_hex),
            "{refused}"
        );
        // The report wake takes `--for` too, without a persona to record.
        let report = orient(&[
            "wake",
            "--about",
            "astrolabe",
            "--chars",
            "2000",
            "--for",
            "astrolabe-keeper",
        ])
        .unwrap();
        // The CLI adds build diagnostics after the wake; the wake itself is
        // the preferred-author render.
        let wake = |report: &str| {
            report
                .split("\nMemory diagnostics")
                .next()
                .unwrap()
                .to_owned()
        };
        assert_eq!(wake(&report), wake(&successor));
        assert!(report.contains("Other distinct memory"), "{report}");
        if let Some(path) = std::env::var_os("FACULTIES_EXPORT_AUTHOR_WAKE_FIXTURE") {
            let path = PathBuf::from(path);
            fs::create_dir(&path).unwrap();
            fs::copy(&fixture.path, path.join("fixture.pile")).unwrap();
            fs::copy(&key, path.join("fixture.key")).unwrap();
            fs::write(path.join("author.txt"), format!("{own:x}\n")).unwrap();
        }
    }

    #[test]
    fn explicit_workspace_routes_inputs_indexes_and_receipts() {
        use crate::schemas::orient::RECEIPTS_SCOPE_ID;
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};

        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let knowledge_writer = SigningKey::from_bytes(&[37; 32]);
            let mut routes = crate::storage::CollectionRoutes::new();
            // The alternate descriptors differ from all signer-private defaults.
            for scope in [
                MESSAGE_SCOPE_ID,
                MAIL_SCOPE_ID,
                TEAMS_SCOPE_ID,
                DISCORD_SCOPE_ID,
                GOALS_SCOPE_ID,
                RELATIONS_SCOPE_ID,
                HABIT_SCOPE_ID,
                MEMORY_SCOPE_ID,
                KNOWLEDGE_SCOPE_ID,
                RECEIPTS_SCOPE_ID,
            ] {
                let collection = pile
                    .collection(
                        crate::collection_names::require_name(scope),
                        CollectionPolicy::new(
                            AdmissionPolicy::Open,
                            AdmissionPolicy::direct(if scope == KNOWLEDGE_SCOPE_ID {
                                knowledge_writer.verifying_key()
                            } else {
                                fixture.signer.verifying_key()
                            }),
                        ),
                    )
                    .unwrap();
                routes.insert(scope, collection.handle());
            }
            let routing = test_storage().with_collections(routes.clone());
            let sources = OrientSources::open(&routing, &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            for (scope, source) in [
                (MESSAGE_SCOPE_ID, sources.messages),
                (MAIL_SCOPE_ID, sources.mail),
                (TEAMS_SCOPE_ID, sources.teams),
                (DISCORD_SCOPE_ID, sources.discord),
                (GOALS_SCOPE_ID, sources.goals),
                (RELATIONS_SCOPE_ID, sources.relations),
                (HABIT_SCOPE_ID, sources.habits.unwrap()),
            ] {
                assert_eq!(source.source.handle(), routes[&scope]);
            }
            assert_eq!(
                sources.presentations.source.handle(),
                routes[&RECEIPTS_SCOPE_ID]
            );
            assert_eq!(
                sources.goals_status,
                goals::status_register_for_source(&mut pile, sources.goals.source,).unwrap()
            );

            let receipts = sources.presentations.source;
            save_presentations(&mut pile, &fixture.node(), receipts, anyone(), [id(91)]).unwrap();
            commit_habit_receipts(
                &mut pile,
                &fixture.node(),
                receipts,
                anyone(),
                &[(id(92), 100)],
            )
            .unwrap();
            apply_prepared_news(
                &mut pile,
                &fixture.node(),
                receipts,
                false,
                &News::Report {
                    messages_only: false,
                    recipient: anyone(),
                    text: "Selected workspace news\n".to_owned(),
                    stream: "Selected workspace news\n".to_owned(),
                    events: vec![id(93)],
                },
                "",
                NewsForm::Report,
                &mut Out::new(&mut |_| Ok(())),
                &mut |_, _, _| {},
            )
            .await
            .unwrap();
            // Presentation writes land in the selected receipt root and, by
            // the writer's own ensure, in that root's attached fact indexes.
            let snapshot = pile.snapshot().unwrap();
            let receipt_views = [
                receipts.handle(),
                sources.presentations.succinct.handle(),
                sources.presentations.rank9.handle(),
            ];
            assert!(snapshot
                .records()
                .unwrap()
                .map(Result::unwrap)
                .all(|record| receipt_views.contains(&record.collection())));

            let knowledge = OrientSource::open(
                &routing,
                &mut pile,
                &fixture.node(),
                KNOWLEDGE_SCOPE_ID,
                "Knowledge",
            )
            .await
            .unwrap();
            let (author, author_id) =
                knowledge_model::author_record(&fixture.signer.verifying_key());
            let (tag, tag_id, _) = knowledge_model::tag_record("cover").unwrap();
            let draft = knowledge_model::RevisionDraft {
                title: "Selected workspace belief".to_owned(),
                content: "The selected Knowledge also owns its latest index.".to_owned(),
                tags: BTreeSet::from([tag_id]),
                predecessors: BTreeSet::new(),
                author: author_id,
                authored_at: clock::point_now().unwrap(),
            };
            let (revision, _) = knowledge_model::revision_record(draft.clone()).unwrap();
            let reading = |title: &str| {
                knowledge_model::revision_record(knowledge_model::RevisionDraft {
                    title: title.into(),
                    content: "An astrolabe measures altitude.".into(),
                    tags: BTreeSet::new(),
                    ..draft.clone()
                })
                .unwrap()
                .0
            };
            let default_knowledge = open_configured(
                &mut pile,
                KNOWLEDGE_SCOPE_ID,
                fixture.signer.verifying_key(),
            )
            .unwrap();
            pile.commit(
                default_knowledge,
                &fixture.signer,
                author.clone() + reading("Other workspace"),
            )
            .unwrap();
            pile.commit(
                knowledge.source,
                &knowledge_writer,
                author + tag + revision + reading("Selected astrolabe"),
            )
            .unwrap();
            let mut report = String::new();
            cmd_wake(
                &routing,
                &mut pile,
                &fixture.node(),
                None,
                &WakeOptions {
                    chars: 2048,
                    tint: Some(WakeTint {
                        about: "astrolabe".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                true,
                &mut Out::new(&mut |part| {
                    let crate::out::Part::Text { text } = part else {
                        bail!("expected text")
                    };
                    report.push_str(&text);
                    Ok(())
                }),
            )
            .await
            .unwrap();
            assert!(report.contains("Selected workspace belief"), "{report}");
            assert!(report.contains("Selected astrolabe"), "{report}");
            assert!(!report.contains("Other workspace"), "{report}");
            let memory = OrientSource::open(
                &routing,
                &mut pile,
                &fixture.node(),
                MEMORY_SCOPE_ID,
                "Memory",
            )
            .await
            .unwrap();
            let (chunk, _) = crate::memory::chunk_fragment(crate::memory::ChunkDraft {
                content: crate::memory::ChunkDraftContent::Text(
                    "A journal in this workspace.".into(),
                ),
                start_at: mention_moment(1.0),
                end_at: mention_moment(2.0),
                tags: Default::default(),
                references: Default::default(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: Default::default(),
                aliases: Default::default(),
                corrects: None,
            })
            .unwrap();
            pile.commit(memory.source, &fixture.signer, chunk).unwrap();
            let (goal, _) =
                goals::goal_fragment("An owned goal", Vec::new(), None, mention_moment(1.0))
                    .unwrap();
            pile.commit(sources.goals.source, &fixture.signer, goal)
                .unwrap();
            crate::storage::ensure_downstream(&mut pile, sources.goals.source, &fixture.signer)
                .await
                .unwrap();
            // The node's maintainer seeds and carries the status register, a
            // registered target there; the Goals writer's ensure finds it after.
            crate::storage::tolerate_own_lag(
                pile.maintain_attached(sources.goals_status, &fixture.signer)
                    .await,
            )
            .unwrap();
            routes.retain(|scope, _| [MEMORY_SCOPE_ID, GOALS_SCOPE_ID].contains(scope));
            let missing = test_storage().with_collections(routes.clone());
            let options = WakePairsOptions {
                chars: 2048,
                about: Some("astrolabe".into()),
                ..WakePairsOptions::default()
            };
            fn capture_text(
                buffer: &mut String,
            ) -> impl FnMut(crate::out::Part) -> Result<()> + '_ {
                |part| match part {
                    crate::out::Part::Text { text } => {
                        buffer.push_str(&text);
                        Ok(())
                    }
                    _ => bail!("expected text"),
                }
            }
            let mut emitted = String::new();
            let diagnostics = cmd_wake_pairs(
                &missing,
                &mut pile,
                &fixture.node(),
                &options,
                None,
                &mut Out::new(&mut capture_text(&mut emitted)),
            )
            .await
            .unwrap();
            assert!(diagnostics
                .iter()
                .any(|line| line.contains("no Knowledge role")));
            let pairs: Vec<serde_json::Value> = emitted
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(pairs.len(), 2);
            assert!(pairs[0]["command"].as_str().unwrap().starts_with("memory "));
            assert!(pairs[0]["output"]
                .as_str()
                .unwrap()
                .contains("A journal in this workspace."));
            assert_eq!(pairs[1]["command"], goals_command(5, 5));
            let mut goals = String::new();
            let mut goal_notes = Vec::new();
            cmd_goals(
                &missing,
                &mut pile,
                &fixture.node(),
                5,
                5,
                &mut Out::new(&mut |part| {
                    match part {
                        crate::out::Part::Text { text } => goals.push_str(&text),
                        crate::out::Part::Note { text } => goal_notes.push(text),
                        _ => bail!("expected text or a note"),
                    }
                    Ok(())
                }),
            )
            .await
            .unwrap();
            assert!(goal_notes.is_empty(), "{goal_notes:?}");
            assert!(goals.contains("An owned goal"));
            assert_eq!(pairs[1]["output"], goals);
            let denied = pile
                .collection(
                    "wiki",
                    CollectionPolicy::new(
                        AdmissionPolicy::direct(knowledge_writer.verifying_key()),
                        AdmissionPolicy::direct(knowledge_writer.verifying_key()),
                    ),
                )
                .unwrap();
            routes.insert(KNOWLEDGE_SCOPE_ID, denied.handle());
            let mut options = CoverOpts::plain(2048);
            options.about = Some("astrolabe".into());
            let denial = wake_selection(
                &test_storage().with_collections(routes),
                &mut pile,
                &fixture.node(),
                None,
                options,
                None,
                5,
                5,
            )
            .await
            .err()
            .unwrap();
            assert!(format!("{denial:#}").contains("READ"));
            assert!(pile.health().started_at.is_none());
            pile.close().unwrap();
        });
    }

    #[test]
    fn explicit_workspace_missing_roles_and_read_denial_never_fall_back() {
        use crate::schemas::orient::RECEIPTS_SCOPE_ID;
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};

        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let foreign = SigningKey::from_bytes(&[98; 32]);
            let read_only = pile
                .collection(
                    "message",
                    CollectionPolicy::new(
                        AdmissionPolicy::Open,
                        AdmissionPolicy::direct(foreign.verifying_key()),
                    ),
                )
                .unwrap();
            let denied = pile
                .collection(
                    "relations",
                    CollectionPolicy::new(
                        AdmissionPolicy::direct(foreign.verifying_key()),
                        AdmissionPolicy::direct(fixture.signer.verifying_key()),
                    ),
                )
                .unwrap();
            let read_only_receipts = pile
                .collection(
                    "orient-receipts",
                    CollectionPolicy::new(
                        AdmissionPolicy::Open,
                        AdmissionPolicy::direct(foreign.verifying_key()),
                    ),
                )
                .unwrap();
            let routing = test_storage().with_collections(BTreeMap::from([
                (MESSAGE_SCOPE_ID, read_only.handle()),
                (RELATIONS_SCOPE_ID, denied.handle()),
                (RECEIPTS_SCOPE_ID, read_only_receipts.handle()),
            ]));
            let source = OrientSource::open(
                &routing,
                &mut pile,
                &fixture.node(),
                MESSAGE_SCOPE_ID,
                "Message",
            )
            .await
            .unwrap();
            assert_eq!(source.source, read_only, "a read must not require WRITE");
            let error = OrientSource::open(
                &routing,
                &mut pile,
                &fixture.node(),
                RELATIONS_SCOPE_ID,
                "Relations",
            )
            .await
            .err()
            .expect("WRITE does not imply READ");
            assert!(format!("{error:#}").contains("READ"));
            let receipts = ReceiptSource::open(&routing, &mut pile, &fixture.node())
                .await
                .unwrap();
            let error = save_presentations(
                &mut pile,
                &fixture.node(),
                receipts.source,
                anyone(),
                [id(94)],
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains("WRITE"));
            let missing = test_storage().with_collections(BTreeMap::new());
            let before = pile.snapshot().unwrap().blobs().count();
            let error = OrientSource::open(
                &missing,
                &mut pile,
                &fixture.node(),
                MESSAGE_SCOPE_ID,
                "Message",
            )
            .await
            .err()
            .expect("an omitted role stays unconfigured");
            assert!(format!("{error:#}").contains("unconfigured"));
            let error = ReceiptSource::open(&missing, &mut pile, &fixture.node())
                .await
                .err()
                .expect("no implicit private receipt root");
            assert!(format!("{error:#}").contains("orient-receipts"));
            assert_eq!(pile.snapshot().unwrap().blobs().count(), before);
            assert!(pile.snapshot().unwrap().records().unwrap().next().is_none());
            assert!(pile.health().started_at.is_none());
            pile.close().unwrap();
        });
    }

    #[test]
    fn attention_keeps_direct_self_mail_but_excludes_self_authored_goal_changes() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let persona = id(200);
            let alias = id(201);
            let other = id(1);
            let mut people = Fragment::empty();
            for (person, label) in [
                (persona, "observer"),
                (alias, "old-observer"),
                (other, "peer"),
            ] {
                people += relations::person_fragment(
                    person,
                    relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .0;
            }
            people += entity! {
                metadata::tag: &KIND_IDENTITY_VERDICT,
                relation_identity::low: &persona,
                relation_identity::high: &alias,
                relation_identity::same: true,
            };
            let group = id(196);
            let membership =
                relations::group_snapshot_fragment(group, "team", &[alias], &[]).unwrap();
            let snapshot = membership.root().unwrap();
            people += membership;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let now = clock::point_now().unwrap();
            let mut facts = Fragment::empty();
            let mut expected = BTreeSet::new();
            // Historical authored Status facts remain in the pile but are no
            // longer an Orient input or a source of window announcements.
            let historical = crate::collection_names::open(
                &mut pile,
                crate::schemas::status::DEFAULT_SCOPE_ID,
                fixture.signer.verifying_key(),
            )
            .unwrap();
            let mut windows = Fragment::empty();
            for window in [persona, alias, other] {
                windows += entity! {
                    metadata::tag: &crate::schemas::status::KIND_STATUS_UPDATE,
                    crate::schemas::status::status::window: &window,
                };
            }
            pile.commit(historical, &fixture.signer, windows).unwrap();
            // The mixed event puts the external actor first in key order:
            // choosing just one attribution cannot establish "not mine".
            for (label, actor, extra_self, visible) in [
                ("exact", Some(persona), false, false),
                ("alias", Some(alias), false, false),
                ("mixed", Some(other), true, false),
                ("external", Some(other), false, true),
                ("unknown", None, false, true),
            ] {
                let (goal, goal_id) =
                    goals::goal_fragment(label, vec!["observer".to_owned()], None, now).unwrap();
                facts += goal;
                let mut status = goals::status_fragment(goal_id, "doing", actor, now).unwrap();
                let status_id = status.root().unwrap();
                let (mut note, note_id) =
                    goals::note_fragment(goal_id, label, vec![], vec![], vec![], actor, now)
                        .unwrap();
                if extra_self {
                    status += entity! { ExclusiveId::force_ref(&status_id) @ board::by: &alias };
                    note += entity! { ExclusiveId::force_ref(&note_id) @ board::by: &alias };
                }
                facts += status;
                facts += note;
                if visible {
                    expected.extend([status_id, note_id]);
                }
            }
            // Writing on a goal subscribes nobody: another person's later
            // update on an untagged goal the persona (here as its alias) once
            // commented on is not news.
            let (goal, goal_id) = goals::goal_fragment("commented", vec![], None, now).unwrap();
            facts += goal;
            facts +=
                goals::note_fragment(goal_id, "mine", vec![], vec![], vec![], Some(alias), now)
                    .unwrap()
                    .0;
            facts += goals::status_fragment(goal_id, "done", Some(other), now).unwrap();
            // A goal without a status/actor is likewise unknown, not self.
            let (goal, goal_id) =
                goals::goal_fragment("bare", vec!["observer".to_owned()], None, now).unwrap();
            facts += goal;
            expected.insert(goal_id);
            pile.commit(sources.goals.source, &fixture.signer, facts)
                .unwrap();
            let (mut messages, announcement) = message::message_fragment(
                other,
                &message::Recipient::Group {
                    anchor: group,
                    snapshot,
                    basis: crate::schemas::message::GROUP_SNAPSHOT_BASIS_WITNESSED,
                },
                "team news",
                now,
            );
            messages +=
                entity! { ExclusiveId::force_ref(&announcement) @ local_message::to: persona };
            expected.insert(announcement);
            let mut mixed = None;
            for (label, sender, recipient, extra_self, visible) in [
                ("self", persona, persona, false, true),
                ("alias", alias, persona, false, true),
                ("mixed", other, persona, true, true),
                ("external", other, persona, false, true),
                // An opaque sender without a Relations profile is not self.
                ("unknown", id(199), persona, false, true),
                ("elsewhere", other, id(198), false, false),
            ] {
                let body = messages.put(label.to_owned());
                let mut envelope =
                    message::envelope_fragment(sender, recipient, body, now, None, None);
                let envelope_id = envelope.root().unwrap();
                if extra_self {
                    mixed = Some(envelope_id);
                    envelope += entity! { ExclusiveId::force_ref(&envelope_id) @
                        local_message::from: &alias,
                        local_message::to: &alias,
                    };
                }
                messages += envelope;
                if visible {
                    expected.insert(envelope_id);
                }
            }
            // A senderless fragment still does not satisfy Message's typed
            // envelope query; do not change that pre-existing reader policy.
            let body: message::TextHandle = messages.put("no sender".to_owned());
            messages += entity! {
                metadata::tag: &KIND_MESSAGE_ID,
                local_message::to: &persona,
                local_message::body: body,
                metadata::created_at: now,
            };
            pile.commit(sources.messages.source, &fixture.signer, messages)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let view =
                load_attention_view(&observation.query(&observation.snapshot), persona).unwrap();
            assert_eq!(view.ids().collect::<BTreeSet<_>>(), expected);
            let mixed = mixed.unwrap();
            let mut direct = observation.query(&observation.snapshot);
            direct.addressed_only = true;
            let addressed = load_attention_view(&direct, persona).unwrap();
            assert!(addressed.events.contains_key(&mixed));
            assert!(!addressed.events.contains_key(&announcement));
            let event = &view.events[&mixed];
            let query = observation.query(&observation.snapshot);
            let report = news_report_entry(&query, event, persona, &mut None, &mut None).unwrap();
            assert!(report.contains("from old-observer "), "{report}");
            assert!(report.ends_with(": mixed\n"));
            let stream = render_news_stream(&query, std::slice::from_ref(event), persona).unwrap();
            assert!(stream.contains("old-observer "), "{stream}");
            assert!(!view
                .pending(&presented([mixed]), persona)
                .events
                .contains_key(&mixed));
            pile.close().unwrap();
        });
    }

    #[test]
    fn quiet_account_mail_is_stored_but_is_not_attention() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let persona = id(200);
            let people = relations::person_fragment(
                persona,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let config = |quiet: bool, predecessors: Vec<Id>| mail_model::AccountConfigInput {
                address: "box@example.test".into(),
                display_name: "Box".into(),
                imap_endpoint: "imap.example.test:993".into(),
                smtp_endpoint: "smtp.example.test:465".into(),
                username: "box@example.test".into(),
                credential: id(90),
                enabled: true,
                quiet,
                predecessors,
            };
            let incoming = |account: Id, config: Id, uid: u32| {
                let raw = format!(
                    "Message-ID: <{uid}@example.test>\r\nFrom: sender@example.test\r\n\
                     To: box@example.test\r\nSubject: notice {uid}\r\n\r\nbody\r\n"
                );
                mail_model::imap_publication(account, config, "INBOX", 1, uid, raw.as_bytes())
                    .unwrap()
            };
            let mut facts = Fragment::empty();
            // An archive, an ordinary inbox configured as every config was
            // before quietness existed, and a fork split between the two.
            let (archive, inbox, forked) = (id(81), id(82), id(83));
            let (fragment, archive_config) =
                mail_model::account_config_fragment(archive, config(true, vec![])).unwrap();
            facts += fragment;
            let (fragment, inbox_config) =
                mail_model::account_config_fragment(inbox, config(false, vec![])).unwrap();
            assert!(
                find!(v: bool, pattern!(fragment.facts(), [{ _?c @ mail_account::quiet: ?v }]))
                    .next()
                    .is_none(),
                "an attention config carries no quiet fact, exactly like an old one"
            );
            facts += fragment;
            let (fragment, fork_base) =
                mail_model::account_config_fragment(forked, config(true, vec![])).unwrap();
            facts += fragment;
            let mut fork_head = |quiet: bool, display_name: &str| {
                let mut input = config(quiet, vec![fork_base]);
                input.display_name = display_name.into();
                let (fragment, head) = mail_model::account_config_fragment(forked, input).unwrap();
                facts += fragment;
                head
            };
            let fork_quiet = fork_head(true, "Quiet head");
            fork_head(false, "Inbox head");
            let archived = incoming(archive, archive_config, 1);
            let delivered = incoming(inbox, inbox_config, 2);
            let fork_mail = incoming(forked, fork_quiet, 3);
            let (archived_wire, delivered_wire, fork_wire) =
                (archived.wire, delivered.wire, fork_mail.wire);
            facts += archived.mail;
            facts += delivered.mail;
            facts += fork_mail.mail;
            pile.commit(sources.mail.source, &fixture.signer, facts)
                .unwrap();

            macro_rules! attention {
                () => {{
                    maintain_sources(&mut pile, &fixture.signer, &sources)
                        .await
                        .unwrap();
                    let observation = observe_current_sources(&mut pile, &sources).unwrap();
                    let query = observation.query(&observation.snapshot);
                    let shown = native_unread_mail(&query, persona).unwrap();
                    let view = load_attention_view(&query, persona).unwrap();
                    assert_eq!(
                        shown.keys().copied().collect::<BTreeSet<_>>(),
                        view.ids().collect::<BTreeSet<_>>()
                    );
                    view.ids().collect::<BTreeSet<_>>()
                }};
            }
            // The archive's mail is resident, but only the inbox and the
            // fork with one inbox head are attention.
            assert_eq!(attention!(), BTreeSet::from([delivered_wire, fork_wire]));

            // A successor that drops quietness makes the archive's mail
            // attention again; the observation still cites the old config.
            let (fragment, _) =
                mail_model::account_config_fragment(archive, config(false, vec![archive_config]))
                    .unwrap();
            pile.commit(sources.mail.source, &fixture.signer, fragment)
                .unwrap();
            assert_eq!(
                attention!(),
                BTreeSet::from([archived_wire, delivered_wire, fork_wire])
            );
            pile.close().unwrap();
        });
    }

    #[test]
    fn nonhost_input_and_receipts_wait_for_host_upkeep() {
        test_block_on(async {
            let fixture = TestPile::new();
            let reader_key = SigningKey::from_bytes(&[73; 32]);
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            // External Relations are owned elsewhere; notification receipts
            // remain this local writer's collection.
            let mut sources = OrientSources::open(
                &test_storage(),
                &mut pile,
                &NodeKey::Legacy(reader_key.clone()),
                false,
            )
            .await
            .unwrap();
            sources.relations = OrientSource::open(
                &test_storage(),
                &mut pile,
                &fixture.node(),
                RELATIONS_SCOPE_ID,
                "Relations",
            )
            .await
            .unwrap();
            let known = id(71);
            let pending = id(72);
            let person = |person, label: &str| {
                relations::person_fragment(
                    person,
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .0
            };
            pile.commit(
                sources.relations.source,
                &fixture.signer,
                person(known, "resident-reader"),
            )
            .unwrap();
            sources
                .relations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            pile.commit(
                sources.relations.source,
                &fixture.signer,
                person(pending, "pending-reader"),
            )
            .unwrap();
            let before = pile.snapshot().unwrap();
            let records: Vec<_> = before.records().unwrap().map(Result::unwrap).collect();
            // Raw resident input stays pending until host upkeep publishes it.
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            assert_eq!(
                person_anchors(observation.facts.relations.view()),
                BTreeSet::from([known]),
            );
            assert_eq!(observation.facts.relations.collection.residual().len(), 1);
            assert_eq!(
                pile.snapshot()
                    .unwrap()
                    .records()
                    .unwrap()
                    .map(Result::unwrap)
                    .collect::<Vec<_>>(),
                records,
                "a nonwriter read must not publish records for lagging external input",
            );

            let event = id(74);
            save_test_presentations(&mut pile, &reader_key, [event]).unwrap();
            sources
                .presentations
                .maintain(&mut pile, &reader_key)
                .await
                .unwrap();
            let next = observe_current_sources(&mut pile, &sources).unwrap();
            assert!(!next.facts.presentations.contains(event));
            assert_eq!(next.facts.presentations.collection.residual().len(), 1);
            assert_eq!(
                person_anchors(next.facts.relations.view()),
                BTreeSet::from([known])
            );

            // The actual local host can attach both external input and the
            // other signer's receipt. Nonhost ATTACHes did not supply visibility.
            sources
                .relations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let caught_up = observe_current_sources(&mut pile, &sources).unwrap();
            assert!(caught_up.facts.presentations.contains(event));
            assert_eq!(
                person_anchors(caught_up.facts.relations.view()),
                BTreeSet::from([known, pending]),
            );
            pile.close().unwrap();
        });
    }

    #[test]
    fn unprojected_receipts_do_not_block_passive_observation() {
        test_block_on(async {
            let fixture = TestPile::new();
            let reader_key = SigningKey::from_bytes(&[73; 32]);
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let mut sources = OrientSources::open(
                &test_storage(),
                &mut pile,
                &NodeKey::Legacy(reader_key.clone()),
                false,
            )
            .await
            .unwrap();
            sources.presentations = ReceiptSource::register(&mut pile, &fixture.node()).unwrap();
            pile.commit(
                sources.presentations.source,
                &fixture.signer,
                unscoped_receipt_fragment([id(76)], clock::point_now().unwrap()),
            )
            .unwrap();
            let before = pile.snapshot().unwrap();
            let records: Vec<_> = before.records().unwrap().map(Result::unwrap).collect();
            // An unattached receipt stays pending without blocking. Until
            // upkeep, a report can repeat; a passive read never publishes.
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            assert!(!observation.facts.presentations.contains(id(76)));
            assert_eq!(
                observation.facts.presentations.collection.residual().len(),
                1
            );
            assert_eq!(
                pile.snapshot()
                    .unwrap()
                    .records()
                    .unwrap()
                    .map(Result::unwrap)
                    .collect::<Vec<_>>(),
                records,
                "reading an unattached receipt never performs upkeep or blocks",
            );
            assert!(observation.snapshot.wants().unwrap().next().is_none());
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let ready = observe_current_sources(&mut pile, &sources).unwrap();
            assert!(ready.facts.presentations.contains(id(76)));
            pile.close().unwrap();
        });
    }

    #[test]
    fn typed_only_overview_reads_quota_and_both_wakes_read_a_fresh_memory() -> Result<()> {
        use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};
        let fixture = TestPile::new();
        let key = fixture.dir.join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::new(fixture.path.clone(), Some(key));
        let now = crate::quota::tai_ns_to_unix(clock::tai_nanoseconds_now()?);
        let quota = crate::quota::Quota::with_storage(storage.clone()).record(
            crate::quota::Observation {
                provider: crate::schemas::quota::PROVIDER_CLAUDE,
                account: "a1b2c3d4".to_owned(),
                window_secs: 604_800,
                used_percent: 41.0,
                resets_at: now + 600,
                observed_at: now,
                host: "sky".to_owned(),
                bucket: None,
            },
        )?;
        let routes = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let mut routes = std::collections::BTreeMap::new();
            routes.insert(QUOTA_SCOPE_ID, quota.commit.collection());
            for scope in [
                MESSAGE_SCOPE_ID,
                MAIL_SCOPE_ID,
                TEAMS_SCOPE_ID,
                DISCORD_SCOPE_ID,
                GOALS_SCOPE_ID,
                RELATIONS_SCOPE_ID,
                HABIT_SCOPE_ID,
                MEMORY_SCOPE_ID,
                KNOWLEDGE_SCOPE_ID,
                crate::schemas::orient::RECEIPTS_SCOPE_ID,
                crate::schemas::swarm_health::DEFAULT_SCOPE_ID,
                crate::schemas::spawn::DEFAULT_SCOPE_ID,
            ] {
                let root =
                    storage.open_collection_write_as(writer.store(), scope, &node, runtime)?;
                routes.insert(scope, root.handle());
                if scope == KNOWLEDGE_SCOPE_ID {
                    let (page, _) =
                        knowledge_model::revision_record(knowledge_model::RevisionDraft {
                            title: "Wildflowers".into(),
                            content: "Willowherb grows beside the railway.".into(),
                            tags: Default::default(),
                            predecessors: Default::default(),
                            author: *ufoid(),
                            authored_at: mention_moment(1.0),
                        })?;
                    writer.commit(root, page)?;
                }
                if scope == MEMORY_SCOPE_ID {
                    let (chunk, _) = crate::memory::chunk_fragment(crate::memory::ChunkDraft {
                        content: crate::memory::ChunkDraftContent::Text(
                            "Willowherb in bloom".into(),
                        ),
                        start_at: mention_moment(1.0),
                        end_at: mention_moment(2.0),
                        tags: Default::default(),
                        references: Default::default(),
                        about_exec_result: None,
                        about_archive_message: None,
                        observed_at: Default::default(),
                        aliases: Default::default(),
                        corrects: None,
                    })?;
                    // Leave the new memory unindexed. The borrowed wake must attach it itself.
                    writer.commit(root, chunk)?;
                }
            }
            Ok(routes)
        })?;
        let orient = Orient::with_storage(storage.with_collections(routes.into_iter().collect()));
        let mut report = String::new();
        let mut capture = |part| {
            if let crate::out::Part::Text { text } = part {
                report.push_str(&text);
            }
            Ok(())
        };
        orient.show_unpresented(
            None,
            &ShowOptions {
                evaluate_habits: false,
                ..Default::default()
            },
            &mut Out::new(&mut capture),
        )?;
        assert!(report.contains("41% used"), "{report}");
        for pairs in [true, false] {
            let mut text = String::new();
            let mut capture = |part| {
                if let crate::out::Part::Text { text: line } = part {
                    text.push_str(&line);
                }
                Ok(())
            };
            let mut out = Out::new(&mut capture);
            if pairs {
                let diagnostics = orient.wake_pairs(
                    &WakePairsOptions {
                        about: Some("willowherb".into()),
                        ..Default::default()
                    },
                    &mut out,
                )?;
                assert!(
                    !diagnostics
                        .iter()
                        .any(|note| note.contains("source commits pending")),
                    "{diagnostics:?}"
                );
            } else {
                orient.wake_unpresented(None, &WakeOptions::default(), &mut out)?;
            }
            if pairs {
                assert!(
                    text.contains("Willowherb grows beside the railway."),
                    "{text}"
                );
            }
            assert!(text.contains("Willowherb in bloom"), "{text}");
        }
        Ok(())
    }

    #[test]
    fn presentation_after_switch_obeys_the_route_and_signs_as_the_active_node() -> Result<()> {
        use crate::storage::{Author, KeyedWriteRefused};
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let fixture = TestPile::new();
        let key = fixture.dir.join("self.key");
        signing_key_file::init(&key)?;
        let storage = Storage::new(fixture.path.clone(), Some(key.clone()));
        let root = || {
            storage.with_authored(|writer, _| {
                let node = writer.key();
                Ok(ReceiptSource::register(writer.store(), node)?
                    .source
                    .handle())
            })
        };
        let old = root()?;
        let mut claim = PresentationClaim {
            messages_only: false,
            observer: id(77),
            collection: old,
            events: vec![id(78)],
            habits: Vec::new(),
        };
        Orient::with_storage(storage.clone()).present(&claim)?;
        let retired = key.with_file_name(signing_key_file::switch::RETIRED_NAME);
        fs::rename(&key, &retired)?;
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        claim.events = vec![id(79)];
        let historic = storage.clone().with_collections(
            [(crate::schemas::orient::RECEIPTS_SCOPE_ID, old)]
                .into_iter()
                .collect(),
        );
        let err = Orient::with_storage(historic).present(&claim).unwrap_err();
        assert!(err.downcast_ref::<KeyedWriteRefused>().is_some(), "{err:#}");
        let orient = Orient::with_storage(storage.clone());
        let err = orient.present(&claim).unwrap_err();
        assert!(
            err.downcast_ref::<ReceiptRouteWithdrawn>().is_some(),
            "{err:#}"
        );
        fs::rename(retired, fixture.dir.join("offline.key"))?;
        claim.collection = root()?;
        assert_ne!(old, claim.collection);
        orient.present(&claim)?;
        storage.with_authored(|writer, _| {
            let node = writer.key();
            let receipts = ReceiptSource::register(writer.store(), node)?;
            let snapshot = writer.store().snapshot()?;
            let commits = snapshot.keyed_commits(claim.collection)?;
            assert_eq!(commits.len(), 1);
            assert_eq!(writer.author(), Author::Keyed(commits[0].public_key()));
            assert_eq!(
                receipts.observe(&snapshot)?.presented_events(),
                BTreeSet::from([id(79)])
            );
            Ok(())
        })
    }

    #[test]
    fn a_fresh_one_shot_sees_its_receipts_through_the_stored_projection() {
        test_block_on(async {
            let fixture = TestPile::new();
            let reader = SigningKey::from_bytes(&[73; 32]);
            let mut pile = open_store_as(&fixture.path, reader.verifying_key()).unwrap();
            let sources = OrientSources::open(
                &test_storage(),
                &mut pile,
                &NodeKey::Legacy(reader.clone()),
                false,
            )
            .await
            .unwrap();
            let persona = id(77);
            let event = id(78);
            let news = News::Report {
                messages_only: false,
                recipient: persona,
                text: "News: one delivery\n".to_owned(),
                stream: "News: one delivery\n".to_owned(),
                events: vec![event],
            };
            let mut output = Vec::new();
            apply_news_to_writer(&mut pile, &reader, persona, false, &news, "", &mut output)
                .unwrap();
            assert_eq!(output, b"News: one delivery\n");

            // A fresh one-shot sees the same signer-owned receipt descriptors,
            // and the receipt through their projection, which its writer
            // ensured. Observing itself publishes nothing.
            let restarted = OrientSources::open(
                &test_storage(),
                &mut pile,
                &NodeKey::Legacy(reader.clone()),
                false,
            )
            .await
            .unwrap();
            assert_eq!(restarted.presentations.source, sources.presentations.source);
            assert_eq!(restarted.presentations.rank9, sources.presentations.rank9);
            let before = pile.snapshot().unwrap();
            let records: Vec<_> = before.records().unwrap().map(Result::unwrap).collect();
            let observed = observe_current_sources(&mut pile, &restarted).unwrap();
            let mut attention = AttentionView::default();
            attention.insert(test_message_event(event));
            assert!(attention
                .pending(observed.facts.presentations.view(), persona)
                .is_empty());
            assert_eq!(
                pile.snapshot()
                    .unwrap()
                    .records()
                    .unwrap()
                    .map(Result::unwrap)
                    .collect::<Vec<_>>(),
                records,
                "observation publishes nothing",
            );
            restarted
                .presentations
                .maintain(&mut pile, &reader)
                .await
                .unwrap();
            let projected = observe_current_sources(&mut pile, &restarted).unwrap();
            assert!(attention
                .pending(projected.facts.presentations.view(), persona)
                .is_empty());

            // Routing aliases do not split one zooid's receipt authority.
            save_test_presentations(&mut pile, &reader, [id(80)]).unwrap();
            let aliases =
                ReceiptSource::register(&mut pile, &NodeKey::Legacy(reader.clone())).unwrap();
            assert_eq!(aliases.source, restarted.presentations.source);
            assert_eq!(aliases.rank9, restarted.presentations.rank9);
            aliases.maintain(&mut pile, &reader).await.unwrap();
            let refreshed = observe_current_sources(&mut pile, &restarted).unwrap();
            assert_eq!(
                refreshed.facts.presentations.presented_events(),
                BTreeSet::from([event, id(80)]),
            );
            pile.close().unwrap();
        });
    }

    #[test]
    fn persona_wake_ignores_unrelated_historical_receipt_projection_lag() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let persona = id(86);
            let prior_event = id(87);
            let (person, _, _) = relations::person_fragment(
                persona,
                relations::ProfileInput {
                    label: "wake-reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, person)
                .unwrap();
            let (goal, goal_id) = goals::goal_fragment(
                "a resident goal for this wake",
                vec!["wake-reader".to_owned()],
                None,
                clock::point_now().unwrap(),
            )
            .unwrap();
            pile.commit(sources.goals.source, &fixture.signer, goal)
                .unwrap();
            pile.commit(
                sources.presentations.source,
                &fixture.signer,
                unscoped_receipt_fragment([prior_event], clock::point_now().unwrap()),
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            // An unrelated historical receipt record arrives without its
            // archive. Its absence cannot hide the existing projection.
            let cold = unscoped_receipt_fragment([id(89)], clock::point_now().unwrap());
            let cold = IntoBlob::<SimpleArchive>::to_blob(cold.facts().clone());
            let arriving = CollectionCommit::sign(
                &fixture.signer,
                sources.presentations.source.handle(),
                inlineencodings::Handle::<SimpleArchive>::to_hash(cold.get_handle()),
                empty_metadata_handle(),
            );
            pile.insert(CollectionRecord::Commit(arriving)).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let before = sources
                .presentations
                .observe(&pile.snapshot().unwrap())
                .unwrap();
            assert_eq!(before.presented_events(), BTreeSet::from([prior_event]),);
            assert!(!before.contains(id(89)));
            assert!(!pile
                .snapshot()
                .unwrap()
                .contains_blob(cold.get_handle())
                .unwrap());

            let mut report = String::new();
            cmd_wake(
                &test_storage(),
                &mut pile,
                &fixture.node(),
                Some("wake-reader"),
                &WakeOptions {
                    chars: 0,
                    ..Default::default()
                },
                true,
                &mut Out::new(&mut |part| {
                    let crate::out::Part::Text { text } = part else {
                        bail!("expected wake text")
                    };
                    report.push_str(&text);
                    Ok(())
                }),
            )
            .await
            .unwrap();
            assert!(report.contains("Beliefs (cover):"));
            assert!(report.contains("a resident goal for this wake"));

            // The accepted overview still publishes its shown goal receipt,
            // and making it visible does not depend on the historical gap:
            // all ordinary receipt readers accept the resident set. Upkeep
            // attaches what is resident and fetches nothing, so the gap stays
            // residual, no WANT is recorded, and the network host is never
            // started.
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let snapshot = pile.snapshot().unwrap();
            let after = sources.presentations.observe(&snapshot).unwrap();
            assert_eq!(
                after.presented_events(),
                BTreeSet::from([prior_event, goal_id]),
            );
            assert!(observe_current_sources(&mut pile, &sources)
                .unwrap()
                .facts
                .presentations
                .contains(goal_id));
            assert!(!snapshot.contains_blob(cold.get_handle()).unwrap());
            assert!(snapshot.wants().unwrap().next().is_none());
            assert!(pile.health().started_at.is_none());
            pile.close().unwrap();
        });
    }

    #[test]
    fn compact_receipt_targets_do_not_need_original_payloads_or_metadata() {
        test_block_on(async {
            let fixture = TestPile::new();
            let copy = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let mut omitted = BTreeSet::new();
            for event in [id(82), id(83)] {
                let commit = pile
                    .commit(
                        sources.presentations.source,
                        &fixture.signer,
                        unscoped_receipt_fragment([event], clock::point_now().unwrap()),
                    )
                    .unwrap();
                omitted.insert(commit.data().raw);
                omitted.insert(commit.metadata().raw);
            }
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let before = pile.snapshot().unwrap();
            let mut copied = open_store_as(&copy.path, fixture.signer.verifying_key()).unwrap();
            for info in before.blobs() {
                let info = info.unwrap();
                if !omitted.contains(&info.handle.raw) {
                    let blob: Blob<blobencodings::UnknownBlob> =
                        BlobStoreGet::get(&before, info.handle).unwrap();
                    copied.put::<blobencodings::UnknownBlob, _>(blob).unwrap();
                }
            }
            for record in before.records().unwrap() {
                copied.insert(record.unwrap()).unwrap();
            }
            let snapshot = copied.snapshot().unwrap();
            for handle in omitted {
                assert!(!snapshot
                    .contains_blob(
                        Inline::<inlineencodings::Handle<blobencodings::UnknownBlob>>::new(handle)
                    )
                    .unwrap());
            }
            let records: Vec<_> = snapshot.records().unwrap().map(Result::unwrap).collect();
            let observation = observe_current_sources(&mut copied, &sources).unwrap();
            let observed = &observation.facts.presentations;
            assert_eq!(
                observed.presented_events(),
                BTreeSet::from([id(82), id(83)])
            );
            assert!(observation.snapshot.wants().unwrap().next().is_none());
            assert_eq!(
                observation
                    .snapshot
                    .records()
                    .unwrap()
                    .map(Result::unwrap)
                    .collect::<Vec<_>>(),
                records,
                "warm target reads do not reconstruct historical source records",
            );
            copied.close().unwrap();
            pile.close().unwrap();
        });
    }

    #[test]
    fn receipt_write_denial_is_not_pending_availability() {
        let fixture = TestPile::new();
        let stranger = SigningKey::from_bytes(&[73; 32]);
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let source = ReceiptSource::register(&mut pile, &fixture.node())
            .unwrap()
            .source;
        let snapshot = pile.snapshot().unwrap();
        let error =
            require_presentation_write(&mut pile, source, &NodeKey::Legacy(stranger)).unwrap_err();
        assert!(format!("{error:#}").contains("requires WRITE"));
        assert!(!is_preparation_pending(&error));
        assert!(snapshot.records().unwrap().next().is_none());
        pile.close().unwrap();
    }

    #[test]
    fn cold_receipts_do_not_fetch_history_while_persona_is_pending() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let source = ReceiptSource::register(&mut pile, &fixture.node())
            .unwrap()
            .source;
        let fragment = unscoped_receipt_fragment([id(85)], clock::point_now().unwrap());
        let blob = IntoBlob::<SimpleArchive>::to_blob(fragment.facts().clone());
        let commit = CollectionCommit::sign(
            &fixture.signer,
            source.handle(),
            inlineencodings::Handle::<SimpleArchive>::to_hash(blob.get_handle()),
            empty_metadata_handle(),
        );
        pile.insert(CollectionRecord::Commit(commit)).unwrap();
        let options = WaitOptions {
            timeout: Some(Duration::from_millis(25)),
            poll_interval: Duration::from_secs(1),
            form: NewsForm::Report,
            evaluate_habits: true,
            habit_root: None,
        };
        let mut text = String::new();
        let mut emit = |part| {
            let crate::out::Part::Text { text: part } = part else {
                bail!("expected text")
            };
            text.push_str(&part);
            Ok(())
        };
        let started = Instant::now();
        runtime().unwrap().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                cmd_wait(
                    &test_storage(),
                    &mut pile,
                    &fixture.node(),
                    &habits::ConditionPlace::ambient(&fixture.path),
                    Some("waiting-reader"),
                    &options,
                    Duration::from_secs(180),
                    None,
                    &mut Out::new(&mut emit),
                ),
            )
            .await
            .expect("pending persona selection must honor its timeout without fetching history")
            .unwrap();
        });
        assert!(started.elapsed() >= options.timeout.unwrap());
        assert!(text.contains("No fully readable attention view"));
        let snapshot = pile.snapshot().unwrap();
        assert!(!snapshot.contains_blob(blob.get_handle()).unwrap());
        assert!(snapshot.wants().unwrap().next().is_none());
        assert_eq!(
            snapshot
                .records()
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>(),
            vec![CollectionRecord::Commit(commit)],
        );
        pile.close().unwrap();
    }

    /// The error a nested selection returns when its control interrupts the
    /// fetch of an attached descriptor: produced by the real acquiring reader,
    /// not assembled from its parts.
    pub(super) fn interrupted_descriptor_fetch(
        interruption: triblespace::core::repo::async_store::AcquiringReadInterrupted,
    ) -> anyhow::Error {
        use triblespace::core::repo::async_store::{
            AcquiringReadControl, AcquiringReadInterrupted,
        };
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let receipts = ReceiptSource::register(&mut pile, &fixture.node()).unwrap();
        let control = match interruption {
            AcquiringReadInterrupted::Cancelled => {
                let control = AcquiringReadControl::new(None);
                control.cancel();
                control
            }
            AcquiringReadInterrupted::DeadlineExceeded => {
                AcquiringReadControl::new(Some(Instant::now()))
            }
        };
        let reader = crate::storage::AcquiringReader::new(
            pile.snapshot().unwrap(),
            std::sync::Arc::new(crate::storage::runtime().unwrap()),
        )
        .with_control(control);
        let error = reader
            .attached_acquiring(receipts.rank9)
            .err()
            .expect("an interrupted descriptor fetch fails the selection");
        drop(reader);
        pile.close().unwrap();
        // The selection task propagates this with `?`, adding no context.
        anyhow::Error::from(error)
    }

    #[test]
    fn nested_descriptor_cancellation_is_recognised_by_type() {
        use triblespace::core::repo::async_store::AcquiringReadInterrupted;
        let nested = || interrupted_descriptor_fetch(AcquiringReadInterrupted::Cancelled);
        let error = nested();
        assert!(
            format!("{error:#}").starts_with("resolve collection: load collection descriptor "),
            "{error:#}"
        );
        assert!(next::is_cancelled(&error));
        // The selection we cancelled ending in its own cancellation settles it.
        assert!(finish_wait_selection(Ok(()), Err(nested())).is_ok());
        let error = finish_wait_selection::<()>(
            Err(AcquiringReadInterrupted::Cancelled.into()),
            Err(nested()),
        )
        .unwrap_err();
        assert_eq!(
            next::completion(Err(error), false).unwrap(),
            next::NextCompletion::CancelledBeforeReport,
        );
    }

    #[test]
    fn nested_descriptor_deadline_stays_a_failure() {
        use triblespace::core::repo::async_store::AcquiringReadInterrupted;
        let nested = || interrupted_descriptor_fetch(AcquiringReadInterrupted::DeadlineExceeded);
        assert!(!next::is_cancelled(&nested()));
        for result in [Ok(()), Err(AcquiringReadInterrupted::Cancelled.into())] {
            let error = finish_wait_selection::<()>(result, Err(nested())).unwrap_err();
            assert!(!next::is_cancelled(&error), "{error:#}");
            assert!(
                format!("{error:#}").contains("deadline exceeded"),
                "{error:#}"
            );
            assert!(
                !matches!(
                    next::completion(Err(error), false),
                    Ok(next::NextCompletion::CancelledBeforeReport)
                ),
                "a nested deadline must not become CancelledBeforeReport"
            );
        }
        // A Resolution's cause is diagnosis: alone it is no timeout either,
        // though the deadline stays reachable through the chain.
        assert!(!next::is_deadline(&nested()));
        assert!(nested().chain().any(|cause| matches!(
            cause.downcast_ref::<AcquiringReadInterrupted>(),
            Some(AcquiringReadInterrupted::DeadlineExceeded)
        )));
        assert!(!next::is_deadline(
            &finish_wait_selection::<()>(Ok(()), Err(nested())).unwrap_err()
        ));
    }

    #[test]
    fn nested_descriptor_cancellation_inside_another_failure_is_refused() {
        use triblespace::core::repo::async_store::AcquiringReadInterrupted;
        let nested = || interrupted_descriptor_fetch(AcquiringReadInterrupted::Cancelled);
        assert!(!next::is_cancelled(
            &nested().context("closing storage also failed")
        ));
        let error = finish_wait_selection::<()>(
            Err(AcquiringReadInterrupted::Cancelled.into()),
            Err(nested().context("closing storage also failed")),
        )
        .unwrap_err();
        assert!(!next::is_cancelled(&error), "{error:#}");
        let text = format!("{error:#}");
        assert!(text.contains("closing storage also failed"), "{text}");
        assert!(next::completion(Err(error), false).is_err());
        // An operation failure beside the expected settlement is still reported.
        let error = finish_wait_selection::<()>(Err(anyhow!("operation failed")), Err(nested()))
            .unwrap_err();
        assert!(!next::is_cancelled(&error));
        assert!(format!("{error:#}").contains("operation failed"));
    }

    #[test]
    fn nested_cover_view_cancellation_is_recognised_by_type() {
        use crate::storage::FactView;
        use triblespace::core::repo::async_store::{
            AcquiringReadControl, AcquiringReadInterrupted,
        };

        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let receipts = ReceiptSource::register(&mut pile, &fixture.node()).unwrap();
        let status = goals::status_register_for_source(&mut pile, receipts.source).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let rt = std::sync::Arc::new(crate::storage::runtime().unwrap());

        for interruption in [
            AcquiringReadInterrupted::Cancelled,
            AcquiringReadInterrupted::DeadlineExceeded,
        ] {
            let expected_cancelled = matches!(interruption, AcquiringReadInterrupted::Cancelled);
            let deadline = Instant::now() + Duration::from_millis(50);
            let control = match interruption {
                AcquiringReadInterrupted::Cancelled => AcquiringReadControl::new(None),
                AcquiringReadInterrupted::DeadlineExceeded => {
                    AcquiringReadControl::new(Some(deadline))
                }
            };
            let reader = crate::storage::AcquiringReader::new(snapshot.clone(), rt.clone())
                .with_control(control.clone());
            let attached_rank9 = reader.attached_acquiring(receipts.rank9).unwrap();
            let attached_status = reader.attached_acquiring(status).unwrap();

            match interruption {
                AcquiringReadInterrupted::Cancelled => control.cancel(),
                AcquiringReadInterrupted::DeadlineExceeded => {
                    while Instant::now() <= deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }

            // Availability reads the Rank9 root before opening its raw child.
            let error = Rank9AcceleratedSuccinctArchiveBlob::missing_representation_dependencies(
                triblespace::core::collection::CollectionData::new([7; 32]),
                &reader,
            )
            .unwrap_err();
            let error = anyhow::Error::from(error);
            assert_eq!(next::is_cancelled(&error), expected_cancelled, "{error:#}");
            let outcome = finish_wait_selection::<()>(
                Err(AcquiringReadInterrupted::DeadlineExceeded.into()),
                Err(error),
            )
            .unwrap_err();
            assert_eq!(
                next::is_deadline(&outcome),
                expected_cancelled,
                "{outcome:#}"
            );

            let err_acquiring = crate::storage::acquire_attached_facts_read(&attached_rank9)
                .err()
                .expect("interrupted Rank9 acquiring read must fail");
            assert_eq!(
                next::is_cancelled(&err_acquiring),
                expected_cancelled,
                "acquire_attached_facts_read ({interruption:?}): {err_acquiring:#}"
            );
            assert!(
                !next::is_cancelled(&err_acquiring.context("closing storage also failed")),
                "wrapped context must never normalize to cancellation"
            );

            let err_facts = attached_rank9
                .facts()
                .err()
                .expect("interrupted attached facts() read must fail");
            assert_eq!(
                next::is_cancelled(&err_facts),
                expected_cancelled,
                "attached.facts() ({interruption:?}): {err_facts:#}"
            );

            let err_status: anyhow::Error = attached_status
                .view::<LwwIndex>()
                .err()
                .expect("interrupted status LwwIndex view must fail")
                .into();
            assert_eq!(
                next::is_cancelled(&err_status),
                expected_cancelled,
                "status_collection.view::<LwwIndex>() ({interruption:?}): {err_status:#}"
            );
            if expected_cancelled {
                assert!(finish_wait_selection(Ok(()), Err(err_status)).is_ok());
            } else {
                assert!(finish_wait_selection(Ok(()), Err(err_status)).is_err());
            }
        }
        pile.close().unwrap();
    }

    #[test]
    fn resolution_without_a_descriptor_fetch_is_not_cancellation() {
        use triblespace::core::repo::async_store::AcquiringReadInterrupted;
        let structural = CollectionRealizationError::resolution("conflicting equations");
        assert!(std::error::Error::source(&structural).is_none());
        assert!(!next::is_cancelled(&structural.into()));
        // Only the exact descriptor-fetch chain counts, not any cancellation
        // somewhere beneath a Resolution.
        let direct = CollectionRealizationError::resolution_from(
            "some other step",
            AcquiringReadInterrupted::Cancelled,
        );
        assert!(!next::is_cancelled(&direct.into()));
        assert!(finish_wait_selection(
            Ok(()),
            Err(CollectionRealizationError::resolution("conflicting equations").into()),
        )
        .is_err());
    }

    /// Core's passive attached read builds this when the store reported the
    /// descriptor resident and its get then missed. Core's
    /// a_descriptor_reported_resident_whose_get_fails_stays_a_fault drives
    /// that with a real reader; this side cannot construct core's ReadFailure,
    /// so the get error here is the MissingBlob itself.
    fn resident_descriptor_get_failure(
        collection: triblespace::core::collection::CollectionHandle,
    ) -> anyhow::Error {
        CollectionRealizationError::resolution_from(
            format!(
                "load collection descriptor {}",
                hex::encode_upper(collection.raw)
            ),
            triblespace::core::collection::CollectionDescriptorError::Get {
                collection,
                source: MissingBlob {
                    handle: Inline::new(collection.raw),
                },
            },
        )
        .into()
    }

    #[test]
    fn a_descriptor_reported_resident_whose_get_fails_is_no_pending_read() {
        let collection = Inline::new([0x5A; 32]);
        let fault = || resident_descriptor_get_failure(collection);
        for error in [
            fault(),
            finish_wait_selection::<()>(Ok(()), Err(fault())).unwrap_err(),
        ] {
            assert!(!is_preparation_pending(&error), "{error:#}");
            assert!(pending_blob(&error).is_none(), "{error:#}");
            assert!(!is_payload_pending(&error), "{error:#}");
            let cause: &(dyn std::error::Error + 'static) = error.as_ref();
            assert!(!triblespace::core::repo::is_missing_blob(cause));
            // The real cause is still there for diagnostics.
            assert!(error.chain().any(|cause| {
                cause
                    .downcast_ref::<MissingBlob>()
                    .is_some_and(|missing| missing.handle.raw == collection.raw)
            }));
        }
    }

    #[test]
    fn an_absent_dependency_is_still_a_pending_read() {
        let raw = [0x6B; 32];
        for error in [
            anyhow::Error::from(CollectionRealizationError::MissingDependency {
                member: Inline::new(raw),
            }),
            anyhow::Error::from(MissingBlob {
                handle: Inline::new(raw),
            })
            .context("read selected payload"),
        ] {
            assert!(is_preparation_pending(&error), "{error:#}");
            assert_eq!(
                pending_blob(&error).map(|missing| missing.handle.raw),
                Some(raw)
            );
        }
    }

    #[test]
    fn receipt_refresh_is_scoped_to_target_progress() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let receipt = unscoped_receipt_fragment([id(87)], clock::point_now().unwrap());
            let bytes = IntoBlob::<SimpleArchive>::to_blob(receipt.facts().clone());
            let commit = CollectionCommit::sign(
                &fixture.signer,
                sources.presentations.source.handle(),
                inlineencodings::Handle::<SimpleArchive>::to_hash(bytes.get_handle()),
                empty_metadata_handle(),
            );
            pile.insert(CollectionRecord::Commit(commit)).unwrap();
            let cold = pile.snapshot().unwrap();
            assert!(!cold.contains_blob(bytes.get_handle()).unwrap());
            // A new receipt commit is a new node of the receipts' parent, so
            // the receipt read moves, even before the commit's bytes arrive;
            // until they do, it is residual and presents nothing.
            assert!(!observation.is_current(&cold));
            assert!(!observation.facts.presentations.is_current(&cold));
            let observation = observe_snapshot(cold, &sources).unwrap();
            assert!(!observation.facts.presentations.contains(id(87)));
            assert!(observation.snapshot.wants().unwrap().next().is_none());

            let unrelated = pile
                .collection(
                    "unrelated-refresh-fixture",
                    crate::collection_names::private_policy(fixture.signer.verifying_key()),
                )
                .unwrap();
            pile.commit(
                unrelated,
                &fixture.signer,
                entity! { metadata::name: "elsewhere" },
            )
            .unwrap();
            assert!(
                observation.is_current(&pile.snapshot().unwrap()),
                "unrelated records do not invalidate the selected attention inputs"
            );

            // Arrival can invalidate the observation, but raw bytes alone
            // do not supply stored membership; explicit upkeep does.
            pile.put::<SimpleArchive, _>(bytes).unwrap();
            let arrived = pile.snapshot().unwrap();
            assert!(!observation.facts.presentations.is_current(&arrived));
            assert!(!observe_snapshot(arrived, &sources)
                .unwrap()
                .facts
                .presentations
                .contains(id(87)));
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let advanced = pile.snapshot().unwrap();
            assert!(!observation.is_current(&advanced));
            assert!(!observation.facts.presentations.is_current(&advanced));
            for fact in [
                &observation.facts.messages,
                &observation.facts.mail,
                &observation.facts.teams,
                &observation.facts.goals,
                &observation.facts.relations,
                observation.facts.habits.as_ref().unwrap(),
            ] {
                assert!(fact.is_current(&advanced));
            }
            let refreshed = observe_snapshot(advanced, &sources).unwrap();
            assert!(refreshed.facts.presentations.contains(id(87)));
            assert!(observation.facts.presentations.is_empty());
            assert!(refreshed.snapshot.wants().unwrap().next().is_none());
            assert!(pile.health().started_at.is_none());
            pile.close().unwrap();
        });
    }

    #[test]
    fn foreground_raw_arrival_stays_pending_until_stored_map_reobservation() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let cold_tag = id(122);
            let later_tag = id(123);
            let cold = entity! { metadata::tag: &cold_tag };
            let bytes = IntoBlob::<SimpleArchive>::to_blob(cold.facts().clone());
            let handle = bytes.get_handle();
            pile.insert(CollectionRecord::Commit(CollectionCommit::sign(
                &fixture.signer,
                sources.messages.source.handle(),
                inlineencodings::Handle::<SimpleArchive>::to_hash(handle),
                empty_metadata_handle(),
            )))
            .unwrap();
            let watermark = pile.snapshot().unwrap();
            assert!(!watermark.contains_blob(handle).unwrap());
            // Arrival and another foundation follow the frozen boundary. Exact
            // Leech lookup can supply the former; the latter must stay absent
            // from this observation even though it is now locally available.
            pile.put::<SimpleArchive, _>(bytes).unwrap();
            pile.commit(
                sources.messages.source,
                &fixture.signer,
                entity! { metadata::tag: &later_tag },
            )
            .unwrap();
            let observation = observe_snapshot_acquiring(watermark.clone(), &sources, false)
                .await
                .unwrap();
            assert!(!exists!(pattern!(observation.facts.messages.view(), [
                { metadata::tag: &cold_tag }
            ])));
            assert!(!exists!(pattern!(observation.facts.messages.view(), [
                { metadata::tag: &later_tag }
            ])));
            assert!(observation.snapshot.changes_since(&watermark).is_empty());
            assert!(!observation.snapshot.contains_blob(handle).unwrap());
            assert!(!observation.is_current(&pile.snapshot().unwrap()));
            assert!(
                !observation.notes.is_empty(),
                "pending support must be named"
            );
            sources
                .messages
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let ready = observe_snapshot_acquiring(pile.snapshot().unwrap(), &sources, false)
                .await
                .unwrap();
            assert!(exists!(pattern!(ready.facts.messages.view(), [
                { metadata::tag: &cold_tag }
            ])));
            assert!(exists!(pattern!(ready.facts.messages.view(), [
                { metadata::tag: &later_tag }
            ])));
            assert!(pile.health().started_at.is_none());
            pile.close().unwrap();
        });
    }

    #[test]
    fn a_closed_owner_raw_foundation_remains_an_explicit_pending_gap() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let cold = entity! { metadata::tag: &id(124) };
            let bytes = IntoBlob::<SimpleArchive>::to_blob(cold.facts().clone());
            let handle = bytes.get_handle();
            pile.insert(CollectionRecord::Commit(CollectionCommit::sign(
                &fixture.signer,
                sources.messages.source.handle(),
                inlineencodings::Handle::<SimpleArchive>::to_hash(handle),
                empty_metadata_handle(),
            )))
            .unwrap();
            let watermark = pile.snapshot().unwrap();
            pile.close().unwrap();
            // No fallback owner or index construction is needed to report the
            // known gap. Empty visible facts are not a complete observation.
            let observation = observe_snapshot_acquiring(watermark.clone(), &sources, false)
                .await
                .unwrap();
            assert!(!observation.notes.is_empty());
            assert!(!exists!(pattern!(observation.facts.messages.view(), [
                { metadata::tag: &id(124) }
            ])));
            assert!(!watermark.contains_blob(handle).unwrap());
        });
    }

    #[test]
    fn wait_selection_shares_cancellation_but_not_the_outer_timer() {
        use triblespace::core::repo::async_store::AcquiringReadControl;
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            let snapshot = pile.snapshot().unwrap();
            // The timer is ready, but the owner has not polled it yet. A
            // descriptor fetch finishing first must still settle cleanly.
            let parent = AcquiringReadControl::new(Some(Instant::now()));
            let selected =
                WaitSelection::start(snapshot.clone(), &sources, None, Some(parent.clone()));
            let result = selected.task.await.unwrap().map(|_| ());
            finish_wait_selection(Ok(()), result).unwrap();
            assert!(next::is_deadline(&parent.check().unwrap_err().into()));

            parent.cancel();
            let selected = WaitSelection::start(snapshot, &sources, None, Some(parent));
            let error = selected.task.await.unwrap().err().expect("cancelled read");
            assert!(next::is_cancelled(&error), "{error:#}");
            pile.close().unwrap();
        });
    }

    #[test]
    fn wait_selection_reuses_unchanged_targets_when_one_collection_changes() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();

            // 1. Initial observation attaches all 9 targets (6 core + habits + receipts + goals_status).
            let snap1 = pile.snapshot().unwrap();
            let obs1 = WaitSelection::start(snap1, &sources, None, None)
                .task
                .await
                .unwrap()
                .unwrap();
            let initial = sources
                .refreshed_targets
                .load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(initial, 9);

            // 2. Committing one Message refreshes ONLY messages (+1), reusing all 8 other targets.
            let msg_marker = *genid();
            let msg_fragment = entity! {
                metadata::tag: &msg_marker,
            };
            pile.commit(sources.messages.source, &fixture.signer, msg_fragment)
                .unwrap();
            sources
                .messages
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let snap2 = pile.snapshot().unwrap();
            let obs2 = WaitSelection::start(snap2, &sources, Some(&obs1), None)
                .task
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sources
                    .refreshed_targets
                    .load(std::sync::atomic::Ordering::Relaxed),
                initial + 1
            );
            assert!(exists!(pattern!(obs2.facts.messages.view(), [
                { metadata::tag: &msg_marker }
            ])));

            // 3. Committing one Presented receipt refreshes ONLY presentations (+1).
            let receipt_event = *genid();
            let receipt = entity! {
                metadata::tag: &crate::schemas::orient::KIND_PRESENTED,
                presentation::event: receipt_event,
            };
            pile.commit(sources.presentations.source, &fixture.signer, receipt)
                .unwrap();
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let snap3 = pile.snapshot().unwrap();
            let obs3 = WaitSelection::start(snap3, &sources, Some(&obs2), None)
                .task
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sources
                    .refreshed_targets
                    .load(std::sync::atomic::Ordering::Relaxed),
                initial + 2
            );
            assert!(obs3.facts.presentations.contains(receipt_event));
            pile.close().unwrap();
        });
    }

    #[test]
    fn single_collection_wait_selection_deduplicates_shared_rank9_and_accepts_health_seed() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let mut sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            // Point every Rank9 role and receipts at one unified collection (D_private shape).
            let shared = sources.messages;
            sources.mail = OrientSource { label: "Mail", ..shared };
            sources.teams = OrientSource { label: "Teams", ..shared };
            sources.discord = OrientSource { label: "Discord", ..shared };
            sources.goals = OrientSource { label: "Goals", ..shared };
            sources.relations = OrientSource { label: "Relations", ..shared };
            sources.habits = Some(OrientSource { label: "Habits", ..shared });
            sources.presentations = ReceiptSource {
                source: shared.source,
                succinct: shared.succinct,
                rank9: shared.rank9,
            };
            sources.goals_status =
                goals::status_register_for_source(&mut pile, shared.source).unwrap();

            // 1. Unseeded initial observation attaches the shared Rank9 ONCE + Goals status LWW ONCE (= 2, not 9).
            let snap1 = pile.snapshot().unwrap();
            let obs1 = WaitSelection::start(snap1.clone(), &sources, None, None)
                .task
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sources
                    .refreshed_targets
                    .load(std::sync::atomic::Ordering::Relaxed),
                2
            );

            // 2. Seeded with a reusable Rank9 fact (e.g. from HealthSources on the same snapshot),
            // WaitSelection attaches ZERO Rank9 targets and only Goals status LWW (+1 -> 3).
            let obs_seeded = WaitSelection::start_seeded(
                snap1,
                &sources,
                None,
                None,
                Some((shared.rank9.handle(), obs1.facts.messages.clone())),
            )
            .task
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                sources
                    .refreshed_targets
                    .load(std::sync::atomic::Ordering::Relaxed),
                3
            );

            // 3. One commit into the shared collection + maintenance refreshes Rank9 ONCE + LWW ONCE (+2 -> 5),
            // and is visible through both messages and presentations without stale reuse.
            let receipt_event = *genid();
            let receipt = entity! {
                metadata::tag: &crate::schemas::orient::KIND_PRESENTED,
                presentation::event: receipt_event,
            };
            pile.commit(shared.source, &fixture.signer, receipt).unwrap();
            shared.maintain(&mut pile, &fixture.signer).await.unwrap();
            let snap2 = pile.snapshot().unwrap();
            let obs2 = WaitSelection::start(snap2, &sources, Some(&obs_seeded), None)
                .task
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sources
                    .refreshed_targets
                    .load(std::sync::atomic::Ordering::Relaxed),
                5
            );
            assert!(obs2.facts.presentations.contains(receipt_event));
            pile.close().unwrap();
        });
    }

    #[test]
    fn acquired_preparation_descriptor_is_used_by_the_same_retry() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            // A preparation boundary can predate the descriptor's arrival.
            // Register the real sources afterward; no network mock is needed
            // because exact acquisition also handles newly resident bytes.
            let watermark = pile.snapshot().unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            // This older application time was still cooling. Once preparation
            // can select a fresh prefix, it must evaluate at a fresh time too.
            let earlier = clock::now().unwrap() - hifitime::Duration::from_seconds(7200.0);
            let (habit, habit_id) =
                habits::habit_fragment("preparation-clock", "every 1h", "due now", None, &[], &[])
                    .unwrap();
            let (done, _) =
                habits::completion_fragment(habit_id, clock::point(earlier).unwrap()).unwrap();
            let habit_source = sources.habits.as_ref().unwrap();
            pile.commit(habit_source.source, &fixture.signer, habit + done)
                .unwrap();
            habit_source
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let descriptor = Inline::<inlineencodings::Handle<blobencodings::UnknownBlob>>::new(
                sources.messages.rank9.handle().raw,
            );
            let resident = pile.snapshot().unwrap();
            assert!(!watermark.contains_blob(descriptor).unwrap());
            assert!(resident.contains_blob(descriptor).unwrap());
            assert!(sources.messages.observe(&watermark).is_err());
            assert_eq!(sources.observations.load(Ordering::Relaxed), 0);

            let mut preparation =
                PendingWaitFrame::awaiting_view(watermark.clone(), PendingWaitReason::Preparation);
            preparation.missing = Some(MissingBlob { handle: descriptor });
            let mut pending = Some(preparation);
            let persona = id(89);
            let attempt = load_wait_frame_before_health_deadline(
                &mut pile,
                &sources,
                watermark.clone(),
                &mut pending,
                &mut None,
                None,
                &habits::ConditionPlace::ambient(&fixture.path),
                &fmt_id(persona),
                None,
                earlier,
            )
            .await
            .unwrap()
            .expect("no health deadline interrupts the preparation retry");
            let WaitFrameLoad::Ready(frame) = attempt else {
                panic!("successful descriptor acquisition must prepare from its resident prefix")
            };
            assert_eq!(frame.persona, persona);
            assert!(matches!(frame.news, News::Quiet));
            assert!(frame.habits.due.contains_key(&habit_id));
            let old_evaluation = observe_habits_in_observation(
                &frame.observation,
                &habits::ConditionPlace::ambient(&fixture.path),
                epoch_seconds(earlier),
                persona,
            )
            .unwrap();
            assert!(!old_evaluation.due.contains_key(&habit_id));
            assert_eq!(sources.observations.load(Ordering::Relaxed), 1);
            assert!(frame.watermark.contains_blob(descriptor).unwrap());
            assert!(frame
                .observation
                .snapshot
                .contains_blob(descriptor)
                .unwrap());
            assert!(!watermark.contains_blob(descriptor).unwrap());
            assert!(frame.watermark.changes_since(&resident).is_empty());
            let after = pile.snapshot().unwrap();
            assert!(after.changes_since(&resident).is_empty());
            assert!(after.wants().unwrap().next().is_none());
            assert!(pile.health().started_at.is_none());
            pile.close().unwrap();
        });
    }

    #[test]
    fn unchanged_pending_persona_reuses_the_scoped_observation() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            let unrelated = pile
                .collection(
                    "unrelated-pending-fixture",
                    crate::collection_names::private_policy(fixture.signer.verifying_key()),
                )
                .unwrap();
            let mut pending = None;
            for iteration in 0..6 {
                if iteration == 1 {
                    pile.commit(
                        unrelated,
                        &fixture.signer,
                        entity! { metadata::name: "elsewhere" },
                    )
                    .unwrap();
                }
                let sampled = pile.snapshot().unwrap();
                let attempt = load_wait_frame_before_health_deadline(
                    &mut pile,
                    &sources,
                    sampled,
                    &mut pending,
                    &mut None,
                    None,
                    &habits::ConditionPlace::ambient(&fixture.path),
                    "waiting-reader",
                    None,
                    Epoch::from_tai_seconds(42.0),
                )
                .await
                .unwrap()
                .unwrap();
                let WaitFrameLoad::Pending(frame) = attempt else {
                    panic!("an absent persona must remain pending")
                };
                assert_eq!(frame.reason, PendingWaitReason::PersonaSelection);
                assert!(frame.missing.is_none());
                assert!(
                    frame.observation.is_some(),
                    "retain the exact selected views"
                );
                pending = Some(frame);
            }
            assert_eq!(sources.observations.load(Ordering::Relaxed), 1);

            let persona = id(86);
            let (person, _, _) = relations::person_fragment(
                persona,
                relations::ProfileInput {
                    label: "waiting-reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, person)
                .unwrap();
            sources
                .relations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let sampled = pile.snapshot().unwrap();
            let attempt = load_wait_frame_before_health_deadline(
                &mut pile,
                &sources,
                sampled,
                &mut pending,
                &mut None,
                None,
                &habits::ConditionPlace::ambient(&fixture.path),
                "waiting-reader",
                None,
                Epoch::from_tai_seconds(42.0),
            )
            .await
            .unwrap()
            .unwrap();
            let WaitFrameLoad::Ready(frame) = attempt else {
                panic!("newly maintained persona must complete the pending selection")
            };
            assert_eq!(frame.persona, persona);
            assert_eq!(sources.observations.load(Ordering::Relaxed), 2);
            assert!(pile.health().started_at.is_none());
            pile.close().unwrap();
        });
    }

    #[test]
    fn only_unavailable_realization_is_preparation_pending() {
        assert!(is_preparation_pending(
            &CollectionRealizationError::IncompleteCover {
                missing: Vec::new(),
                unsupported_members: Vec::new(),
            }
            .into()
        ));
        let member = triblespace::core::collection::CollectionData::new([73; 32]);
        let missing = anyhow::Error::new(CollectionRealizationError::MissingDependency { member })
            .context("maintain selected inputs");
        assert!(is_preparation_pending(&missing));
        assert_eq!(pending_blob(&missing).unwrap().handle.raw, member.raw);
        for error in [
            CollectionRealizationError::InvalidCover("bad support".to_owned()),
            CollectionRealizationError::resolution("conflicting equations"),
            CollectionRealizationError::Stalled { cover: Vec::new() },
            CollectionRealizationError::Unmappable {
                blocked: vec![(member, "capacity".to_owned())],
            },
            CollectionRealizationError::UnauthorizedProducer {
                collection: triblespace::core::inline::Inline::new([74; 32]),
            },
        ] {
            assert!(!is_preparation_pending(&error.into()));
        }
    }

    #[test]
    fn habit_targets_select_before_loading_payloads() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let habit = id(11); // An opaque, not intrinsically derived entity id.
        let owner = id(12);
        let other = id(13);
        let absent = habits::TextHandle::new([14; 32]);
        let absent_script = habits::ScriptHandle::new([15; 32]);
        let label = pile
            .put::<blobencodings::UTF8String, _>("other-persona-clock".to_owned())
            .unwrap();
        let snapshot = pile.snapshot().unwrap();
        let fragment = entity! { ExclusiveId::force_ref(&habit) @
            metadata::tag: &KIND_HABIT_ID,
            habit_attrs::label: label,
            habit_attrs::condition: absent,
            habit_attrs::nudge: absent,
            habit_attrs::script: absent_script,
            habit_attrs::persona: &owner,
        };
        let facts = archive(fragment.facts());
        for observer in [None, Some(other)] {
            let (rows, attention) = prepare_habits(&snapshot, &facts, observer).unwrap();
            assert!(rows.is_empty());
            assert!(attention.attention.is_empty());
            assert!(
                !render_passive_habits(&snapshot, &facts, observer).contains("other-persona-clock")
            );
        }
        let missing = prepare_habits(&snapshot, &facts, Some(owner)).unwrap_err();
        assert!(is_payload_pending(&missing), "{missing:#}");
        assert_eq!(pending_blob(&missing).unwrap().handle.raw, absent.raw);
        assert!(
            render_passive_habits(&snapshot, &facts, Some(owner)).contains("other-persona-clock")
        );
        pile.close().unwrap();
    }

    /// A script this view does not hold yet is a payload to acquire, like
    /// any text: the watcher waits for it rather than failing.
    #[test]
    fn an_absent_habit_script_is_a_pending_payload() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let habit = id(27);
        let absent_script = habits::ScriptHandle::new([28; 32]);
        let mut texts = Vec::new();
        for text in ["scripted-clock", "when @script", "run it"] {
            texts.push(
                pile.put::<blobencodings::UTF8String, _>(text.to_owned())
                    .unwrap(),
            );
        }
        let snapshot = pile.snapshot().unwrap();
        let fragment = entity! { ExclusiveId::force_ref(&habit) @
            metadata::tag: &KIND_HABIT_ID,
            habit_attrs::label: texts[0],
            habit_attrs::condition: texts[1],
            habit_attrs::nudge: texts[2],
            habit_attrs::script: absent_script,
        };
        let facts = archive(fragment.facts());
        let missing = prepare_habits(&snapshot, &facts, None).unwrap_err();
        assert!(is_payload_pending(&missing), "{missing:#}");
        assert_eq!(
            pending_blob(&missing).unwrap().handle.raw,
            absent_script.raw
        );
        pile.close().unwrap();
    }

    #[test]
    fn habit_targets_are_exact_sets_and_omission_is_global() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let gpt = id(16);
        let cc = id(17);
        let mut fragment = Fragment::empty();
        let mut ids = Vec::new();
        for (label, targets) in [
            ("global", vec![]),
            ("gpt", vec![gpt]),
            ("cc", vec![cc]),
            ("both", vec![cc, gpt]),
        ] {
            let (definition, id) =
                habits::habit_fragment(label, "every 1h", "do it", None, &[], &targets).unwrap();
            fragment += definition;
            ids.push(id);
        }
        let facts = archive(fragment.facts());
        pile.commit(collection, &fixture.signer, fragment).unwrap();
        let snapshot = pile.snapshot().unwrap();
        for (observer, expected) in [
            (None, BTreeSet::from([ids[0]])),
            (Some(gpt), BTreeSet::from([ids[0], ids[1], ids[3]])),
            (Some(cc), BTreeSet::from([ids[0], ids[2], ids[3]])),
            (Some(id(18)), BTreeSet::from([ids[0]])),
        ] {
            let prepared = prepare_habits(&snapshot, &facts, observer).unwrap();
            let observed = observe_habits(
                prepared,
                &habits::ConditionPlace::ambient(&fixture.path),
                100,
            )
            .unwrap();
            assert_eq!(
                observed.due.keys().copied().collect::<BTreeSet<_>>(),
                expected
            );
        }
        pile.close().unwrap();
    }

    /// The watcher reads a revision's completion history across its
    /// supersedes chain, so a reworded intention does not nudge the colony
    /// minutes after it was done under the old wording.
    #[test]
    fn a_reworded_habit_is_not_due_after_its_predecessor_was_done() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let (original, original_id) =
            habits::habit_fragment("comb", "every 1h", "comb upward", None, &[], &[]).unwrap();
        let (done, _) = habits::completion_fragment(
            original_id,
            clock::point(Epoch::from_tai_seconds(1_000.0)).unwrap(),
        )
        .unwrap();
        let (revised, revised_id) = habits::habit_fragment(
            "comb",
            "every 1h",
            "comb upward, reworded",
            None,
            &[original_id],
            &[],
        )
        .unwrap();
        let fragment = original + done + revised;
        let facts = archive(fragment.facts());
        pile.commit(collection, &fixture.signer, fragment).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let prepared = prepare_habits(&snapshot, &facts, None).unwrap();
        assert_eq!(
            prepared.0.iter().map(|row| row.id).collect::<Vec<_>>(),
            [revised_id]
        );
        assert_eq!(prepared.0[0].completed_at, [1_000]);
        let observed = observe_habits(
            prepared,
            &habits::ConditionPlace::ambient(&fixture.path),
            1_600,
        )
        .unwrap();
        assert!(observed.due.is_empty());
        assert_eq!(observed.next_cooldown_at, Some(4_600));
        pile.close().unwrap();
    }

    /// Liveness has one definition, in habits: only a complete successor
    /// retires what it supersedes. A tag and an edge alone are not a
    /// definition, so Orient and `habit list` must both keep the original.
    #[test]
    fn orient_and_habit_list_agree_that_an_incomplete_successor_retires_nothing() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let (original, original_id) =
            habits::habit_fragment("kept", "every 1h", "still due", None, &[], &[]).unwrap();
        let successor = id(21);
        let incomplete = entity! { ExclusiveId::force_ref(&successor) @
            metadata::tag: &KIND_HABIT_ID,
            metadata::supersedes: &original_id,
        };
        let fragment = original + incomplete;
        let facts = archive(fragment.facts());
        pile.commit(collection, &fixture.signer, fragment).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let listed: Vec<Id> = habits::rows(&snapshot, &facts)
            .unwrap()
            .iter()
            .map(|row| row.id)
            .collect();
        let (prepared, _) = prepare_habits(&snapshot, &facts, None).unwrap();
        let oriented: Vec<Id> = prepared.iter().map(|row| row.id).collect();
        assert_eq!(listed, [original_id]);
        assert_eq!(oriented, listed);
        assert!(render_passive_habits(&snapshot, &facts, None).contains("kept"));
        pile.close().unwrap();
    }

    /// A state assertion names its state by content handle. Habits matches
    /// the handle; the watcher must too, rather than fetch the text, so an
    /// assertion whose text this view never received still pauses the
    /// intention instead of leaving the watcher waiting on a payload.
    #[test]
    fn orient_reads_habit_state_by_content_handle_like_habit_list() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let (definition, habit) =
            habits::habit_fragment("rest", "every 1h", "rest now", None, &[], &[]).unwrap();
        pile.commit(collection, &fixture.signer, definition.clone())
            .unwrap();
        let paused: habits::TextHandle = STATE_PAUSED.to_owned().to_blob().get_handle();
        let assertion = id(23);
        let state = entity! { ExclusiveId::force_ref(&assertion) @
            metadata::tag: &KIND_HABIT_STATE_ID,
            habit_attrs::of: &habit,
            habit_attrs::state: paused,
            metadata::created_at: clock::point(Epoch::from_tai_seconds(500.0)).unwrap(),
        };
        let facts = archive((definition + state).facts());
        let snapshot = pile.snapshot().unwrap();
        assert!(!snapshot.contains_blob(paused).unwrap());
        let listed = habits::rows(&snapshot, &facts).unwrap();
        assert!(matches!(
            listed[0].activation,
            habits::Activation::Paused(_)
        ));
        let prepared = prepare_habits(&snapshot, &facts, None).unwrap();
        assert_eq!(prepared.0, listed);
        let observed = observe_habits(
            prepared,
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        assert!(observed.due.is_empty());
        assert!(observed.attention.is_empty());
        pile.close().unwrap();
    }

    #[test]
    fn orient_keeps_predicate_errors_in_existing_habit_attention() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let (definition, habit) = habits::habit_fragment(
            "unreadable",
            "when echo 'status unavailable' >&2; exit 2",
            "must not be due",
            None,
            &[],
            &[],
        )
        .unwrap();
        let facts = archive(definition.facts());
        pile.commit(collection, &fixture.signer, definition)
            .unwrap();
        let snapshot = pile.snapshot().unwrap();
        let prepared = prepare_habits(&snapshot, &facts, None).unwrap();
        let observed = observe_habits(
            prepared,
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        assert!(observed.due.is_empty());
        let diagnostic = observed.attention.get(&habit).unwrap();
        assert!(diagnostic.contains("condition command exited 2: status unavailable"));
        assert!(diagnostic.contains("unreadable"));
        pile.close().unwrap();
    }

    #[test]
    fn deferred_habit_is_inspectable_without_attention_or_presentation() {
        let fixture = TestPile::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let payload = serde_json::json!({"version":1,"result":"deferred",
            "reason":"refresh pending","attempt":"fixture-attempt",
            "started_at":0,"expires_at":now + 3600});
        let row = habits::HabitRow {
            id: *fucid(),
            label: "pending".into(),
            condition: format!("when-result-v1 printf '%s' '{payload}'"),
            nudge: "confirmed action".into(),
            script: None,
            activation: habits::Activation::Active(Vec::new()),
            completed_at: Vec::new(),
        };
        let before = HabitObservation::default();
        let pending = observe_habits(
            (vec![row.clone()], before.clone()),
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        assert!(pending.due.is_empty() && pending.attention.is_empty());
        assert!(render_native_habits(&pending).contains("refresh pending"));
        let presented = archive(&TribleSet::new());
        assert!(render_habit_transitions(&before, &pending, &presented, anyone()).is_none());
        assert!(render_due_habits_unreceipted(&pending, &presented, anyone()).is_none());
        let mut changed_detail = pending.clone();
        changed_detail.deferred.push_str("changed detail\n");
        assert_ne!(
            pending, changed_detail,
            "rendered values participate in equality"
        );
        assert!(
            render_habit_transitions(&pending, &changed_detail, &presented, anyone()).is_none()
        );

        let mut due_row = row.clone();
        due_row.condition =
            "when-result-v1 printf '%s' '{\"version\":1,\"result\":\"true\"}'".into();
        let mut error_row = row.clone();
        error_row.condition = "when echo genuine-failure >&2; exit 2".into();
        // Same identity, multiple readings: a Deferred reading must not erase
        // another reading's positive verdict or genuine failure.
        let mixed = observe_habits(
            (
                vec![row.clone(), due_row.clone(), error_row.clone()],
                before.clone(),
            ),
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        assert!(mixed.due.contains_key(&row.id));
        assert!(mixed.attention[&row.id].contains("genuine-failure"));
        assert!(!mixed.deferred.is_empty());
        let (report, receipts) =
            render_habit_transitions(&pending, &mixed, &presented, anyone()).unwrap();
        assert!(
            report.text.contains("confirmed action") && report.text.contains("genuine-failure")
        );
        assert!(!report.text.contains("refresh pending"));
        assert_eq!(receipts, vec![(row.id, 0)]);

        let mut false_row = row.clone();
        false_row.condition =
            "when-result-v1 printf '%s' '{\"version\":1,\"result\":\"false\"}'".into();
        let waiting = observe_habits(
            (vec![false_row], before.clone()),
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        assert!(waiting.deferred.is_empty());
        assert!(render_habit_transitions(&pending, &waiting, &presented, anyone()).is_none());
        let failed = observe_habits(
            (vec![error_row], before.clone()),
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        let (_, receipts) =
            render_habit_transitions(&pending, &failed, &presented, anyone()).unwrap();
        assert!(receipts.is_empty());
        let due = observe_habits(
            (vec![due_row], before),
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        let (_, receipts) = render_habit_transitions(&pending, &due, &presented, anyone()).unwrap();
        assert_eq!(receipts, vec![(row.id, 0)]);
        let already_presented = presented_habit_due(receipts);
        assert!(render_habit_transitions(&pending, &due, &already_presented, anyone()).is_none());
    }

    /// Only a complete, understood state assertion supersedes another. A
    /// tagged entity carrying an edge but no state or time is not an
    /// assertion, so it cannot unpause what `habit list` shows paused.
    #[test]
    fn orient_counts_state_edges_only_from_complete_assertions_like_habit_list() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let (definition, habit) =
            habits::habit_fragment("stretch", "every 1h", "stretch now", None, &[], &[]).unwrap();
        let (pause, pause_id) = habits::state_fragment(
            habit,
            habits::DeclaredState::Paused,
            &[],
            clock::point(Epoch::from_tai_seconds(500.0)).unwrap(),
        )
        .unwrap();
        let edge = id(24);
        let incomplete = entity! { ExclusiveId::force_ref(&edge) @
            metadata::tag: &KIND_HABIT_STATE_ID,
            habit_attrs::of: &habit,
            metadata::supersedes: &pause_id,
        };
        let fragment = definition + pause + incomplete;
        let facts = archive(fragment.facts());
        pile.commit(collection, &fixture.signer, fragment).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let listed = habits::rows(&snapshot, &facts).unwrap();
        assert_eq!(listed[0].activation.head_ids(), [pause_id]);
        assert!(matches!(
            listed[0].activation,
            habits::Activation::Paused(_)
        ));
        let prepared = prepare_habits(&snapshot, &facts, None).unwrap();
        assert_eq!(prepared.0, listed);
        let observed = observe_habits(
            prepared,
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        assert!(observed.due.is_empty());
        pile.close().unwrap();
    }

    /// Several scripts on one definition are several readings, each read;
    /// none is chosen by handle order.
    #[test]
    fn orient_reads_every_script_of_a_definition_like_habit_list() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let habit = id(25);
        let mut fragment = Fragment::empty();
        let label = fragment.put("two-scripts".to_owned());
        let condition = fragment.put("when @script".to_owned());
        let nudge = fragment.put("check both".to_owned());
        let first = fragment.put::<blobencodings::RawBytes, _>(b"#!/bin/sh\nexit 0\n".to_vec());
        let second = fragment.put::<blobencodings::RawBytes, _>(b"#!/bin/sh\nexit 1\n".to_vec());
        for script in [first, second] {
            fragment += entity! { ExclusiveId::force_ref(&habit) @
                metadata::tag: &KIND_HABIT_ID,
                habit_attrs::label: label,
                habit_attrs::condition: condition,
                habit_attrs::nudge: nudge,
                habit_attrs::script: script,
            };
        }
        let facts = archive(fragment.facts());
        pile.commit(collection, &fixture.signer, fragment).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let listed = habits::rows(&snapshot, &facts).unwrap();
        assert_eq!(listed.len(), 2);
        let (prepared, _) = prepare_habits(&snapshot, &facts, None).unwrap();
        assert_eq!(prepared, listed);
        pile.close().unwrap();
    }

    /// An intention is due when any reading is, and the reading that speaks
    /// is the one `habit due` announces: the first due row in
    /// [`habits::rows`] order, never an order of content handles.
    #[test]
    fn orient_announces_the_due_reading_habit_due_announces() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        // Two nudges whose content handles sort opposite to their text, so
        // a handle-ordered reader and the rows order cannot agree by luck.
        let handle = |text: &str| -> habits::TextHandle { text.to_owned().to_blob().get_handle() };
        let (early, late) = (0..)
            .map(|n| (format!("a nudge {n}"), format!("b nudge {n}")))
            .find(|(a, b)| handle(a).raw > handle(b).raw)
            .unwrap();
        let habit = id(26);
        let mut fragment = Fragment::empty();
        let label = fragment.put("two-nudges".to_owned());
        let condition = fragment.put("every 1h".to_owned());
        for text in [&late, &early] {
            let nudge = fragment.put(text.clone());
            fragment += entity! { ExclusiveId::force_ref(&habit) @
                metadata::tag: &KIND_HABIT_ID,
                habit_attrs::label: label,
                habit_attrs::condition: condition,
                habit_attrs::nudge: nudge,
            };
        }
        let facts = archive(fragment.facts());
        pile.commit(collection, &fixture.signer, fragment).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let listed = habits::rows(&snapshot, &facts).unwrap();
        let announced = listed
            .iter()
            .find(|row| {
                habits::evaluate(row, 100, &habits::ConditionPlace::ambient(&fixture.path)).is_due()
            })
            .unwrap();
        assert_eq!(announced.nudge, early);
        let prepared = prepare_habits(&snapshot, &facts, None).unwrap();
        assert_eq!(prepared.0, listed);
        let observed = observe_habits(
            prepared,
            &habits::ConditionPlace::ambient(&fixture.path),
            100,
        )
        .unwrap();
        assert_eq!(observed.due[&habit].nudge, announced.nudge);
        pile.close().unwrap();
    }

    /// Queries are types: a completion time that does not decode is not a
    /// completion this reader can count, and it must never panic the watcher.
    #[test]
    fn an_undecodable_completion_time_is_skipped_not_a_panic() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            fixture.signer.verifying_key(),
        )
        .unwrap();
        let (definition, habit) =
            habits::habit_fragment("timed", "every 1h", "due", None, &[], &[]).unwrap();
        let mut raw = clock::point(Epoch::from_tai_seconds(2_000.0)).unwrap().raw;
        raw[16..]
            .copy_from_slice(&clock::point(Epoch::from_tai_seconds(1_000.0)).unwrap().raw[16..]);
        let event = id(22);
        let inverted = entity! { ExclusiveId::force_ref(&event) @
            metadata::tag: &crate::schemas::habit::KIND_DONE_ID,
            habit_attrs::of: &habit,
            metadata::created_at: IntervalValue::new(raw),
        };
        assert_eq!(interval_key(IntervalValue::new(raw)), None);
        let fragment = definition + inverted;
        let facts = archive(fragment.facts());
        pile.commit(collection, &fixture.signer, fragment).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let prepared = prepare_habits(&snapshot, &facts, None).unwrap();
        assert_eq!(prepared.0.len(), 1);
        assert!(prepared.0[0].completed_at.is_empty());
        let observed = observe_habits(
            prepared,
            &habits::ConditionPlace::ambient(&fixture.path),
            3_000,
        )
        .unwrap();
        assert!(observed.due.contains_key(&habit));
        pile.close().unwrap();
    }

    #[test]
    fn wait_initial_and_timer_paths_do_not_execute_other_personas_predicates() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            let gpt = id(19);
            let cc = id(20);
            for (persona, label) in [(gpt, "gpt"), (cc, "cc")] {
                let (person, _, _) = relations::person_fragment(
                    persona,
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
                pile.commit(sources.relations.source, &fixture.signer, person)
                    .unwrap();
            }
            let (clock, global) =
                habits::habit_fragment("global-clock", "every 1h", "global due", None, &[], &[])
                    .unwrap();
            let (done, _) = habits::completion_fragment(
                global,
                clock::point(Epoch::from_tai_seconds(99.0)).unwrap(),
            )
            .unwrap();
            let (other, cc_habit) = habits::habit_fragment(
                "cc-clock",
                "when printf x >> other-invocations",
                "cc due",
                None,
                &[],
                &[cc],
            )
            .unwrap();
            pile.commit(
                sources.habits.as_ref().unwrap().source,
                &fixture.signer,
                clock + done + other,
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let watermark = pile.snapshot().unwrap();
            let WaitFrameLoad::Ready(frame) = load_wait_frame(
                &mut pile,
                &sources,
                watermark,
                &mut None,
                &mut None,
                None,
                &habits::ConditionPlace::ambient(&fixture.path),
                "gpt",
                Epoch::from_tai_seconds(100.0),
            )
            .await
            .unwrap() else {
                panic!("complete local inputs must be ready")
            };
            assert_eq!(frame.persona, gpt);
            assert!(frame.habits.due.is_empty());
            let marker = fixture.dir.join("other-invocations");
            assert!(!marker.exists());
            let later = observe_habits_in_observation(
                &frame.observation,
                &habits::ConditionPlace::ambient(&fixture.path),
                3700,
                gpt,
            )
            .unwrap();
            assert_eq!(later.due.keys().copied().collect::<Vec<_>>(), vec![global]);
            assert!(!marker.exists(), "the timer must retain persona selection");
            let cc_observation = observe_habits_in_observation(
                &frame.observation,
                &habits::ConditionPlace::ambient(&fixture.path),
                3700,
                cc,
            )
            .unwrap();
            assert!(cc_observation.due.contains_key(&cc_habit));
            assert_eq!(fs::read(marker).unwrap(), b"x");
            pile.close().unwrap();
        });
    }

    fn run_wait_for(
        pile: &mut impl FacultyAccess,
        fixture: &TestPile,
        persona: &str,
        timeout: Duration,
        poll: Duration,
    ) -> String {
        let options = WaitOptions {
            timeout: Some(timeout),
            poll_interval: poll,
            form: NewsForm::Report,
            evaluate_habits: true,
            habit_root: None,
        };
        let mut text = String::new();
        let mut emit = |part| {
            let crate::out::Part::Text { text: part } = part else {
                bail!("expected text")
            };
            text.push_str(&part);
            Ok(())
        };
        runtime().unwrap().block_on(async {
            tokio::time::timeout(
                timeout + Duration::from_secs(5),
                cmd_wait(
                    &test_storage(),
                    pile,
                    &fixture.node(),
                    &habits::ConditionPlace::ambient(&fixture.path),
                    Some(persona),
                    &options,
                    Duration::from_secs(180),
                    None,
                    &mut Out::new(&mut emit),
                ),
            )
            .await
            .expect("wait honors its timeout")
            .unwrap();
        });
        text
    }

    fn run_poll_for(pile: &mut FacultyStore, fixture: &TestPile, peek: bool) -> String {
        let mut text = String::new();
        let mut emit = |part| {
            let crate::out::Part::Text { text: part } = part else {
                bail!("expected text")
            };
            text.push_str(&part);
            Ok(())
        };
        runtime()
            .unwrap()
            .block_on(cmd_poll(
                &test_storage(),
                pile,
                &fixture.node(),
                Some("eager-reader"),
                peek,
                Duration::from_secs(180),
                None,
                &mut Out::new(&mut emit),
            ))
            .unwrap();
        text
    }

    #[test]
    fn poll_reads_stored_inputs_and_its_writer_ensured_receipts() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            false,
        ))
        .unwrap();
        let reader = id(91);
        let sender = id(92);
        for (person, label) in [(reader, "eager-reader"), (sender, "eager-sender")] {
            let (fragment, _, _) = relations::person_fragment(
                person,
                crate::relations::ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, fragment)
                .unwrap();
        }
        let (fragment, event) = message::message_fragment(
            sender,
            &message::Recipient::Person(reader),
            "visible on the very next poll",
            clock::point_now().unwrap(),
        );
        pile.commit(sources.messages.source, &fixture.signer, fragment)
            .unwrap();
        let before = pile.snapshot().unwrap();
        assert!(before
            .attached(sources.messages.rank9)
            .unwrap()
            .cover()
            .is_empty());

        // A poll reads stored views: raw input stays unread, and the poll
        // attaches nothing for it.
        let unread = run_poll_for(&mut pile, &fixture, true);
        assert!(!unread.contains(&fmt_short_id(event)), "{unread}");
        assert!(pile
            .snapshot()
            .unwrap()
            .attached(sources.messages.rank9)
            .unwrap()
            .cover()
            .is_empty());

        // Once the host's maintainer has attached it, the very next poll has it.
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();
        let peek = run_poll_for(&mut pile, &fixture, true);
        assert!(
            peek.contains(&format!("News: new message [{}]", fmt_short_id(event))),
            "{peek}"
        );
        assert!(peek.contains("visible on the very next poll"), "{peek}");
        assert!(sources
            .presentations
            .observe(&pile.snapshot().unwrap())
            .unwrap()
            .is_empty());

        let delivered = run_poll_for(&mut pile, &fixture, false);
        // Short, because that is what news now prints. It stays a usable
        // argument: resolve_id_prefix accepts a prefix, so the line can be
        // pasted straight into `message ack`.
        assert!(delivered.contains(&fmt_short_id(event)), "{delivered}");
        // No maintainer pass between the consuming call and its fresh
        // successor: the receipt's writer ensured its projection.
        let rearmed = run_poll_for(&mut pile, &fixture, true);
        assert!(rearmed.is_empty(), "a presented event repeated: {rearmed}");
        assert!(sources
            .presentations
            .observe(&pile.snapshot().unwrap())
            .unwrap()
            .contains(event));
        assert!(pile.snapshot().unwrap().wants().unwrap().next().is_none());
        pile.close().unwrap();
    }

    /// A receipt is readable through the stored receipt projection as soon as
    /// its writer has committed it: the writer ensures its own derived views,
    /// so no observer has to attach receipts before deciding what is new.
    #[test]
    fn a_receipt_is_in_the_stored_projection_once_its_writer_commits_it() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let persona = id(101);
            let event = id(102);
            let news = News::Report {
                messages_only: false,
                recipient: persona,
                text: "News: one delivery\n".to_owned(),
                stream: "News: one delivery\n".to_owned(),
                events: vec![event],
            };
            let mut output = Vec::new();
            apply_news_to_writer(
                &mut pile,
                &fixture.signer,
                persona,
                false,
                &news,
                "",
                &mut output,
            )
            .unwrap();
            assert_eq!(output, b"News: one delivery\n");
            // No upkeep of any kind between the write and this read.
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let mut attention = AttentionView::default();
            attention.insert(test_message_event(event));
            assert!(
                attention
                    .pending(observation.facts.presentations.view(), persona)
                    .is_empty(),
                "a delivered event must not repeat for want of a reader's upkeep",
            );
            assert!(observation
                .facts
                .presentations
                .collection
                .residual()
                .is_empty());
            pile.close().unwrap();
        });
    }

    /// A wait reads stored views and does no upkeep. A message its writer
    /// committed and ensured is delivered; one whose foundation no attachment
    /// reaches yet (it arrived without its writer's ensure, as synced records
    /// do until the host's maintainer attaches them) is named as unread beside
    /// the report, and stays unattached: the wait published nothing for it.
    #[test]
    fn a_wait_delivers_stored_news_names_unread_input_and_does_no_upkeep() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            false,
        ))
        .unwrap();
        let reader = id(103);
        let sender = id(104);
        for (person, label) in [(reader, "stored-reader"), (sender, "stored-sender")] {
            let (fragment, _, _) = relations::person_fragment(
                person,
                crate::relations::ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, fragment)
                .unwrap();
        }
        test_block_on(crate::storage::ensure_downstream(
            &mut pile,
            sources.relations.source,
            &fixture.signer,
        ))
        .unwrap();
        // Written as a writer writes: commit, then ensure its derived views.
        let (written, written_event) = message::message_fragment(
            sender,
            &message::Recipient::Person(reader),
            "written and ensured by its writer",
            clock::point_now().unwrap(),
        );
        pile.commit(sources.messages.source, &fixture.signer, written)
            .unwrap();
        test_block_on(crate::storage::ensure_downstream(
            &mut pile,
            sources.messages.source,
            &fixture.signer,
        ))
        .unwrap();
        // Committed after that ensure and never attached: what a host holds
        // between a synced record's arrival and its maintainer's next pass.
        let (lagging, lagging_event) = message::message_fragment(
            sender,
            &message::Recipient::Person(reader),
            "arrived but not attached yet",
            clock::point_now().unwrap(),
        );
        pile.commit(sources.messages.source, &fixture.signer, lagging)
            .unwrap();
        let unattached = |pile: &mut FacultyStore| {
            pile.snapshot()
                .unwrap()
                .attached(sources.messages.rank9)
                .unwrap()
                .residual()
                .len()
        };
        assert_eq!(unattached(&mut pile), 1);

        let options = WaitOptions {
            timeout: Some(Duration::from_secs(3)),
            poll_interval: Duration::from_millis(50),
            form: NewsForm::Report,
            evaluate_habits: true,
            habit_root: None,
        };
        let mut text = String::new();
        let mut notes = Vec::new();
        let mut emit = |part| {
            match part {
                crate::out::Part::Text { text: part } => text.push_str(&part),
                crate::out::Part::Note { text } => notes.push(text),
                other => bail!("unexpected part {other:?}"),
            }
            Ok(())
        };
        runtime().unwrap().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(10),
                cmd_wait(
                    &test_storage(),
                    &mut pile,
                    &fixture.node(),
                    &habits::ConditionPlace::ambient(&fixture.path),
                    Some("stored-reader"),
                    &options,
                    Duration::from_secs(180),
                    None,
                    &mut Out::new(&mut emit),
                ),
            )
            .await
            .expect("wait honors its timeout")
            .unwrap();
        });
        assert!(
            text.contains(&fmt_short_id(written_event)),
            "the ensured message is delivered: {text}"
        );
        assert!(
            !text.contains(&fmt_short_id(lagging_event)),
            "an unattached message is not read from its raw bytes: {text}"
        );
        assert!(
            notes.iter().any(|note| note.contains("Message")),
            "the unread Message foundation is named beside the report: {notes:?}"
        );
        assert_eq!(
            unattached(&mut pile),
            1,
            "the wait attached nothing: readers do no upkeep"
        );
        pile.close().unwrap();
    }

    #[test]
    fn a_stream_item_is_exactly_one_line() {
        let mut out = String::new();
        push_stream_line(&mut out, "ada: one\r\n\n  two  \nthree");
        push_stream_line(&mut out, "");
        push_stream_line(&mut out, "\n \n");
        push_stream_line(&mut out, "bo: short");
        assert_eq!(out, "ada: one ¶ two ¶ three\nbo: short\n");
    }

    /// Only a genuine error reaching the observe loop is an exit; a deliberate
    /// stop (`--run-for`, a deadline the daemon maps to Ok) records nothing.
    #[test]
    fn only_an_error_ending_a_news_path_writes_an_exit_record() {
        use super::super::delivery::{DeliveryDeadline, KnownNotSubmitted, RetryPolicy};
        use crate::schemas::orient::{
            KIND_NEWS_PATH_BEAT, KIND_NEWS_PATH_EXIT, KIND_NEWS_PATH_RETRY,
        };
        use crate::schemas::swarm_health::{attrs as health_attrs, DEFAULT_SCOPE_ID};

        #[derive(Clone, Copy, PartialEq)]
        enum Stop {
            /// `--run-for` elapses with nothing to deliver.
            Clean,
            /// The callback refuses the report: a genuine error.
            Fails,
            /// The callback keeps answering exit 75 until the run-for
            /// deadline: `DeliveryDeadline`, which the daemon maps to Ok.
            Deadline,
        }

        let observe = |mode: Stop| -> (usize, usize, Vec<String>, Result<()>) {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = test_block_on(OrientSources::open(
                &test_storage(),
                &mut pile,
                &fixture.node(),
                false,
            ))
            .unwrap();
            let reader = id(98);
            let sender = id(99);
            for (person, label) in [(reader, "exit-reader"), (sender, "exit-sender")] {
                let (fragment, _, _) = relations::person_fragment(
                    person,
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
                pile.commit(sources.relations.source, &fixture.signer, fragment)
                    .unwrap();
            }
            if mode != Stop::Clean {
                let (fragment, _) = message::message_fragment(
                    sender,
                    &message::Recipient::Person(reader),
                    "news the sink refuses",
                    clock::point_now().unwrap(),
                );
                pile.commit(sources.messages.source, &fixture.signer, fragment)
                    .unwrap();
            }
            // Written as writers write: their derived views ensured.
            for source in [sources.relations.source, sources.messages.source] {
                test_block_on(crate::storage::ensure_downstream(
                    &mut pile,
                    source,
                    &fixture.signer,
                ))
                .unwrap();
            }
            // Long enough that the report is attempted (and deferred) before
            // the deadline: the deadline must end a pending backoff.
            let deadline =
                (mode == Stop::Deadline).then(|| Instant::now() + Duration::from_secs(3));
            let mut policy = RetryPolicy::new(true, deadline);
            let mut emit = |part| {
                // A note about the run (such as a receipt refresh that
                // failed) is not a report the sink delivers.
                match part {
                    crate::out::Part::Text { .. } => {}
                    crate::out::Part::Note { .. } => return Ok(()),
                    _ => bail!("expected text or a note"),
                }
                match mode {
                    Stop::Clean => Ok(()),
                    Stop::Fails => bail!("Orient delivery callback failed (exit status: 1)"),
                    Stop::Deadline => policy.observed(Err(KnownNotSubmitted.into())),
                }
            };
            let options = WaitOptions {
                // A refused report ends the run at once; give it time to be
                // attempted even on a loaded box.
                timeout: Some(if mode == Stop::Clean {
                    Duration::from_millis(500)
                } else {
                    Duration::from_secs(5)
                }),
                poll_interval: Duration::from_millis(20),
                form: NewsForm::Report,
                evaluate_habits: true,
                habit_root: None,
            };
            let result = runtime().unwrap().block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(30),
                    cmd_observe(
                        false,
                        &test_storage(),
                        &mut pile,
                        &fixture.node(),
                        &habits::ConditionPlace::ambient(&fixture.path),
                        Some("exit-reader"),
                        &options,
                        Duration::from_secs(180),
                        None,
                        true,
                        deadline,
                        &mut Out::new(&mut emit),
                        None,
                    ),
                )
                .await
                .expect("a bounded observation ends")
            });
            let health = test_block_on(OrientSource::open(
                &test_storage(),
                &mut pile,
                &fixture.node(),
                DEFAULT_SCOPE_ID,
                "Swarm health",
            ))
            .unwrap();
            // Exit publication is best effort and commit-only. Query its
            // stored view only after explicit host maintenance.
            test_block_on(health.maintain(&mut pile, &fixture.signer)).unwrap();
            let snapshot = pile.snapshot().unwrap();
            let facts = health.observe(&snapshot).unwrap();
            let beats = find!(
                beat: Id,
                pattern!(facts.view(), [{ ?beat @
                    metadata::tag: &KIND_NEWS_PATH_BEAT,
                    health_attrs::node: &reader,
                }])
            )
            .count();
            let retries = find!(
                retry: Id,
                pattern!(facts.view(), [{ ?retry @
                    metadata::tag: &KIND_NEWS_PATH_RETRY,
                    health_attrs::node: &reader,
                }])
            )
            .count();
            let exits = find!(
                reason: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(facts.view(), [{ _?exit @
                    metadata::tag: &KIND_NEWS_PATH_EXIT,
                    health_attrs::node: &reader,
                    metadata::description: ?reason,
                }])
            )
            .map(|reason| read_utf8(&snapshot, reason, "exit reason").unwrap())
            .collect();
            pile.close().unwrap();
            (beats, retries, exits, result)
        };

        let (beats, _, exits, result) = observe(Stop::Clean);
        result.expect("a run-for deadline is a clean stop");
        assert!(beats >= 1, "the observer beat while it ran");
        assert!(
            exits.is_empty(),
            "a deliberate stop is not an exit: {exits:?}"
        );

        let (beats, _, exits, result) = observe(Stop::Fails);
        let error = result.expect_err("the refused delivery ends the observer");
        assert!(format!("{error:#}").contains("exit status: 1"));
        assert!(beats >= 1);
        assert_eq!(exits.len(), 1, "a genuine error writes one exit record");
        assert!(exits[0].contains("exit status: 1"), "{exits:?}");

        let (_, retries, exits, result) = observe(Stop::Deadline);
        let error = result.expect_err("the deadline reaches the observe loop as an error");
        assert!(error.is::<DeliveryDeadline>(), "{error:#}");
        assert!(
            retries >= 1,
            "each deferral was recorded before its backoff"
        );
        assert!(
            exits.is_empty(),
            "a delivery deadline is a deliberate stop, not an exit: {exits:?}"
        );
    }

    /// `wait --stream`: each batch is written as it comes, one line per item

    /// with the body whole, and the observation waits again. What it wrote is
    /// presented as repeated one-shot waits would present it, and nothing is
    /// written twice.
    #[test]
    fn a_stream_writes_each_batch_once_and_waits_again() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            false,
        ))
        .unwrap();
        let reader = id(96);
        let sender = id(97);
        for (person, label) in [(reader, "stream-reader"), (sender, "stream-sender")] {
            let (fragment, _, _) = relations::person_fragment(
                person,
                crate::relations::ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, fragment)
                .unwrap();
        }
        let (fragment, first) = message::message_fragment(
            sender,
            &message::Recipient::Person(reader),
            "first, with\na second line",
            clock::point(Epoch::from_gregorian_utc_hms(2026, 12, 14, 9, 0, 0)).unwrap(),
        );
        pile.commit(sources.messages.source, &fixture.signer, fragment)
            .unwrap();
        for source in [sources.relations.source, sources.messages.source] {
            test_block_on(crate::storage::ensure_downstream(
                &mut pile,
                source,
                &fixture.signer,
            ))
            .unwrap();
        }

        let messages = sources.messages.source;
        let path = fixture.path.clone();
        let signer = fixture.signer.clone();
        let mut batches: Vec<String> = Vec::new();
        let mut second = None;
        let mut emit = |part| {
            let crate::out::Part::Text { text } = part else {
                bail!("expected text")
            };
            batches.push(text);
            if second.is_none() {
                // More news arrives while the stream is open, from another
                // writer on the same pile.
                let mut other = open_store_as(&path, signer.verifying_key()).unwrap();
                let (fragment, event) = message::message_fragment(
                    sender,
                    &message::Recipient::Person(reader),
                    "second",
                    clock::point(Epoch::from_gregorian_utc_hms(2026, 12, 14, 9, 0, 1)).unwrap(),
                );
                other.commit(messages, &signer, fragment).unwrap();
                pollster::block_on(crate::storage::ensure_downstream(
                    &mut other, messages, &signer,
                ))
                .unwrap();
                other.close().unwrap();
                second = Some(event);
            }
            Ok(())
        };
        let options = WaitOptions {
            timeout: Some(Duration::from_secs(3)),
            poll_interval: Duration::from_millis(20),
            form: NewsForm::Stream,
            evaluate_habits: true,
            habit_root: None,
        };
        runtime().unwrap().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(30),
                cmd_observe(
                    false,
                    &test_storage(),
                    &mut pile,
                    &fixture.node(),
                    &habits::ConditionPlace::ambient(&fixture.path),
                    Some("stream-reader"),
                    &options,
                    Duration::from_secs(180),
                    None,
                    true,
                    None,
                    &mut Out::new(&mut emit),
                    None,
                ),
            )
            .await
            .expect("a bounded stream ends")
            .unwrap();
        });
        let second = second.expect("the first batch was written");
        assert_eq!(
            batches,
            [
                format!(
                    "stream-sender at 2026-12-14T09:00:00 UTC (message {}): first, with ¶ a \
                     second line\n",
                    fmt_short_id(first)
                ),
                format!(
                    "stream-sender at 2026-12-14T09:00:01 UTC (message {}): second\n",
                    fmt_short_id(second)
                ),
            ]
        );
        let presented = sources
            .presentations
            .observe(&pile.snapshot().unwrap())
            .unwrap();
        assert!(presented.contains(first));
        assert!(presented.contains(second));
        pile.close().unwrap();
    }

    #[test]
    fn an_owned_clock_falls_due_while_a_message_body_is_still_missing() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            true,
        ))
        .unwrap();
        let cc = id(22);
        let sender = id(23);
        let (person, _, _) = relations::person_fragment(
            cc,
            crate::relations::ProfileInput {
                label: "cc".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        pile.commit(sources.relations.source, &fixture.signer, person)
            .unwrap();
        // A message addressed to cc whose body has not arrived: directed news
        // stays pending for the whole wait.
        let mut remote = MemoryRepo::default();
        let body = remote
            .put::<blobencodings::UTF8String, _>("still on its way".to_owned())
            .unwrap();
        pile.commit(
            sources.messages.source,
            &fixture.signer,
            message::envelope_fragment(
                sender,
                cc,
                body,
                clock::point(Epoch::from_tai_seconds(42.0)).unwrap(),
                None,
                None,
            ),
        )
        .unwrap();
        // An owned clock that falls due about three seconds into the wait.
        let now = clock::now().unwrap();
        let done = clock::point(Epoch::from_tai_seconds(now.to_tai_seconds() - 1197.0)).unwrap();
        let (owned, owned_id) =
            habits::habit_fragment("cc-clock", "every 20m", "mark it", None, &[], &[cc]).unwrap();
        let (owned_done, _) = habits::completion_fragment(owned_id, done).unwrap();
        let habit_source = sources.habits.as_ref().unwrap().source;
        pile.commit(habit_source, &fixture.signer, owned + owned_done)
            .unwrap();
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();

        let started = Instant::now();
        let text = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(8),
            Duration::from_millis(200),
        );
        assert!(
            text.contains("News: habit became due: cc-clock"),
            "the clock must be reported while the body is still missing: {text}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(500),
            "fixture setup ate the due margin: the clock was already due at arm"
        );
        assert!(!text.contains("News: new message"), "{text}");
        assert!(
            stored_presentations(&mut pile, &fixture.signer, cc).is_empty(),
            "a habit-only report acknowledges no news"
        );

        // Its owner completes the clock, then the body arrives: a rearmed wait
        // reports the message and records it.
        let (fresh, _) = habits::completion_fragment(owned_id, clock::point(now).unwrap()).unwrap();
        pile.commit(habit_source, &fixture.signer, fresh).unwrap();
        pile.put::<blobencodings::UTF8String, _>("still on its way".to_owned())
            .unwrap();
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();
        // These are semantic delivery assertions, not 25 ms latency gates.
        // Frozen selection now yields while its blocking task runs, so the
        // command can enforce its timeout during otherwise resident work.
        let delivered = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert!(delivered.contains("News: new message"), "{delivered}");
        assert_eq!(
            stored_presentations(&mut pile, &fixture.signer, cc).len(),
            1
        );

        // Nothing new once the worker has carried that receipt: a further
        // rearm is quiet.
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();
        let quiet = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert!(!quiet.contains("News:"), "{quiet}");
        assert!(quiet.contains("No change detected"), "{quiet}");
        pile.close().unwrap();
    }

    #[test]
    fn a_persona_clock_already_due_at_arm_is_reported_until_completed() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            true,
        ))
        .unwrap();
        let cc = id(21);
        let (person, _, _) = relations::person_fragment(
            cc,
            crate::relations::ProfileInput {
                label: "cc".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        pile.commit(sources.relations.source, &fixture.signer, person)
            .unwrap();
        let now = clock::now().unwrap();
        let an_hour_ago =
            clock::point(Epoch::from_tai_seconds(now.to_tai_seconds() - 3600.0)).unwrap();
        let (owned, owned_id) =
            habits::habit_fragment("cc-clock", "every 20m", "mark it", None, &[], &[cc]).unwrap();
        let (owned_done, _) = habits::completion_fragment(owned_id, an_hour_ago).unwrap();
        let (shared, shared_id) =
            habits::habit_fragment("shared-clock", "every 20m", "anyone", None, &[], &[]).unwrap();
        let (shared_done, _) = habits::completion_fragment(shared_id, an_hour_ago).unwrap();
        let habit_source = sources.habits.as_ref().unwrap().source;
        pile.commit(
            habit_source,
            &fixture.signer,
            owned + owned_done + shared + shared_done,
        )
        .unwrap();
        // The host's maintainer attaches these Relations and Habit writes;
        // the command reads stored views only.
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();

        // Both fell due before the watcher armed, and BOTH are reported: no
        // watcher observed either transition, so leaving the shared one to
        // "whoever saw it" leaves it to nobody. Reporting is what writes the
        // receipt, which is what makes the rearm below quiet.
        // Leave room for the asynchronous frozen-selection boundary; this
        // fixture tests due/receipt semantics, not sub-25 ms preparation.
        let armed = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert!(
            armed.contains("News: habit became due: cc-clock"),
            "{armed}"
        );
        assert!(armed.contains("shared-clock"), "{armed}");

        // Completed now. The rearmed watcher is quiet about BOTH: the owned
        // clock because completion ended its occurrence, the shared one
        // because the first report receipted it. Neither needs a baseline
        // held in this process to stay quiet.
        let (fresh, _) = habits::completion_fragment(owned_id, clock::point(now).unwrap()).unwrap();
        pile.commit(habit_source, &fixture.signer, fresh).unwrap();
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();
        let rearmed = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert!(!rearmed.contains("became due"), "{rearmed}");
        assert!(!rearmed.contains("shared-clock"), "{rearmed}");
        assert!(rearmed.contains("No change detected"), "{rearmed}");
        pile.close().unwrap();
    }

    #[test]
    fn an_owned_clock_already_due_is_reported_while_a_message_body_is_still_missing() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            true,
        ))
        .unwrap();
        let cc = id(24);
        let sender = id(25);
        let (person, _, _) = relations::person_fragment(
            cc,
            crate::relations::ProfileInput {
                label: "cc".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        pile.commit(sources.relations.source, &fixture.signer, person)
            .unwrap();
        let mut remote = MemoryRepo::default();
        let body = remote
            .put::<blobencodings::UTF8String, _>("still on its way".to_owned())
            .unwrap();
        pile.commit(
            sources.messages.source,
            &fixture.signer,
            message::envelope_fragment(
                sender,
                cc,
                body,
                clock::point(Epoch::from_tai_seconds(42.0)).unwrap(),
                None,
                None,
            ),
        )
        .unwrap();
        let now = clock::now().unwrap();
        let an_hour_ago =
            clock::point(Epoch::from_tai_seconds(now.to_tai_seconds() - 3600.0)).unwrap();
        let (owned, owned_id) =
            habits::habit_fragment("cc-clock", "every 20m", "mark it", None, &[], &[cc]).unwrap();
        let (owned_done, _) = habits::completion_fragment(owned_id, an_hour_ago).unwrap();
        pile.commit(
            sources.habits.as_ref().unwrap().source,
            &fixture.signer,
            owned + owned_done,
        )
        .unwrap();
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();

        // Already due when the watcher arms, body still missing: reported at
        // once, nothing acknowledged. The report returns the wait, so the
        // window is only a ceiling: about 280 ms alone in a debug build, which
        // 500 ms did not always cover with the whole suite running beside it.
        let armed = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(3),
            Duration::from_millis(100),
        );
        assert!(
            armed.contains("News: habit became due: cc-clock"),
            "{armed}"
        );
        assert!(!armed.contains("News: new message"), "{armed}");
        assert!(stored_presentations(&mut pile, &fixture.signer, cc).is_empty());
        pile.close().unwrap();
    }

    #[test]
    fn an_owned_clock_gets_its_turn_while_a_body_fetch_stalls() {
        let fixture = TestPile::new();
        // The body's acquisition never completes. A foreground store has no
        // transport identity and answers a miss at once, so the stall is the
        // wait's own: every acquisition it makes hangs, as one asked of a
        // pile owner that does not answer would.
        let mut pile: FacultyStore = FacultyStore::local(crate::storage::SharedPile::new(
            crate::storage::open_pile_strict_as(&fixture.path, fixture.signer.verifying_key())
                .unwrap(),
        ));
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            true,
        ))
        .unwrap();
        let cc = id(26);
        let sender_id = id(27);
        let (person, _, _) = relations::person_fragment(
            cc,
            crate::relations::ProfileInput {
                label: "cc".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        pile.commit(sources.relations.source, &fixture.signer, person)
            .unwrap();
        let mut remote = MemoryRepo::default();
        let body = remote
            .put::<blobencodings::UTF8String, _>("stalled on the wire".to_owned())
            .unwrap();
        pile.commit(
            sources.messages.source,
            &fixture.signer,
            message::envelope_fragment(
                sender_id,
                cc,
                body,
                clock::point(Epoch::from_tai_seconds(42.0)).unwrap(),
                None,
                None,
            ),
        )
        .unwrap();
        let now = clock::now().unwrap();
        let done = clock::point(Epoch::from_tai_seconds(now.to_tai_seconds() - 1197.0)).unwrap();
        let (owned, owned_id) =
            habits::habit_fragment("cc-clock", "every 20m", "mark it", None, &[], &[cc]).unwrap();
        let (owned_done, _) = habits::completion_fragment(owned_id, done).unwrap();
        // A shared script intention counts its evaluations: once at the first
        // preparation and once per timer sweep, never per cancelled retry.
        let (probe, probe_id) = habits::habit_fragment(
            "evaluation-probe",
            "when printf x >> evaluation-probe-invocations",
            "probe",
            None,
            &[],
            &[],
        )
        .unwrap();
        pile.commit(
            sources.habits.as_ref().unwrap().source,
            &fixture.signer,
            owned + owned_done + probe,
        )
        .unwrap();

        // The probe is due the moment the watcher arms, and the clock is not
        // (it falls due about three seconds in). Receipt the probe's
        // occurrence first, so this test measures what it is named for: the
        // owned clock getting its turn while a body fetch stalls, rather than
        // a one-shot wait returning on the first thing that happens to be
        // reportable. An intention never completed has `since` 0.
        let seen_probe = unscoped_habit_receipt_fragment(
            [(
                probe_id,
                clock::point(Epoch::from_tai_seconds(0.0)).unwrap(),
            )],
            clock::point_now().unwrap(),
        );
        let receipts = ReceiptSource::register(&mut pile, &fixture.node())
            .unwrap()
            .source;
        pile.commit(receipts, &fixture.signer, seen_probe).unwrap();
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();

        let acquisitions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = Instant::now();
        let text = run_wait_for(
            &mut StalledAcquisition {
                store: &mut pile,
                stall: true,
                acquisitions: acquisitions.clone(),
            },
            &fixture,
            "cc",
            Duration::from_secs(8),
            Duration::from_millis(200),
        );
        assert!(
            acquisitions.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "the wait asked for the missing body"
        );
        assert!(
            text.contains("News: habit became due: cc-clock"),
            "the clock must get its turn while the fetch stalls: {text}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(500),
            "fixture setup ate the due margin: the clock was already due at arm"
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "the clock must not wait for the stalled fetch budget"
        );
        // Receipted before the wait, so it stays quiet -- which is the whole
        // contract: being SHOWN silences an occurrence, not being unowned.
        assert!(!text.contains("evaluation-probe"), "{text}");
        let evaluations = fs::read(fixture.dir.join("evaluation-probe-invocations"))
            .unwrap()
            .len();
        assert!(
            evaluations <= 2,
            "condition scripts reran under cancelled body retries: {evaluations} evaluations"
        );
        // A habit-only report still acknowledges NO NEWS -- it must never
        // receipt a message body the reader did not see. That invariant is
        // preserved by shape, not by abstinence: a habit receipt carries
        // `habit`+`due_at` and no `event`, so it cannot be mistaken for one.
        assert!(stored_presentations(&mut pile, &fixture.signer, cc).is_empty());
        assert!(
            !stored_habit_presentations(&mut pile, &fixture.signer).is_empty(),
            "the report receipted the occurrences it displayed"
        );
        pile.close().unwrap();
    }

    /// Habit due occurrences this signer holds receipts for, as `(habit, due)`.
    fn stored_habit_presentations(pile: &mut FacultyStore, signer: &SigningKey) -> BTreeSet<Id> {
        let collection = ReceiptSource::register(pile, &NodeKey::Legacy(signer.clone()))
            .unwrap()
            .source;
        let snapshot = pile.snapshot().unwrap();
        let facts = snapshot
            .collection(collection)
            .unwrap()
            .view::<TribleSet>()
            .unwrap();
        find!(
            habit: Id,
            pattern!(&facts, [{ _?receipt @ presentation::habit: ?habit }])
        )
        .collect()
    }

    /// Commit a habit-collection fragment to the owner fixture's pile.
    fn commit_fixture_habits(f: &crate::orient::owner_tests::Fixture, fragment: Fragment) {
        let signer = crate::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
        let mut store =
            crate::storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
        let habits = crate::collection_names::open_configured(
            &mut store,
            crate::schemas::habit::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        store.commit(habits, &signer, fragment).unwrap();
        crate::orient::owner_tests::ensured(&mut store, habits, &signer);
        store.close().unwrap();
    }

    /// A selection is started, and its snapshot fixed, before a habit
    /// occurrence is offered; the sweep offers it, the confirmation commits
    /// its receipt, and only then does that older selection complete. Its
    /// Ready frame must not present the same (habit, due_at) again, and the
    /// next occurrence of the habit is still presented. On sky the older
    /// selection completed about 30 s later and did present it again (goal
    /// fd482429, quota-pace on 8 Dec 01:56:10 and 01:56:47 UTC).
    #[test]
    fn a_selection_older_than_a_confirmed_habit_does_not_present_it_again() {
        older_selection_after_a_confirmed_habit(ConfirmAt::BeforeNextPass);
    }

    /// As above, but the receipt is committed inside the pass that completes
    /// the older selection: after that pass's health poll, before it samples
    /// the snapshot that holds the receipt. The receipt's writer ensured its
    /// projection, so the newest snapshot's stored receipts already hold it.
    #[test]
    fn a_receipt_committed_after_the_health_poll_still_stops_the_older_selection() {
        older_selection_after_a_confirmed_habit(ConfirmAt::BeforeOrdinarySnapshot);
    }

    /// As the second, and beside the confirmation two arrivals from another
    /// host: a grant on the receipt collection whose definition is not here
    /// yet, and a receipt whose record is here and whose bytes are not. This
    /// store's provider never answers an acquisition. Deciding the older
    /// selection's Ready frame must not wait for it: it decides the confirmed
    /// occurrence from what is resident, the next pass's health poll still
    /// runs, and the wait still ends at its own timeout.
    #[test]
    fn a_stalled_receipt_acquisition_holds_up_neither_the_decision_nor_the_wait() {
        older_selection_after_a_confirmed_habit(ConfirmAt::BesideAStrandedReceipt);
    }

    enum ConfirmAt {
        BeforeNextPass,
        BeforeOrdinarySnapshot,
        BesideAStrandedReceipt,
    }

    /// The test's store: the wait's own, except that, when `stall` is set, an
    /// acquisition is counted and never answers, as a provider that holds a
    /// fetch open forever.
    struct StalledAcquisition<'a> {
        store: &'a mut FacultyStore,
        stall: bool,
        acquisitions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl SnapshotSource for StalledAcquisition<'_> {
        type Snapshot = FacultySnapshot;
        type SnapshotError = <FacultyStore as SnapshotSource>::SnapshotError;
        fn snapshot(&mut self) -> std::result::Result<FacultySnapshot, Self::SnapshotError> {
            self.store.snapshot()
        }
    }

    impl triblespace::core::repo::BlobStorePut for StalledAcquisition<'_> {
        type PutError = <FacultyStore as triblespace::core::repo::BlobStorePut>::PutError;
        fn put<S, T>(
            &mut self,
            item: T,
        ) -> std::result::Result<Inline<inlineencodings::Handle<S>>, Self::PutError>
        where
            S: triblespace::core::blob::BlobEncoding + 'static,
            T: triblespace::core::blob::IntoBlob<S>,
            inlineencodings::Handle<S>: triblespace::core::inline::InlineEncoding,
        {
            self.store.put(item)
        }
    }

    impl triblespace::core::collection::CollectionStore for StalledAcquisition<'_> {
        type InsertError =
            <FacultyStore as triblespace::core::collection::CollectionStore>::InsertError;
        fn insert(
            &mut self,
            record: triblespace::core::collection::CollectionRecord,
        ) -> std::result::Result<(), Self::InsertError> {
            triblespace::core::collection::CollectionStore::insert(self.store, record)
        }
    }

    impl triblespace::core::repo::CapabilityProofStore for StalledAcquisition<'_> {
        type InsertError =
            <FacultyStore as triblespace::core::repo::CapabilityProofStore>::InsertError;
        fn insert_proof(
            &mut self,
            proof: triblespace::core::capability::CapabilityProof,
        ) -> std::result::Result<(), Self::InsertError> {
            self.store.insert_proof(proof)
        }
    }

    impl triblespace::core::repo::async_store::AsyncBlobStoreAcquire for StalledAcquisition<'_> {
        type AcquireError =
            <FacultyStore as triblespace::core::repo::async_store::AsyncBlobStoreAcquire>::AcquireError;
        async fn acquire(
            &mut self,
            handle: Inline<inlineencodings::Handle<blobencodings::UnknownBlob>>,
        ) -> std::result::Result<Option<Bytes>, Self::AcquireError> {
            if self.stall {
                self.acquisitions
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            self.store.acquire(handle).await
        }

        fn acquires_remotely(&self) -> bool {
            self.stall || self.store.acquires_remotely()
        }
    }

    impl FacultyAccess for StalledAcquisition<'_> {
        fn with_local<T>(
            &mut self,
            operation: impl FnOnce(&mut triblespace::core::repo::pile::Pile) -> Result<T>,
        ) -> Result<T> {
            self.store.with_local(operation)
        }
    }

    fn older_selection_after_a_confirmed_habit(confirm_at: ConfirmAt) {
        use super::next::quiet_snapshot_test::{Boundary, Rendezvous};
        use crate::orient::owner_tests::{main_receipt, Fixture};
        use std::sync::mpsc;

        const FINISHED: &str = "the test has seen what it needs";
        enum Seen {
            Selection {
                held: bool,
            },
            Offer {
                text: String,
                claim: PresentationClaim,
            },
        }

        let f = Fixture::new();
        // The group message is already presented: the habit is ada's only news.
        f.commit_receipts(main_receipt(f.event));
        let (fragment, habit) = habits::habit_fragment(
            "scratch-pace",
            "every 4s",
            "check the pace",
            None,
            &[],
            &[f.ada],
        )
        .unwrap();
        let (done, _) = habits::completion_fragment(habit, clock::point_now().unwrap()).unwrap();
        commit_fixture_habits(&f, fragment + done);

        let (seen_tx, seen) = mpsc::channel::<Seen>();
        let (release_tx, release) = mpsc::channel::<()>();
        let (reply_tx, reply) = mpsc::channel::<bool>();
        let started_tx = seen_tx.clone();
        let hold = std::sync::Arc::new(SelectionHold::new(
            move |held| {
                let _ = started_tx.send(Seen::Selection { held });
            },
            release,
        ));
        let (window, entered) = Rendezvous::unarmed(Boundary::Ordinary);
        let window = std::sync::Arc::new(window);
        let storage = Storage::new(f.pile.clone(), Some(f.key.clone()));
        let persona = format!("{:x}", f.ada);
        let waiter_hold = hold.clone();
        let waiter_window = window.clone();
        let stall = matches!(confirm_at, ConfirmAt::BesideAStrandedReceipt);
        // A stalled wait ends at its own timeout, well before the test's
        // bounds; the others are ended by the test.
        let wait_timeout = Duration::from_secs(if stall { 30 } else { 90 });
        let acquisitions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let waiter_acquisitions = acquisitions.clone();
        let (ended_tx, ended_rx) = mpsc::channel::<()>();
        let wait = std::thread::spawn(move || {
            let place = habits::ConditionPlace::of(&storage);
            let ended = storage.with_store(|pile, signer, runtime| {
                let mut pile = StalledAcquisition {
                    store: pile,
                    stall,
                    acquisitions: waiter_acquisitions,
                };
                let claimed = std::cell::RefCell::new(None::<PresentationClaim>);
                let mut claim = |offered: &PresentationClaim| {
                    *claimed.borrow_mut() = Some(offered.clone());
                    Ok(())
                };
                // Each complete report is an offer the test confirms (or not)
                // before the owner goes on, as a claimed owner waits for its
                // acceptance.
                let mut emit = |part| match part {
                    crate::out::Part::Text { text } => {
                        let claim = claimed.borrow_mut().take().expect("an offer has its claim");
                        seen_tx.send(Seen::Offer { text, claim }).unwrap();
                        if reply.recv_timeout(Duration::from_secs(60))? {
                            Ok(())
                        } else {
                            bail!(FINISHED)
                        }
                    }
                    _ => Ok(()),
                };
                let options = WaitOptions {
                    timeout: Some(wait_timeout),
                    poll_interval: Duration::from_millis(10),
                    form: NewsForm::Report,
                    evaluate_habits: true,
                    habit_root: None,
                };
                runtime.block_on(observe_wait(
                    false,
                    &storage,
                    &mut pile,
                    &NodeKey::Legacy(signer.clone()),
                    &place,
                    Some(&persona),
                    &options,
                    Duration::from_secs(180),
                    None,
                    true,
                    None,
                    &mut Out::new(&mut emit),
                    Some(&mut claim),
                    Some(&*waiter_window),
                    Some(&waiter_hold),
                ))
            });
            let _ = ended_tx.send(());
            ended
        });
        let next = || {
            seen.recv_timeout(Duration::from_secs(60))
                .expect("the wait reports within a minute")
        };
        let confirm = |claim: &PresentationClaim| f.orient().present(claim).unwrap();

        // The first selection is the arm's. Hold the next one, which an
        // unrelated commit forces while the habit is still cooling.
        assert!(matches!(next(), Seen::Selection { held: false }));
        hold.arm();
        let (unrelated, _, _) = relations::person_fragment(
            *fucid(),
            crate::relations::ProfileInput {
                label: "scratch-unrelated".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        {
            let signer = crate::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut store =
                crate::storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
            let people = crate::collection_names::open_configured(
                &mut store,
                crate::schemas::relations::DEFAULT_SCOPE_ID,
                signer.verifying_key(),
            )
            .unwrap();
            store.commit(people, &signer, unrelated).unwrap();
            store.close().unwrap();
        }
        loop {
            match next() {
                Seen::Selection { held: true } => break,
                Seen::Selection { held: false } => {}
                Seen::Offer { text, .. } => {
                    panic!("fixture too slow: offered before a selection was held: {text}")
                }
            }
        }

        // The habit falls due while that selection is held: the sweep offers
        // it, and the confirmation commits its receipt.
        let first = match next() {
            Seen::Offer { text, claim } => {
                assert!(text.contains("check the pace"), "{text}");
                assert_eq!(claim.habits.len(), 1, "{claim:?}");
                assert_eq!(claim.habits[0].0, habit);
                claim
            }
            Seen::Selection { .. } => panic!("no selection starts while one is held"),
        };
        match confirm_at {
            ConfirmAt::BeforeNextPass => {
                confirm(&first);
                reply_tx.send(true).unwrap();
                // Now the older selection, started before the receipt, completes.
                release_tx.send(()).unwrap();
            }
            ConfirmAt::BeforeOrdinarySnapshot => {
                // The next pass polls health (attaching the receipts it can
                // see, none for this occurrence yet) and stops before its
                // ordinary snapshot; the receipt lands there.
                let go = window.arm();
                reply_tx.send(true).unwrap();
                assert_eq!(
                    entered.recv_timeout(Duration::from_secs(60)).unwrap(),
                    Boundary::Ordinary
                );
                confirm(&first);
                release_tx.send(()).unwrap();
                go.send(()).unwrap();
            }
            ConfirmAt::BesideAStrandedReceipt => {
                // As BeforeOrdinarySnapshot, and beside the confirmation a
                // grant and a receipt arrive from another host, each without
                // its bytes.
                let go = window.arm();
                reply_tx.send(true).unwrap();
                assert_eq!(
                    entered.recv_timeout(Duration::from_secs(60)).unwrap(),
                    Boundary::Ordinary
                );
                confirm(&first);
                {
                    let signer = crate::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
                    let mut store =
                        crate::storage::open_pile_strict_as(&f.pile, signer.verifying_key())
                            .unwrap();
                    let receipts = store
                        .collection(
                            crate::schemas::orient::RECEIPT_COLLECTION_NAME,
                            crate::collection_names::private_policy(signer.verifying_key()),
                        )
                        .unwrap();
                    // A reader's grant on the receipt collection, rooted in
                    // its policy's key: acquiring upkeep fetches the grant's
                    // definition before it carries the collection.
                    let elsewhere: triblespace::core::capability::CapabilityHandle =
                        Inline::new([0x5a; 32]);
                    triblespace::core::repo::CapabilityProofStore::insert_proof(
                        &mut store,
                        triblespace::core::capability::CapabilityProof::new(
                            triblespace::core::capability::CapabilityResource::from(
                                receipts.handle(),
                            ),
                            &signer,
                            elsewhere,
                            SigningKey::from_bytes(&[0x71; 32]).verifying_key(),
                        ),
                    )
                    .unwrap();
                    crate::storage::residual_fixture::strand(
                        &mut store,
                        receipts,
                        &signer,
                        orient_model::receipt_fragment(
                            f.ada,
                            [*fucid()],
                            clock::point_now().unwrap(),
                        ),
                    )
                    .unwrap();
                    store.close().unwrap();
                }
                release_tx.send(()).unwrap();
                // This pass decides the older selection's Ready frame; the
                // next one is paused at its ordinary snapshot, after its
                // health poll.
                let later = window.arm();
                go.send(()).unwrap();
                let reached = entered.recv_timeout(Duration::from_secs(20));
                if let Ok(Seen::Offer { text, claim }) = seen.try_recv() {
                    panic!(
                        "the confirmed occurrence {:?} was presented a second time as {:?}: {text}",
                        first.habits, claim.habits
                    );
                }
                assert_eq!(
                    reached
                        .expect("deciding the older selection held up the next pass's health poll"),
                    Boundary::Ordinary
                );
                // Any further offer ends the wait with FINISHED instead of
                // blocking it.
                reply_tx.send(false).unwrap();
                later.send(()).unwrap();
                ended_rx
                    .recv_timeout(wait_timeout + Duration::from_secs(30))
                    .expect("the wait ends at its own timeout while acquisition stalls");
                let outcome = wait.join().unwrap();
                while let Ok(seen) = seen.try_recv() {
                    if let Seen::Offer { text, claim } = seen {
                        panic!(
                            "offered again while acquisition stalled: {:?}: {text}",
                            claim.habits
                        );
                    }
                }
                let outcome = outcome.expect("a timed-out wait is not an error");
                assert!(!outcome.news_printed, "nothing more was news");
                // The decision reads stored receipts only and no reader does
                // receipt upkeep, so nothing in the wait may wait on the
                // stranded grant's definition (an acquiring refresh would hang
                // this test before the next pass's health poll). Whether some
                // other read asked for it is not what this test decides.
                let _ = acquisitions.load(std::sync::atomic::Ordering::SeqCst);
                return;
            }
        }

        // Its Ready frame is rendered and applied before any other selection
        // can start, so the next thing seen decides it.
        match next() {
            Seen::Offer { text, claim } => panic!(
                "the confirmed occurrence {:?} was presented a second time as {:?}: {text}",
                first.habits, claim.habits
            ),
            Seen::Selection { .. } => {}
        }

        // Done again: the next occurrence has a later due_at and is news.
        let (done, _) = habits::completion_fragment(habit, clock::point_now().unwrap()).unwrap();
        commit_fixture_habits(&f, done);
        let second = loop {
            match next() {
                Seen::Offer { text, claim } => {
                    assert!(text.contains("check the pace"), "{text}");
                    break claim;
                }
                Seen::Selection { .. } => {}
            }
        };
        assert_eq!(second.habits.len(), 1, "{second:?}");
        assert_eq!(second.habits[0].0, habit);
        assert!(
            second.habits[0].1 > first.habits[0].1,
            "a later occurrence: {:?} then {:?}",
            first.habits,
            second.habits
        );
        confirm(&second);
        reply_tx.send(false).unwrap();
        let ended = match wait.join().unwrap() {
            Ok(_) => panic!("the owner ended without the test finishing it"),
            Err(ended) => ended,
        };
        assert!(format!("{ended:#}").contains(FINISHED), "{ended:#}");
    }

    #[test]
    fn ready_first_sweep_refreshes_the_pending_habit_context_before_body_ready() {
        use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;

        struct Supply<'a> {
            store: &'a mut FacultyStore,
            handle: Inline<inlineencodings::Handle<blobencodings::UnknownBlob>>,
            requested: usize,
        }

        impl SnapshotSource for Supply<'_> {
            type Snapshot = FacultySnapshot;
            type SnapshotError = <FacultyStore as SnapshotSource>::SnapshotError;

            fn snapshot(&mut self) -> std::result::Result<Self::Snapshot, Self::SnapshotError> {
                self.store.snapshot()
            }
        }

        impl AsyncBlobStoreAcquire for Supply<'_> {
            type AcquireError = io::Error;

            async fn acquire(
                &mut self,
                handle: Inline<inlineencodings::Handle<blobencodings::UnknownBlob>>,
            ) -> std::result::Result<Option<Bytes>, Self::AcquireError> {
                self.requested += 1;
                assert_eq!(handle, self.handle, "only the selected body is missing");
                let snapshot = self.store.snapshot().unwrap();
                if !snapshot.contains_blob(handle).unwrap() {
                    return Ok(None);
                }
                Ok(Some(
                    snapshot
                        .get::<Bytes, blobencodings::UnknownBlob>(handle)
                        .await
                        .unwrap(),
                ))
            }
        }

        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        test_block_on(async {
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            let persona = id(28);
            let sender = id(29);
            let (person, _, _) = relations::person_fragment(
                persona,
                crate::relations::ProfileInput {
                    label: "ready-first".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, person)
                .unwrap();
            let marker = fixture.dir.join("ready-first-due");
            let evaluations = fixture.dir.join("ready-first-evaluations");
            fs::write(&marker, b"").unwrap();
            let (probe, probe_id) = habits::habit_fragment(
                "ready-first-probe",
                "when printf x >> ready-first-evaluations; test -e ready-first-due",
                "probe",
                None,
                &[],
                &[],
            )
            .unwrap();
            let habit_source = sources.habits.as_ref().unwrap().source;
            pile.commit(habit_source, &fixture.signer, probe).unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            // First reach Ready: the shared due intention is a quiet baseline.
            let snapshot = pile.snapshot().unwrap();
            let WaitFrameLoad::Ready(current) = load_wait_frame(
                &mut pile,
                &sources,
                snapshot,
                &mut None,
                &mut None,
                None,
                &habits::ConditionPlace::ambient(&fixture.path),
                "ready-first",
                Epoch::from_tai_seconds(100.0),
            )
            .await
            .unwrap() else {
                panic!("the initial frame must be fully readable")
            };
            assert!(current.habits.due.contains_key(&probe_id));
            assert_eq!(current.habits.next_cooldown_at, None);
            // Due and unreceipted, so reported. Under the old rule this
            // stayed silent because the intention was not addressed to this
            // persona -- which is exactly how a shared intention that fell due
            // unobserved was lost.
            assert!(
                render_due_habits_unreceipted(&current.habits, &nothing_presented(), anyone())
                    .is_some()
            );

            // A later selected frame has a missing body and a genuinely newer
            // Habit context. Its cooling row is absent from `current`, so a
            // sweep over that old context cannot correctly refresh this cache.
            let body_text = "ready after a Habit timer sweep";
            let mut remote = MemoryRepo::default();
            let body = remote
                .put::<blobencodings::UTF8String, _>(body_text.to_owned())
                .unwrap();
            let message = message::envelope_fragment(
                sender,
                persona,
                body,
                clock::point(Epoch::from_tai_seconds(110.0)).unwrap(),
                None,
                None,
            );
            let event = message.root().unwrap();
            pile.commit(sources.messages.source, &fixture.signer, message)
                .unwrap();
            let (cooling, cooling_id) =
                habits::habit_fragment("new-context", "every 20m", "later", None, &[], &[])
                    .unwrap();
            let (done, _) = habits::completion_fragment(
                cooling_id,
                clock::point(Epoch::from_tai_seconds(20.0)).unwrap(),
            )
            .unwrap();
            pile.commit(habit_source, &fixture.signer, cooling + done)
                .unwrap();
            // The older ready view predates the confirmed occurrence. Only the
            // newer pending frame can see its receipt.
            commit_habit_receipts(
                &mut pile,
                &fixture.node(),
                sources.presentations.source,
                persona,
                &[(probe_id, 0)],
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let selected = pile.snapshot().unwrap();
            let handle = Inline::new(body.raw);
            assert!(!selected.contains_blob(handle).unwrap());
            // Select exactly as load_wait_frame does, then inject a local-only
            // reader at its generic continuation seam. No network timing or
            // acquisition cancellation participates in this regression.
            let observation = observe_snapshot(selected.clone(), &sources).unwrap();
            let mut frame =
                PendingWaitFrame::awaiting_view(selected.clone(), PendingWaitReason::Payload);
            frame.observation = Some(observation);
            {
                let mut supply = Supply {
                    store: &mut pile,
                    handle,
                    requested: 0,
                };
                assert!(resume_wait_payloads(
                    &mut supply,
                    &mut frame,
                    &habits::ConditionPlace::ambient(&fixture.path),
                    "ready-first",
                    Epoch::from_tai_seconds(120.0),
                )
                .await
                .unwrap()
                .is_none());
                assert_eq!(supply.requested, 1);
            }
            assert_eq!(frame.missing.unwrap().handle, handle);
            assert_eq!(frame.persona, Some(persona));
            assert!(frame.habits.as_ref().unwrap().due.contains_key(&probe_id));
            assert_eq!(frame.habits.as_ref().unwrap().next_cooldown_at, Some(1220));
            let support = frame
                .observation
                .as_ref()
                .unwrap()
                .facts
                .messages
                .support()
                .clone();
            let mut pending = Some(frame);

            // The still-due shared habit is already presented. A different
            // occurrence first due at 1220 must remain in the text and claim.
            for prior_persona in [persona, sender] {
                let (swept, recipient, receipts) = sweep_wait_habits(
                    &current.observation,
                    prior_persona,
                    &mut pending,
                    &habits::ConditionPlace::ambient(&fixture.path),
                    1221,
                )
                .unwrap();
                let (rendered, due) =
                    render_habit_transitions(&current.habits, &swept, receipts, recipient).unwrap();
                assert_eq!(
                    due,
                    vec![(cooling_id, 1220)],
                    "only the newly due occurrence"
                );
                assert_eq!(recipient, persona);
                assert!(rendered.text.contains("new-context"));
                assert!(!rendered.text.contains("ready-first-probe"));
            }
            // The established wait's timer path observes Waiting and retains
            // that result in the *same newer* context before the body arrives.
            fs::remove_file(marker).unwrap();
            let (seen, _, _) = sweep_wait_habits(
                &current.observation,
                current.persona,
                &mut pending,
                &habits::ConditionPlace::ambient(&fixture.path),
                200,
            )
            .unwrap();
            assert!(!seen.due.contains_key(&probe_id));
            assert!(render_habit_transitions(
                &current.habits,
                &seen,
                &nothing_presented(),
                anyone()
            )
            .is_none());
            assert_eq!(fs::read(&evaluations).unwrap(), b"xxxxx");
            assert!(stored_presentations(&mut pile, &fixture.signer, persona).is_empty());

            pile.put::<blobencodings::UTF8String, _>(body_text.to_owned())
                .unwrap();
            let ready = {
                let mut supply = Supply {
                    store: &mut pile,
                    handle,
                    requested: 0,
                };
                let ready = resume_wait_payloads(
                    &mut supply,
                    pending.as_mut().unwrap(),
                    &habits::ConditionPlace::ambient(&fixture.path),
                    "ready-first",
                    Epoch::from_tai_seconds(300.0),
                )
                .await
                .unwrap()
                .expect("only the selected body was missing");
                assert_eq!(supply.requested, 1);
                ready
            };
            assert_eq!(ready.persona, persona);
            assert!(
                render_habit_transitions(&seen, &ready.habits, &nothing_presented(), anyone())
                    .is_none(),
                "Ready must not resurrect the Due result cached before the timer sweep"
            );
            assert_eq!(ready.habits, seen);
            assert_eq!(
                ready.habits.next_cooldown_at,
                Some(1220),
                "the refreshed cache must retain the newer selected Habit context"
            );
            assert_eq!(
                fs::read(evaluations).unwrap(),
                b"xxxxx",
                "a body retry runs no scripts"
            );
            assert!(!wait_storage_changed(&ready.watermark, &selected));
            assert_eq!(ready.observation.facts.messages.support(), &support);
            let News::Report { events, .. } = ready.news else {
                panic!("the newly resident body must produce its selected news")
            };
            assert_eq!(events, vec![event]);
            assert!(stored_presentations(&mut pile, &fixture.signer, persona).is_empty());
        });
        pile.close().unwrap();
    }

    #[test]
    fn a_shared_intention_due_at_arm_is_presented_once_and_the_body_still_carries_the_frame_into_ready(
    ) {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = test_block_on(OrientSources::open(
            &test_storage(),
            &mut pile,
            &fixture.node(),
            true,
        ))
        .unwrap();
        let cc = id(22);
        let sender = id(23);
        let (person, _, _) = relations::person_fragment(
            cc,
            crate::relations::ProfileInput {
                label: "cc".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        pile.commit(sources.relations.source, &fixture.signer, person)
            .unwrap();
        // A message whose body arrives only after the first timer sweep.
        let mut remote = MemoryRepo::default();
        let body = remote
            .put::<blobencodings::UTF8String, _>("arrives after the sweep".to_owned())
            .unwrap();
        pile.commit(
            sources.messages.source,
            &fixture.signer,
            message::envelope_fragment(
                sender,
                cc,
                body,
                clock::point(Epoch::from_tai_seconds(42.0)).unwrap(),
                None,
                None,
            ),
        )
        .unwrap();
        // A shared script intention that is due at arm and no longer due ten
        // seconds later. Due-ness is decided by receipt: the first watcher
        // presents it once, while the message body is still pending, and
        // receipts it; the rearmed watcher stays quiet about it and waits for
        // the body. Ten seconds, not two: the first read of an arm is budgeted
        // one poll interval and a loaded machine cuts it, so the window in
        // which the habits are first evaluated must hold many attempts.
        let marker = fixture.dir.join("due-marker");
        fs::write(&marker, b"").unwrap();
        let (probe, _) =
            habits::habit_fragment("probe", "when test -e due-marker", "probe", None, &[], &[])
                .unwrap();
        pile.commit(
            sources.habits.as_ref().unwrap().source,
            &fixture.signer,
            probe,
        )
        .unwrap();
        test_block_on(maintain_sources(&mut pile, &fixture.signer, &sources)).unwrap();

        let path = fixture.path.clone();
        let deliverer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(10));
            fs::remove_file(&marker).unwrap();
            std::thread::sleep(Duration::from_secs(50));
            let mut second = open_store(&path).unwrap();
            second
                .put::<blobencodings::UTF8String, _>("arrives after the sweep".to_owned())
                .unwrap();
            second.close().unwrap();
        });
        let first = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(80),
            Duration::from_millis(200),
        );
        assert!(
            first.contains("News: habit became due: probe"),
            "a shared intention due at arm is presented while the body is pending: {first}"
        );
        assert!(
            !first.contains("News: new message"),
            "the body had not landed yet: {first}"
        );
        let second = run_wait_for(
            &mut pile,
            &fixture,
            "cc",
            Duration::from_secs(80),
            Duration::from_millis(200),
        );
        deliverer.join().unwrap();
        assert!(
            second.contains("News: new message"),
            "the body must land within the wait: {second}"
        );
        // The occurrence presented at the first arm was receipted there; the
        // rearmed watcher's own arm, sweep and Ready never present it again.
        assert!(
            !second.contains("became due"),
            "a presented occurrence was shown again by a rearmed watcher: {second}"
        );
        pile.close().unwrap();
    }

    fn stored_presentations(
        pile: &mut FacultyStore,
        signer: &SigningKey,
        _persona: Id,
    ) -> BTreeSet<Id> {
        // Inspect committed receipt facts, not the asynchronously maintained
        // projection. Routing aliases share the signing zooid's source.
        let collection = ReceiptSource::register(pile, &NodeKey::Legacy(signer.clone()))
            .unwrap()
            .source;
        let snapshot = pile.snapshot().unwrap();
        let facts = snapshot
            .collection(collection)
            .unwrap()
            .view::<TribleSet>()
            .unwrap();
        find!(event: Id, pattern!(&facts, [{ presentation::event: ?event }])).collect()
    }

    #[test]
    fn facts_do_not_cross_source_boundaries() {
        let person = entity! { metadata::tag: &KIND_PERSON_ID };
        let person_id = person.root().unwrap();
        let message_source = archive(person.facts());
        let relations_source = archive(&TribleSet::new());

        assert_eq!(person_anchors(&message_source), BTreeSet::from([person_id]));
        assert!(person_anchors(&relations_source).is_empty());
    }

    /// The status register's attachments may lag the facts' -- the facts
    /// attached a commit the register has not -- and a read still answers
    /// only for its stored status cover. Pending updates need explicit host
    /// upkeep. An observation taken earlier keeps its own answer.
    #[test]
    fn a_status_register_keeps_stored_winners_until_explicit_upkeep() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let goal = id(46);
            let unseen_goal = id(47);
            let initial = goals::status_fragment(
                goal,
                "todo",
                None,
                clock::point(Epoch::from_tai_seconds(1.0)).unwrap(),
            )
            .unwrap();
            let initial_id = initial.root().unwrap();
            pile.commit(sources.goals.source, &fixture.signer, initial)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let watermark = pile.snapshot().unwrap();
            let observation = observe_snapshot(watermark, &sources).unwrap();

            let next = goals::status_fragment(
                goal,
                "done",
                None,
                clock::point(Epoch::from_tai_seconds(2.0)).unwrap(),
            )
            .unwrap();
            let next_id = next.root().unwrap();
            let unseen = goals::status_fragment(
                unseen_goal,
                "doing",
                None,
                clock::point(Epoch::from_tai_seconds(3.0)).unwrap(),
            )
            .unwrap();
            let unseen_id = unseen.root().unwrap();
            pile.commit(sources.goals.source, &fixture.signer, next + unseen)
                .unwrap();
            drop(
                pile.maintain_attached(sources.goals.succinct, &fixture.signer)
                    .await
                    .unwrap(),
            );
            let snapshot = pile
                .maintain_attached(sources.goals.rank9, &fixture.signer)
                .await
                .unwrap();
            let lagging = observe_sources(snapshot, &sources).unwrap();
            // Facts are current, while the stored status register is not.
            let status = lagging.snapshot.attached(sources.goals_status).unwrap();
            assert_eq!(status.residual().len(), 1);
            drop(status);
            let query = lagging.query(&lagging.snapshot);
            assert_eq!(
                latest_goal_status(&query.goals(), goal).unwrap().unwrap().0,
                initial_id
            );
            assert!(latest_goal_status(&query.goals(), unseen_goal)
                .unwrap()
                .is_none());

            let ready = pile
                .maintain_attached(sources.goals_status, &fixture.signer)
                .await
                .unwrap();
            let advanced = observe_sources(ready, &sources).unwrap();
            let query = advanced.query(&advanced.snapshot);
            assert_eq!(
                latest_goal_status(&query.goals(), goal).unwrap().unwrap().0,
                next_id
            );
            assert_eq!(
                latest_goal_status(&query.goals(), unseen_goal)
                    .unwrap()
                    .unwrap()
                    .0,
                unseen_id
            );
            let frozen = lagging.query(&lagging.snapshot);
            assert_eq!(
                latest_goal_status(&frozen.goals(), goal)
                    .unwrap()
                    .unwrap()
                    .0,
                initial_id
            );
            assert!(latest_goal_status(&frozen.goals(), unseen_goal)
                .unwrap()
                .is_none());
            assert_eq!(
                latest_goal_status(&observation.query(&observation.snapshot).goals(), goal)
                    .unwrap()
                    .unwrap()
                    .0,
                initial_id,
            );
            pile.close().unwrap();
        });
    }

    /// A goal whose winning status text never arrived cannot be placed in
    /// Doing or Todo. It is named in the Goals section instead of failing
    /// the section (and with it the whole wake).
    #[test]
    fn a_goal_whose_status_text_cannot_be_read_is_named_not_fatal() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let at = |seconds| clock::point(Epoch::from_tai_seconds(seconds)).unwrap();
            let (readable, readable_id) =
                goals::goal_fragment("readable goal", Vec::new(), None, at(1.0)).unwrap();
            let (unread, unread_id) =
                goals::goal_fragment("unread goal", Vec::new(), None, at(1.0)).unwrap();
            let readable_status =
                goals::status_fragment(readable_id, "doing", None, at(2.0)).unwrap();
            // Only the status text's bytes are missing; the event is here.
            // (A different status than the readable goal's, whose identical
            // text blob would otherwise supply it.)
            let (_, facts, metafacts, _) = goals::status_fragment(unread_id, "todo", None, at(2.0))
                .unwrap()
                .into_parts();
            let unread_status = Fragment::from_parts(
                facts,
                metafacts,
                triblespace::core::blob::MemoryBlobStore::new(),
            );
            pile.commit(
                sources.goals.source,
                &fixture.signer,
                readable + unread + readable_status + unread_status,
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_snapshot(pile.snapshot().unwrap(), &sources).unwrap();
            let query = observation.query(&observation.snapshot);
            // Strict, the section refuses; presentable, it names the goal.
            assert!(render_native_goals_goals(&query.goals(), 5, 5, &|_| None).is_err());
            let (goals, _) = render_native_goals_goals(&query.goals(), 5, 5, &|error| {
                Some(format!("{error:#}"))
            })
            .unwrap();
            assert!(goals.contains("readable goal"), "{goals}");
            assert!(!goals.contains("unread goal"), "{goals}");
            assert!(
                goals.lines().any(|line| line.contains(&fmt_id(unread_id))
                    && line.contains("status not readable")),
                "{goals}"
            );
            pile.close().unwrap();
        });
    }

    /// A goal whose tag names are all cold surfaces every one of them in one
    /// pass, so a presentable read acquires them together instead of
    /// rendering once per tag.
    #[test]
    fn every_unreadable_tag_of_a_goal_surfaces_in_one_pass() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let at = clock::point(Epoch::from_tai_seconds(1.0)).unwrap();
            let (goal, goal_id) = goals::goal_fragment(
                "cold tags",
                vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()],
                None,
                at,
            )
            .unwrap();
            // The title stays readable; only the tag names are missing.
            let (_, facts, metafacts, blobs) = goal.into_parts();
            let mut kept = triblespace::core::blob::MemoryBlobStore::new();
            let title: Vec<_> = find!(
                handle: goals::TextHandle,
                pattern!(&facts, [{ goal_id @ board::title: ?handle }])
            )
            .collect();
            use triblespace::core::repo::{BlobStore as _, BlobStorePut as _};
            let mut blobs = blobs;
            let reader = blobs.snapshot().unwrap();
            let bytes: Bytes = reader
                .get(
                    Inline::<inlineencodings::Handle<blobencodings::UnknownBlob>>::new(
                        title[0].raw,
                    ),
                )
                .unwrap();
            kept.put::<blobencodings::UnknownBlob, _>(bytes).unwrap();
            pile.commit(
                sources.goals.source,
                &fixture.signer,
                Fragment::from_parts(facts, metafacts, kept),
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_snapshot(pile.snapshot().unwrap(), &sources).unwrap();
            let query = observation.query(&observation.snapshot);
            let calls = std::cell::Cell::new(0);
            let (goals, _) = render_native_goals_goals(&query.goals(), 5, 5, &|error| {
                calls.set(calls.get() + 1);
                Some(format!("{error:#}"))
            })
            .unwrap();
            assert!(goals.contains("cold tags"), "{goals}");
            assert_eq!(calls.get(), 3, "{goals}");
            pile.close().unwrap();
        });
    }

    /// Horizons are the not-done goals tagged `horizon`, the one that has gone
    /// longest without a status event or note first; the `horizon` tag itself
    /// is not repeated on the row, and with none the section is empty.
    #[test]
    fn horizons_order_by_last_movement_and_omit_done_ones() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let at = |seconds: f64| clock::point(Epoch::from_tai_seconds(seconds)).unwrap();
            let goal = |title: &str, tags: &[&str], seconds: f64| {
                goals::goal_fragment(
                    title,
                    tags.iter().map(|tag| (*tag).to_owned()).collect(),
                    None,
                    at(seconds),
                )
                .unwrap()
            };
            // Nothing tagged yet: no section, not even a header.
            let (plain, plain_id) = goal("ordinary goal", &["topic"], 1.0);
            pile.commit(sources.goals.source, &fixture.signer, plain)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_snapshot(pile.snapshot().unwrap(), &sources).unwrap();
            let query = observation.query(&observation.snapshot);
            assert_eq!(
                render_native_horizons(&query.goals(), &|_| None).unwrap(),
                ""
            );

            // Created first, but a note moved it last.
            let (noted, noted_id) = goal("noted horizon", &["horizon", "owner-a"], 2.0);
            let (note, _) = goals::note_fragment(
                noted_id,
                "a step".to_owned(),
                vec![],
                vec![],
                vec![],
                None,
                at(500.0),
            )
            .unwrap();
            // Created later, moved by a status event in between.
            let (moved, moved_id) = goal("moved horizon", &["horizon"], 3.0);
            let moved_status = goals::status_fragment(moved_id, "doing", None, at(100.0)).unwrap();
            // Finished: never shown, however long ago it moved.
            let (done, done_id) = goal("done horizon", &["horizon"], 4.0);
            let done_status = goals::status_fragment(done_id, "done", None, at(50.0)).unwrap();
            pile.commit(
                sources.goals.source,
                &fixture.signer,
                noted
                    + note
                    + goals::status_fragment(noted_id, "todo", None, at(2.0)).unwrap()
                    + moved
                    + moved_status
                    + done
                    + goals::status_fragment(done_id, "todo", None, at(4.0)).unwrap()
                    + done_status
                    + goals::status_fragment(plain_id, "doing", None, at(600.0)).unwrap(),
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_snapshot(pile.snapshot().unwrap(), &sources).unwrap();
            let query = observation.query(&observation.snapshot);
            let horizons = render_native_horizons(&query.goals(), &|_| None).unwrap();
            let lines: Vec<&str> = horizons.lines().collect();
            assert_eq!(lines.len(), 4, "{horizons}");
            assert_eq!(lines[0], "Horizons (2, longest unmoved first):");
            assert!(
                lines[1].starts_with(&format!(
                    "- [{}] moved horizon — last moved ",
                    fmt_id(moved_id)
                )),
                "{horizons}"
            );
            assert!(
                lines[2].starts_with(&format!(
                    "- [{}] noted horizon #owner-a — last moved ",
                    fmt_id(noted_id)
                )),
                "{horizons}"
            );
            assert!(lines[3].starts_with("    newest note ("), "{horizons}");
            assert!(lines[3].ends_with("): a step"), "{horizons}");
            assert!(lines[1].ends_with(" days ago"), "{horizons}");
            assert!(!horizons.contains("done horizon"), "{horizons}");
            assert!(!horizons.contains("ordinary goal"), "{horizons}");
            assert!(!horizons.contains("#horizon"), "{horizons}");
            pile.close().unwrap();
        });
    }

    /// Each horizon row is followed by its newest note's first line with the
    /// note's date, so the wake shows where a horizon stands; a horizon with no
    /// notes gets no extra line, and a long first line is cut.
    #[test]
    fn horizons_show_each_newest_note_first_line() {
        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let day = |y: i32, m: u8, d: u8| {
                clock::point(Epoch::from_gregorian_utc_at_midnight(y, m, d)).unwrap()
            };
            let goal = |title: &str, created| {
                goals::goal_fragment(title, vec!["horizon".to_owned()], None, created).unwrap()
            };
            let note = |goal: Id, body: &str, at| {
                goals::note_fragment(goal, body.to_owned(), vec![], vec![], vec![], None, at)
                    .unwrap()
                    .0
            };
            let (reading, reading_id) = goal("reading horizon", day(2026, 11, 1));
            let (quiet, quiet_id) = goal("quiet horizon", day(2026, 11, 2));
            let (long, long_id) = goal("long horizon", day(2026, 11, 3));
            let long_line = "x".repeat(300);
            pile.commit(
                sources.goals.source,
                &fixture.signer,
                reading
                    + note(
                        reading_id,
                        "Read poem one; next is poem two.",
                        day(2026, 12, 1),
                    )
                    + note(
                        reading_id,
                        "\nRead \"David singt vor Saul\"; next is \"Josuas Landtag\".\nmore detail",
                        day(2026, 12, 3),
                    )
                    + quiet
                    + long
                    + note(long_id, &long_line, day(2026, 11, 20)),
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_snapshot(pile.snapshot().unwrap(), &sources).unwrap();
            let query = observation.query(&observation.snapshot);
            let horizons = render_native_horizons(&query.goals(), &|_| None).unwrap();
            let lines: Vec<&str> = horizons.lines().collect();
            let after = |id: Id| {
                let at = lines
                    .iter()
                    .position(|line| line.starts_with(&format!("- [{}]", fmt_id(id))))
                    .unwrap_or_else(|| panic!("{horizons}"));
                lines.get(at + 1).copied()
            };
            assert_eq!(
                after(reading_id),
                Some(
                    "    newest note (3 Dec 2026): Read \"David singt vor Saul\"; next is \"Josuas Landtag\"."
                ),
                "{horizons}"
            );
            assert!(!horizons.contains("poem one"), "{horizons}");
            assert!(!horizons.contains("more detail"), "{horizons}");
            assert!(
                after(quiet_id).is_none_or(|line| line.starts_with("- [")),
                "{horizons}"
            );
            assert_eq!(
                after(long_id),
                Some(format!("    newest note (20 Nov 2026): {}…", "x".repeat(160)).as_str()),
                "{horizons}"
            );
            pile.close().unwrap();
        });
    }

    #[test]
    fn moved_ago_reads_days_then_hours() {
        let hour = 60 * 60 * 1_000_000_000_i128;
        let now = 1_000 * 24 * hour;
        assert_eq!(
            moved_ago(now, Some(now - 3 * 24 * hour - hour)),
            "last moved 3 days ago"
        );
        assert_eq!(
            moved_ago(now, Some(now - 24 * hour)),
            "last moved 1 day ago"
        );
        assert_eq!(
            moved_ago(now, Some(now - 5 * hour)),
            "last moved 5 hours ago"
        );
        assert_eq!(moved_ago(now, Some(now - hour)), "last moved 1 hour ago");
        assert_eq!(
            moved_ago(now, Some(now - 1)),
            "last moved less than an hour ago"
        );
        assert_eq!(moved_ago(now, None), "last moved: no readable time");
    }

    #[test]
    fn wait_selects_resident_targets_and_preserves_polling_watermark() {
        test_block_on(wait_selects_resident_targets_and_preserves_polling_watermark_async())
    }

    async fn wait_selects_resident_targets_and_preserves_polling_watermark_async() {
        use triblespace::core::repo::WantRead;

        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
            .await
            .unwrap();
        let persona = id(42);
        let profile = crate::relations::ProfileInput {
            label: "test-persona".to_owned(),
            ..Default::default()
        };
        let (person, _, _) = relations::person_fragment(persona, profile).unwrap();
        pile.commit(sources.relations.source, &fixture.signer, person)
            .unwrap();
        sources
            .relations
            .maintain(&mut pile, &fixture.signer)
            .await
            .unwrap();
        let watermark = pile.snapshot().unwrap();
        let expected_support = watermark
            .attached(sources.messages.rank9)
            .unwrap()
            .support()
            .clone();

        // This commit arrives after the wait watermark was frozen. Another
        // maintainer also realizes that newer support before this reader runs.
        // The selected view must still belong to the supplied snapshot. A new
        // polling sample will see the externally produced target progress.
        let message_collection = sources.messages.source;
        pile.commit(
            message_collection,
            &fixture.signer,
            entity! { metadata::tag: &KIND_MESSAGE_ID },
        )
        .unwrap();
        drop(
            pile.maintain_attached(sources.messages.succinct, &fixture.signer)
                .await
                .unwrap(),
        );
        drop(
            pile.maintain_attached(sources.messages.rank9, &fixture.signer)
                .await
                .unwrap(),
        );
        let attempt = load_wait_frame(
            &mut pile,
            &sources,
            watermark.clone(),
            &mut None,
            &mut None,
            None,
            &habits::ConditionPlace::ambient(&fixture.path),
            "test-persona",
            Epoch::from_tai_seconds(42.0),
        )
        .await
        .unwrap();
        let WaitFrameLoad::Ready(frame) = attempt else {
            panic!("resident persona payload unexpectedly pending")
        };

        let resident_after = frame
            .observation
            .snapshot
            .attached(sources.messages.rank9)
            .unwrap();
        assert_eq!(
            frame.observation.facts.messages.support(),
            &expected_support,
            "later target progress cannot alter the selected immutable snapshot",
        );
        assert_eq!(
            frame.observation.facts.messages.support(),
            resident_after.support(),
            "the selected view must be the resident target at the observation snapshot",
        );
        assert_eq!(frame.observation.facts.messages.view().iter().count(), 0);
        assert!(frame.observation.snapshot.wants().unwrap().next().is_none());
        assert!(
            frame.watermark.changes_since(&watermark).is_empty()
                && watermark.changes_since(&frame.watermark).is_empty(),
            "the production wait frame must retain the exact input watermark",
        );
        assert!(
            frame
                .observation
                .snapshot
                .changes_since(&frame.watermark)
                .is_empty(),
            "passive attachment must use the exact polling snapshot",
        );
        let sampled = pile.snapshot().unwrap();
        assert!(wait_storage_changed(&sampled, &frame.watermark));
        let WaitFrameLoad::Ready(next) = load_wait_frame(
            &mut pile,
            &sources,
            sampled,
            &mut None,
            &mut None,
            None,
            &habits::ConditionPlace::ambient(&fixture.path),
            "test-persona",
            Epoch::from_tai_seconds(42.0),
        )
        .await
        .unwrap() else {
            panic!("externally maintained target must be readable")
        };
        assert_eq!(next.observation.facts.messages.view().iter().count(), 1);
        assert_ne!(next.observation.facts.messages.support(), &expected_support);
        pile.close().unwrap();
    }

    #[test]
    fn tags_are_normalized_for_display() {
        assert_eq!(
            render_tags(&[
                "review".to_owned(),
                "#urgent".to_owned(),
                "review".to_owned(),
            ]),
            " #urgent #review"
        );
    }

    #[test]
    fn message_recovery_classifies_the_whole_selected_batch() {
        let mut view = AttentionView::default();
        assert!(!view.messages_only());
        view.insert(test_message_event(id(1)));
        view.insert(test_message_event(id(2)));
        assert!(view.messages_only());
        view.insert(AttentionEvent::Discord(id(3)));
        assert!(!view.messages_only());
        assert!(view.pending(&presented([id(3)]), anyone()).messages_only());
    }

    #[test]
    fn projected_receipt_ids_are_subtracted_from_attention() {
        let first = id(1);
        let second = id(2);
        let mut view = AttentionView::default();
        view.insert(test_message_event(first));
        view.insert(AttentionEvent::Mail(second));

        let presented = presented([first]);
        assert_eq!(
            view.pending(&presented, anyone()).ids().collect::<Vec<_>>(),
            vec![second]
        );
    }

    #[test]
    fn duration_wait_target_is_parsed_without_wall_clock_state() {
        let duration = parse_wait_target(Some(&WaitTarget::For {
            duration: "1500ms".to_owned(),
        }))
        .unwrap();
        assert_eq!(duration, Some(Duration::from_millis(1500)));
    }

    #[test]
    fn a_missing_selected_payload_is_pending() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let handle = Inline::<inlineencodings::Handle<blobencodings::UTF8String>>::new([42; 32]);

        let error = read_utf8(&snapshot, handle, "selected test body").unwrap_err();
        assert!(is_payload_pending(&error));
        assert_eq!(
            error.downcast_ref::<MissingBlob>().unwrap().handle.raw,
            handle.raw,
        );
        assert!(!pile.snapshot().unwrap().contains_blob(handle).unwrap());
        pile.close().unwrap();
    }

    #[test]
    fn news_acquires_only_its_selected_body_before_presenting_frozen_events() {
        use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
        use triblespace::core::repo::WantRead;

        struct Supply {
            store: FacultyStore,
            source: Collection<blobencodings::SimpleArchive>,
            succinct: Collection<SuccinctArchiveBlob>,
            rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
            signer: SigningKey,
            handle: Inline<inlineencodings::Handle<blobencodings::UnknownBlob>>,
            bytes: Bytes,
            available: bool,
            requested: Vec<Inline<inlineencodings::Handle<blobencodings::UnknownBlob>>>,
        }

        impl SnapshotSource for Supply {
            type Snapshot = FacultySnapshot;
            type SnapshotError = <FacultyStore as SnapshotSource>::SnapshotError;

            fn snapshot(&mut self) -> std::result::Result<Self::Snapshot, Self::SnapshotError> {
                self.store.snapshot()
            }
        }

        impl AsyncBlobStoreAcquire for Supply {
            type AcquireError = io::Error;

            async fn acquire(
                &mut self,
                handle: Inline<inlineencodings::Handle<blobencodings::UnknownBlob>>,
            ) -> std::result::Result<Option<Bytes>, Self::AcquireError> {
                self.requested.push(handle);
                assert_eq!(handle, self.handle, "an unrelated body must stay cold");
                if !self.available {
                    return Ok(None);
                }
                let cached = self
                    .store
                    .put::<blobencodings::UnknownBlob, _>(self.bytes.clone())
                    .unwrap();
                assert_eq!(cached, handle);
                // Acquiring bytes races with an unrelated authoritative append
                // and its maintenance. The render must retain its chosen view
                // even though a newer target is now resident in the reader.
                self.store
                    .commit(
                        self.source,
                        &self.signer,
                        entity! { metadata::tag: &KIND_MESSAGE_ID },
                    )
                    .unwrap();
                drop(
                    self.store
                        .maintain_attached(self.succinct, &self.signer)
                        .await
                        .unwrap(),
                );
                drop(
                    self.store
                        .maintain_attached(self.rank9, &self.signer)
                        .await
                        .unwrap(),
                );
                Ok(Some(self.bytes.clone()))
            }
        }

        test_block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();
            let persona = id(43);
            let sender = id(44);
            let (person, _, _) = relations::person_fragment(
                persona,
                relations::ProfileInput {
                    label: "lazy-reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, person)
                .unwrap();

            let mut remote = MemoryRepo::default();
            let bytes: Bytes = Vec::from("newly synced message body").into();
            let body = remote
                .put::<blobencodings::UTF8String, _>("newly synced message body".to_owned())
                .unwrap();
            let unrelated = remote
                .put::<blobencodings::UTF8String, _>("not addressed to this reader".to_owned())
                .unwrap();
            let instant = Epoch::from_tai_seconds(42.0);
            let envelope = message::envelope_fragment(
                sender,
                persona,
                body,
                clock::point(instant).unwrap(),
                None,
                None,
            );
            let event = envelope.root().unwrap();
            pile.commit(sources.messages.source, &fixture.signer, envelope)
                .unwrap();
            pile.commit(
                sources.messages.source,
                &fixture.signer,
                message::envelope_fragment(
                    sender,
                    id(45),
                    unrelated,
                    clock::point(instant).unwrap(),
                    None,
                    None,
                ),
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let watermark = pile.snapshot().unwrap();
            let observation = observe_snapshot(watermark.clone(), &sources).unwrap();
            let support = observation.facts.messages.support().clone();
            let handle = Inline::new(body.raw);
            let mut supply = Supply {
                store: pile,
                source: sources.messages.source,
                succinct: sources.messages.succinct,
                rank9: sources.messages.rank9,
                signer: fixture.signer.clone(),
                handle,
                bytes,
                available: false,
                requested: Vec::new(),
            };

            let frozen = observation.snapshot.clone();
            let mut pending =
                PendingWaitFrame::awaiting_view(watermark.clone(), PendingWaitReason::Payload);
            pending.observation = Some(observation);
            assert!(resume_wait_payloads(
                &mut supply,
                &mut pending,
                &habits::ConditionPlace::ambient(&fixture.path),
                "lazy-reader",
                instant,
            )
            .await
            .unwrap()
            .is_none());
            assert_eq!(pending.reason, PendingWaitReason::Payload);
            assert_eq!(pending.missing.unwrap().handle, handle);
            assert!(stored_presentations(&mut supply.store, &fixture.signer, persona).is_empty());

            let before_provider = supply.snapshot().unwrap();
            assert!(!wait_storage_changed(&before_provider, &pending.watermark));
            supply.available = true;
            assert!(!wait_storage_changed(
                &supply.snapshot().unwrap(),
                &before_provider
            ));
            let frame = resume_wait_payloads(
                &mut supply,
                &mut pending,
                &habits::ConditionPlace::ambient(&fixture.path),
                "lazy-reader",
                instant,
            )
            .await
            .unwrap()
            .expect("a provider-only change must complete the selected read");
            let reader = &frame.observation.snapshot;
            let news = frame.news;
            assert_eq!(frame.persona, persona);
            assert!(!wait_storage_changed(&frame.watermark, &watermark));
            assert_eq!(
                sources
                    .observations
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(supply.requested, [handle, handle]);
            assert!(!frozen.contains_blob(handle).unwrap());
            assert!(!reader.contains_blob(unrelated).unwrap());
            assert_eq!(frame.observation.facts.messages.support(), &support);
            assert_ne!(reader.attached(supply.rank9).unwrap().support(), &support);
            assert!(reader.wants().unwrap().next().is_none());
            let News::Report { text, events, .. } = &news else {
                panic!("the acquired body must make the selected message readable")
            };
            assert!(text.contains("newly synced message body"));
            assert_eq!(events, &[event]);
            assert!(stored_presentations(&mut supply.store, &fixture.signer, persona).is_empty());

            let mut output = Vec::new();
            apply_news_to_writer(
                &mut supply.store,
                &fixture.signer,
                persona,
                false,
                &news,
                "",
                &mut output,
            )
            .unwrap();
            assert!(String::from_utf8(output)
                .unwrap()
                .contains("newly synced message body"));
            assert_eq!(
                stored_presentations(&mut supply.store, &fixture.signer, persona),
                BTreeSet::from([event]),
            );
            supply.store.close().unwrap();
        });
    }

    #[test]
    fn a_missing_persona_preserves_the_wait_watermark() {
        test_block_on(a_missing_persona_preserves_the_wait_watermark_async())
    }

    async fn a_missing_persona_preserves_the_wait_watermark_async() {
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
            .await
            .unwrap();
        let watermark = pile.snapshot().unwrap();

        let attempt = load_wait_frame(
            &mut pile,
            &sources,
            watermark.clone(),
            &mut None,
            &mut None,
            None,
            &habits::ConditionPlace::ambient(&fixture.path),
            "not-yet-resident",
            Epoch::from_tai_seconds(42.0),
        )
        .await
        .unwrap();
        let WaitFrameLoad::Pending(pending) = attempt else {
            panic!("an absent persona unexpectedly produced a readable wait frame")
        };
        assert_eq!(pending.reason, PendingWaitReason::PersonaSelection);
        assert!(
            pending.watermark.changes_since(&watermark).is_empty()
                && watermark.changes_since(&pending.watermark).is_empty(),
            "a pending production frame must preserve its input watermark",
        );
        pile.close().unwrap();
    }

    #[test]
    fn report_is_written_before_its_flush_barrier() {
        #[derive(Default)]
        struct Writer {
            bytes: Vec<u8>,
            flushed: bool,
        }

        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(!self.flushed);
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                assert_eq!(self.bytes, b"complete");
                self.flushed = true;
                Ok(())
            }
        }

        let mut writer = Writer::default();
        write_report_to_writer(&mut writer, "complete", "test report").unwrap();
        assert!(writer.flushed);
    }

    #[test]
    fn presented_timestamp_follows_acceptance_and_observer_uses_owned_store() {
        use super::super::delivery::DeliveryNotice;
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = ReceiptSource::register(&mut pile, &fixture.node())
            .unwrap()
            .source;
        let event = id(4);
        let news = News::Report {
            messages_only: false,
            recipient: anyone(),
            text: "frozen report\n".to_owned(),
            stream: "frozen report\n".to_owned(),
            events: vec![event],
        };
        let accepted_at = std::cell::Cell::new(0i128);
        let mut notices = Vec::new();
        let mut emit = |_| {
            std::thread::sleep(Duration::from_millis(2));
            accepted_at.set(clock::tai_nanoseconds_now()?);
            Ok(())
        };
        pollster::block_on(apply_prepared_news(
            &mut pile,
            &fixture.node(),
            collection,
            false,
            &news,
            "",
            NewsForm::Report,
            &mut Out::new(&mut emit),
            &mut |owned, _, notice| {
                assert!(stored_presentations(owned, &fixture.signer, id(3)).is_empty());
                notices.push(notice);
            },
        ))
        .unwrap();
        assert_eq!(notices, [DeliveryNotice::Accepted]);
        let snapshot = pile.snapshot().unwrap();
        let facts = snapshot
            .collection(collection)
            .unwrap()
            .view::<TribleSet>()
            .unwrap();
        let stamps: Vec<IntervalValue> = find!(
            at: IntervalValue,
            pattern!(&facts, [{ presentation::event: &event, metadata::created_at: ?at }])
        )
        .collect();
        assert_eq!(stamps.len(), 1);
        assert!(interval_key(stamps[0]).unwrap() >= accepted_at.get());
        drop(facts);
        drop(snapshot);
        pile.close().unwrap();
    }

    #[test]
    fn deadline_with_pending_report_has_no_presented_receipt_or_acceptance() {
        use super::super::delivery::{
            DeliveryDeadline, DeliveryNotice, KnownNotSubmitted, RetryPolicy,
        };
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let collection = ReceiptSource::register(&mut pile, &fixture.node())
            .unwrap()
            .source;
        let news = News::Report {
            messages_only: false,
            recipient: anyone(),
            text: "fixed\n".to_owned(),
            stream: "fixed\n".to_owned(),
            events: vec![id(4)],
        };
        let mut notices = Vec::new();
        let mut emit = |_| {
            RetryPolicy::new(true, Some(Instant::now() + Duration::from_millis(5)))
                .observed(Err(KnownNotSubmitted.into()))
        };
        let error = runtime()
            .unwrap()
            .block_on(apply_prepared_news(
                &mut pile,
                &fixture.node(),
                collection,
                false,
                &news,
                "",
                NewsForm::Report,
                &mut Out::new(&mut emit),
                &mut |_, _, notice| notices.push(notice),
            ))
            .unwrap_err();
        assert!(error.is::<DeliveryDeadline>());
        assert!(matches!(notices.as_slice(), [DeliveryNotice::Retry(_)]));
        assert!(stored_presentations(&mut pile, &fixture.signer, id(3)).is_empty());
        pile.close().unwrap();
    }

    #[test]
    fn failed_flush_is_retryable_and_cannot_present() {
        struct FailingFlush(Vec<u8>);

        impl Write for FailingFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("injected flush failure"))
            }
        }

        let fixture = TestPile::new();
        let persona = id(3);
        let event = id(4);
        let news = News::Report {
            messages_only: false,
            recipient: persona,
            text: "News: retry me\n".to_owned(),
            stream: "News: retry me\n".to_owned(),
            events: vec![event],
        };
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let error = apply_news_to_writer(
            &mut pile,
            &fixture.signer,
            persona,
            false,
            &news,
            "",
            &mut FailingFlush(Vec::new()),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("injected flush failure"));
        assert!(stored_presentations(&mut pile, &fixture.signer, persona).is_empty());

        let mut output = Vec::new();
        apply_news_to_writer(
            &mut pile,
            &fixture.signer,
            persona,
            false,
            &news,
            "",
            &mut output,
        )
        .unwrap();
        assert_eq!(output, b"News: retry me\n");
        assert_eq!(
            stored_presentations(&mut pile, &fixture.signer, persona),
            BTreeSet::from([event])
        );
        pile.close().unwrap();
    }

    #[test]
    fn peek_reports_without_presenting() {
        let fixture = TestPile::new();
        let persona = id(5);
        let event = id(6);
        let news = News::Report {
            messages_only: false,
            recipient: persona,
            text: "News: peek\n".to_owned(),
            stream: "News: peek\n".to_owned(),
            events: vec![event],
        };
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let mut output = Vec::new();
        apply_news_to_writer(
            &mut pile,
            &fixture.signer,
            persona,
            true,
            &news,
            "",
            &mut output,
        )
        .unwrap();

        assert_eq!(output, b"News: peek\n");
        assert!(stored_presentations(&mut pile, &fixture.signer, persona).is_empty());
        pile.close().unwrap();
    }

    /// A Message foundation stranded on another host: the
    /// observation answers over what is here and names it; news is the
    /// resident message only, and receipting that news cannot suppress the
    /// stranded one. The unread handle is in the observation's read-set, so
    /// the arrival of its bytes alone makes the observation stale, and the
    /// next observation presents exactly the message that was away.
    #[test]
    fn a_stranded_message_is_news_when_its_bytes_arrive_not_suppressed() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(92);
            let author_id = id(93);
            for (person, label) in [(reader_id, "reader"), (author_id, "author")] {
                let (profile, _, _) = relations::person_fragment(
                    person,
                    relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
                pile.commit(sources.relations.source, &fixture.signer, profile)
                    .unwrap();
            }
            let moment = |seconds: f64| clock::point(Epoch::from_tai_seconds(seconds)).unwrap();
            let (here, here_id) = message::message_fragment(
                author_id,
                &message::Recipient::Person(reader_id),
                "the message that is here",
                moment(1.0),
            );
            pile.commit(sources.messages.source, &fixture.signer, here)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let away_body = "the message that is away";
            let (away, away_id) = message::message_fragment(
                author_id,
                &message::Recipient::Person(reader_id),
                away_body,
                moment(2.0),
            );
            let away_facts = away.facts().clone();
            let stranded = crate::storage::residual_fixture::strand(
                &mut pile,
                sources.messages.source,
                &fixture.signer,
                away,
            )
            .unwrap();
            let stranded_hex = hex::encode(stranded.raw);

            let observation = observe_current_sources_acquiring(&mut pile, &sources)
                .await
                .unwrap();
            assert!(
                observation
                    .notes
                    .iter()
                    .any(|note| note.contains(&stranded_hex)),
                "{:?}",
                observation.notes
            );
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { events, .. } = news else {
                panic!("the resident message is news");
            };
            assert!(events.contains(&here_id), "{events:?}");
            assert!(!events.contains(&away_id), "{events:?}");
            // Nothing else changes: the partial observation stays current.
            assert!(observation.is_current(&pile.snapshot().unwrap()));

            // Its bytes arrive, and nothing else: the observation is stale.
            let arrived = pile.put::<SimpleArchive, _>(away_facts).unwrap();
            assert_eq!(
                arrived, stranded,
                "the arriving bytes are the stranded foundation"
            );
            pile.put::<blobencodings::UTF8String, _>(away_body.to_owned())
                .unwrap();
            assert!(!observation.is_current(&pile.snapshot().unwrap()));

            // What the reader was shown is receipted, as a consuming poll
            // does; the stranded message was never shown, so never receipted.
            save_test_presentations(&mut pile, &fixture.signer, events.iter().copied()).unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources_acquiring(&mut pile, &sources)
                .await
                .unwrap();
            assert!(observation.notes.is_empty(), "{:?}", observation.notes);
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { events, text, .. } = news else {
                panic!("the message that was away is news once it is here");
            };
            assert_eq!(events, vec![away_id], "{text}");
            assert!(text.contains(away_body), "{text}");
            pile.close().unwrap();
        });
    }

    #[test]
    fn baseline_is_exactly_the_current_attention_set() {
        let fixture = TestPile::new();
        let persona = id(7);
        let first = id(8);
        let second = id(9);
        let mut view = AttentionView::default();
        view.insert(test_message_event(first));
        view.insert(AttentionEvent::Mail(second));
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();

        save_test_presentations(&mut pile, &fixture.signer, view.ids()).unwrap();
        let presented = stored_presentations(&mut pile, &fixture.signer, persona);
        assert_eq!(presented, BTreeSet::from([first, second]));
        let projected = super::tests::presented(presented);
        assert!(view.pending(&projected, anyone()).is_empty());
        pile.close().unwrap();
    }

    #[test]
    fn becoming_relevant_late_does_not_retroactively_present_an_event() {
        let event = id(10);
        let initial = AttentionView::default();
        let presented = presented(initial.ids());

        let mut later = AttentionView::default();
        later.insert(AttentionEvent::Note {
            note: event,
            goal: id(11),
            mention: false,
        });
        assert_eq!(
            later
                .pending(&presented, anyone())
                .ids()
                .collect::<Vec<_>>(),
            vec![event]
        );
    }

    /// A News line carries what the reader has to act on, not the identifier
    /// they would otherwise have to look up: a note names its goal, its author
    /// and one bounded line of its body, and a status move names both lanes.
    #[test]
    fn news_names_goals_authors_and_both_lanes_instead_of_bare_ids() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(90);
            let author_id = id(91);
            for (person, label) in [(reader_id, "cc"), (author_id, "astra")] {
                let (profile, _, _) = relations::person_fragment(
                    person,
                    relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
                pile.commit(sources.relations.source, &fixture.signer, profile)
                    .unwrap();
            }
            let moment =
                |seconds: f64| clock::point(Epoch::from_tai_seconds(seconds)).unwrap();
            let (goal, goal_id) = goals::goal_fragment(
                "Give the maintenance daemons their cores",
                vec!["cc".to_owned()],
                None,
                moment(1.0),
            )
            .unwrap();
            pile.commit(sources.goals.source, &fixture.signer, goal)
                .unwrap();
            for (status, when) in [("doing", moment(2.0)), ("done", moment(3.0))] {
                pile.commit(
                    sources.goals.source,
                    &fixture.signer,
                    goals::status_fragment(goal_id, status, Some(author_id), when).unwrap(),
                )
                .unwrap();
            }
            let (note, _) = goals::note_fragment(
                goal_id,
                "Slice B frozen, Core lock unchanged\nthe rest of the body stays in Goals",
                vec![],
                vec![],
                vec![],
                Some(author_id),
                moment(4.0),
            )
            .unwrap();
            pile.commit(sources.goals.source, &fixture.signer, note)
                .unwrap();
            let (envelope, _) = message::message_fragment(
                author_id,
                &message::Recipient::Person(reader_id),
                "the body itself still follows under New messages",
                moment(5.0),
            );
            pile.commit(sources.messages.source, &fixture.signer, envelope)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { text, .. } = news else {
                panic!("a goal tagged for the reader with a foreign note is news");
            };
            assert!(text.contains("News: new message ["), "{text}");
            assert!(text.contains("] from astra"), "{text}");
            let goal_hex = fmt_id(goal_id);
            let short = &goal_hex[..8];
            assert!(
                text.contains(&format!(
                    "News: goal [{short}] \"Give the maintenance daemons their cores\": doing -> done by astra"
                )),
                "{text}"
            );
            assert!(
                text.contains(&format!(
                    "News: note on [{short}] \"Give the maintenance daemons their cores\" by astra: Slice B frozen, Core lock unchanged…"
                )),
                "{text}"
            );
            // Bounded preview: the first line only, and the full id never has
            // to be printed once the title names the goal.
            assert!(!text.contains("the rest of the body stays in Goals"), "{text}");
            assert!(!text.contains(&goal_hex), "{text}");
            pile.close().unwrap();
        });
    }

    /// Three people, `ada` (the reader in most of these), `bea` and `cy`,
    /// and one group `crew` holding all three.
    struct MentionCast {
        relations: Fragment,
        ada: Id,
        bea: Id,
        cy: Id,
        crew: Id,
    }

    fn mention_cast() -> MentionCast {
        let (ada, bea, cy, crew) = (id(120), id(121), id(122), id(123));
        let mut relations = Fragment::empty();
        for (person, label) in [(ada, "ada"), (bea, "bea"), (cy, "cy")] {
            relations += relations::person_fragment(
                person,
                relations::ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
        }
        let (group, snapshot) = relations::group_create_fragment(crew, "crew").unwrap();
        relations += group;
        relations +=
            relations::group_snapshot_fragment(crew, "crew", &[ada, bea, cy], &[snapshot]).unwrap();
        MentionCast {
            relations,
            ada,
            bea,
            cy,
            crew,
        }
    }

    /// Commit `relations` and `goals` through the sources a watcher reads,
    /// then return, for each reader, the attention events it would be shown
    /// and the report it would print.
    fn mention_news(
        relations: Fragment,
        goals_facts: Fragment,
        readers: &[Id],
    ) -> Vec<(BTreeSet<Id>, String)> {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, relations)
                .unwrap();
            pile.commit(sources.goals.source, &fixture.signer, goals_facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let mut seen = Vec::new();
            for reader_id in readers {
                let view =
                    load_attention_view(&observation.query(&observation.snapshot), *reader_id)
                        .unwrap();
                let news = read(&mut pile, &observation.snapshot, |reader| {
                    let query = observation.query(reader);
                    prepare_news_once(&query, *reader_id)
                })
                .await
                .unwrap();
                let text = match news {
                    News::Report { text, .. } => text,
                    _ => String::new(),
                };
                seen.push((view.ids().collect(), text));
            }
            pile.close().unwrap();
            seen
        })
    }

    fn mention_moment(seconds: f64) -> IntervalValue {
        clock::point(Epoch::from_tai_seconds(seconds)).unwrap()
    }

    /// A goal created at `at` by `by`, the way `goals add` writes one: the
    /// goal and its first status share their creation time.
    fn mention_goal(
        facts: &mut Fragment,
        title: &str,
        tags: &[&str],
        by: Id,
        mentions: &[Id],
        at: f64,
    ) -> (Id, Id) {
        let (goal, goal_id) = goals::goal_fragment(
            title,
            tags.iter().map(|tag| (*tag).to_owned()).collect(),
            None,
            mention_moment(at),
        )
        .unwrap();
        *facts += goal;
        *facts += goals::mention_fragment(goal_id, mentions);
        let status = goals::status_fragment(goal_id, "todo", Some(by), mention_moment(at)).unwrap();
        let status_id = status.root().unwrap();
        *facts += status;
        (goal_id, status_id)
    }

    fn mention_note(
        facts: &mut Fragment,
        goal: Id,
        body: &str,
        by: Id,
        mentions: &[Id],
        at: f64,
    ) -> Id {
        let (note, note_id) = goals::note_fragment(
            goal,
            body,
            vec![],
            vec![],
            vec![],
            Some(by),
            mention_moment(at),
        )
        .unwrap();
        *facts += note;
        *facts += goals::mention_fragment(note_id, mentions);
        note_id
    }

    /// An `@ada` in a note or a goal title is news for ada and says so; the
    /// same mention written by ada itself is not, and unmentioned notes on a
    /// goal nobody assigned to ada stay quiet.
    #[test]
    fn a_persona_mention_wakes_it_but_never_its_own_author() {
        let cast = mention_cast();
        let mut facts = Fragment::empty();
        let (goal, _) = mention_goal(&mut facts, "Ship the sync daemon", &[], cast.bea, &[], 1.0);
        let mentioned = mention_note(
            &mut facts,
            goal,
            "@ada can you check the lock order?",
            cast.bea,
            &[cast.ada],
            2.0,
        );
        mention_note(&mut facts, goal, "unrelated progress", cast.bea, &[], 3.0);
        mention_note(
            &mut facts,
            goal,
            "note to self @ada",
            cast.ada,
            &[cast.ada],
            4.0,
        );
        let (titled, _) = mention_goal(
            &mut facts,
            "Review the receipts @ada",
            &[],
            cast.bea,
            &[cast.ada],
            5.0,
        );
        mention_goal(
            &mut facts,
            "My own @ada reminder",
            &[],
            cast.ada,
            &[cast.ada],
            6.0,
        );

        let seen = mention_news(cast.relations, facts, &[cast.ada, cast.bea]);
        let (cc_events, cc_text) = &seen[0];
        assert_eq!(cc_events, &BTreeSet::from([mentioned, titled]), "{cc_text}");
        let short = &fmt_id(goal)[..8];
        assert!(
            cc_text.contains(&format!(
                "News: note on [{short}] \"Ship the sync daemon\" by bea mentions you: @ada can you check the lock order?"
            )),
            "{cc_text}"
        );
        assert!(
            cc_text.contains(&format!(
                "News: goal [{}] \"Review the receipts @ada\" by bea mentions you",
                &fmt_id(titled)[..8]
            )),
            "{cc_text}"
        );
        let (bea_events, bea_text) = &seen[1];
        assert!(bea_events.is_empty(), "{bea_text}");
    }

    /// `@crew` addresses the group: every member hears it except the
    /// member who wrote it.
    #[test]
    fn a_group_mention_wakes_every_member_except_its_author() {
        let cast = mention_cast();
        let mut facts = Fragment::empty();
        let (goal, _) = mention_goal(&mut facts, "Crew upkeep", &[], cast.bea, &[], 1.0);
        let note = mention_note(
            &mut facts,
            goal,
            "@crew the cohort is staged",
            cast.bea,
            &[cast.crew],
            2.0,
        );
        let seen = mention_news(cast.relations, facts, &[cast.ada, cast.cy, cast.bea]);
        assert_eq!(seen[0].0, BTreeSet::from([note]), "{}", seen[0].1);
        assert_eq!(seen[1].0, BTreeSet::from([note]), "{}", seen[1].1);
        assert!(seen[2].0.is_empty(), "{}", seen[2].1);
    }

    /// A group name used as a goal tag is a topic: neither the goal, its
    /// status changes nor its notes wake any member.
    #[test]
    fn a_group_tag_without_a_mention_wakes_nobody() {
        let cast = mention_cast();
        let mut facts = Fragment::empty();
        let (goal, _) = mention_goal(&mut facts, "A crew topic", &["crew"], cast.bea, &[], 1.0);
        facts +=
            goals::status_fragment(goal, "doing", Some(cast.bea), mention_moment(2.0)).unwrap();
        mention_note(
            &mut facts,
            goal,
            "progress on the topic",
            cast.bea,
            &[],
            3.0,
        );
        let seen = mention_news(cast.relations, facts, &[cast.ada, cast.cy]);
        assert!(seen[0].0.is_empty(), "{}", seen[0].1);
        assert!(seen[1].0.is_empty(), "{}", seen[1].1);
    }

    /// A goal tagged with a persona's own label is assigned to it: other
    /// people's status changes and notes on it remain news, its own do not.
    #[test]
    fn a_persona_tagged_goal_keeps_waking_its_assignee() {
        let cast = mention_cast();
        let mut facts = Fragment::empty();
        let (goal, _) = mention_goal(&mut facts, "Assigned work", &["ada"], cast.bea, &[], 1.0);
        let moved =
            goals::status_fragment(goal, "doing", Some(cast.bea), mention_moment(2.0)).unwrap();
        let moved_id = moved.root().unwrap();
        facts += moved;
        let note = mention_note(&mut facts, goal, "context for you", cast.bea, &[], 3.0);
        mention_note(&mut facts, goal, "my own progress", cast.ada, &[], 4.0);
        let seen = mention_news(cast.relations, facts, &[cast.ada, cast.cy]);
        assert_eq!(seen[0].0, BTreeSet::from([moved_id, note]), "{}", seen[0].1);
        assert!(seen[1].0.is_empty(), "{}", seen[1].1);
    }

    /// Writing a note on a goal, or moving it, no longer subscribes the
    /// writer to everything that happens on it afterwards.
    #[test]
    fn authoring_on_a_goal_does_not_subscribe_to_it() {
        let cast = mention_cast();
        let mut facts = Fragment::empty();
        let (goal, _) = mention_goal(&mut facts, "Somebody's goal", &[], cast.bea, &[], 1.0);
        mention_note(&mut facts, goal, "a passing comment", cast.ada, &[], 2.0);
        facts +=
            goals::status_fragment(goal, "doing", Some(cast.ada), mention_moment(3.0)).unwrap();
        facts += goals::status_fragment(goal, "done", Some(cast.bea), mention_moment(4.0)).unwrap();
        mention_note(&mut facts, goal, "a later reply", cast.bea, &[], 5.0);
        let seen = mention_news(cast.relations, facts, &[cast.ada]);
        assert!(seen[0].0.is_empty(), "{}", seen[0].1);
    }

    /// The attention set a resident's feeder reads: a Discord line somebody
    /// else wrote is in it with its `News:` text, the bot's own is not, and
    /// presenting it to the reader (a receipt under the shared key) does not
    /// take it out: the set never consults receipts, so a consumer keeping
    /// its own delivered set is never starved by another persona's window.
    #[test]
    fn the_attention_set_holds_discord_lines_and_ignores_receipts() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(91);
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "resident".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, profile)
                .unwrap();
            let channel = "100000000000000210";
            let bot = "100000000000000910";
            let message = |id: &str, author: &str, content: &str| {
                json!({
                    "id": id, "channel_id": channel, "guild_id": "100000000000000300",
                    "type": 0, "content": content,
                    "author": {"id": author, "username": author, "global_name": "JP"},
                    "timestamp": "2026-11-26T02:00:00Z", "edited_timestamp": null,
                    "attachments": [],
                })
            };
            let stored = |message: serde_json::Value| {
                observed_fragment(message, |_, _| Ok(Vec::new())).unwrap()
            };
            let mut facts = crate::discord::bot_account_fragment(bot).unwrap();
            facts += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            facts += stored(message(
                "100000000000000601",
                "100000000000000401",
                "hi agy",
            ));
            facts += stored(message("100000000000000602", bot, "the bot itself"));
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let items = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                attention_items(&query, reader_id)
            })
            .await
            .unwrap();
            assert_eq!(items.len(), 1, "{items:?}");
            assert!(items[0].text.contains("hi agy"), "{items:?}");
            assert!(!items[0].message);
            // When it was written, so a consumer can tell a line after its
            // start from its past.
            let written: Epoch = "2026-11-26T02:00:00 UTC".parse().unwrap();
            assert_eq!(items[0].at, Some(written));
            assert!(!items[0].text.contains("the bot itself"));

            // Presented to the reader, it is no news to a report again, and
            // still in the attention set.
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let mut output = Vec::new();
            apply_news_to_writer(
                &mut pile,
                &fixture.signer,
                reader_id,
                false,
                &news,
                "",
                &mut output,
            )
            .unwrap();
            // The fixture's publication helper is commit-only. Use the
            // ordinary explicit receipt upkeep before the next observation.
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let again = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            assert!(matches!(again, News::Quiet), "presented news repeated");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let after = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                attention_items(&query, reader_id)
            })
            .await
            .unwrap();
            assert_eq!(after, items);
        });
    }

    /// A zooid that wakes after a gap must be able to tell yesterday's lines
    /// from today's, and to answer them. A Discord message written yesterday
    /// and a colony message sent yesterday, still unpresented today, are news
    /// carrying their own creation time in UTC, never the time they are read,
    /// and the Discord one its message id, which `discord send` replies to.
    /// Both forms carry them.
    #[test]
    fn news_carries_each_items_original_time_and_id() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(90);
            let author_id = id(91);
            for (person, label) in [(reader_id, "reader"), (author_id, "kit")] {
                let (profile, _, _) = relations::person_fragment(
                    person,
                    relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
                pile.commit(sources.relations.source, &fixture.signer, profile)
                    .unwrap();
            }

            let channel = "100000000000000200";
            let written = "1431000000000000777";
            let mut facts = crate::discord::bot_account_fragment("100000000000000900").unwrap();
            facts += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            facts += observed_fragment(
                json!({
                    "id": written, "channel_id": channel, "guild_id": "100000000000000300",
                    "type": 0, "content": "can you look at the gaze now?",
                    "author": {"id": "100000000000000400", "username": "ada", "global_name": "Ada"},
                    "timestamp": "2026-12-13T21:05:12Z", "edited_timestamp": null,
                    "attachments": [],
                }),
                |_, _| Ok(Vec::new()),
            )
            .unwrap();
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            let sent = clock::point(Epoch::from_gregorian_utc_hms(2026, 12, 13, 20, 0, 0)).unwrap();
            let (envelope, message_id) = message::message_fragment(
                author_id,
                &message::Recipient::Person(reader_id),
                "the gaze lane is yours",
                sent,
            );
            pile.commit(sources.messages.source, &fixture.signer, envelope)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            // The Message precedes Discord in the report. With room for
            // only one event, neither form nor the receipts may name the other.
            let page = prepare_news_batch(
                &observation.query(&observation.snapshot), reader_id, &mut None, 1,
            ).unwrap();
            let News::Report { text, stream, events, messages_only, .. } = page else { panic!("missing first page") };
            assert_eq!(events, vec![message_id]);
            assert!(messages_only);
            for form in [text, stream] {
                assert!(form.contains("the gaze lane is yours"));
                assert!(!form.contains("can you look at the gaze now?"));
            }

            let News::Report { text, stream, .. } = &news else {
                panic!("an unpresented message from yesterday is still news");
            };
            let short = fmt_short_id(message_id);
            for line in [
                format!(
                    "News: Discord message from Ada in channel {channel} at 2026-12-13T21:05:12 UTC (id {written}): can you look at the gaze now?\n"
                ),
                format!(
                    "News: new message [{short}] from kit at 2026-12-13T20:00:00 UTC: the gaze lane is yours\n"
                ),
            ] {
                assert!(text.contains(&line), "{line:?} not in report:\n{text}");
            }
            for line in [
                format!(
                    "[text] Ada at 2026-12-13T21:05:12 UTC (id {written}): can you look at the gaze now?\n"
                ),
                format!("kit at 2026-12-13T20:00:00 UTC (message {short}): the gaze lane is yours\n"),
            ] {
                assert!(stream.contains(&line), "{line:?} not in stream:\n{stream}");
            }
        });
    }

    /// Discord is read like Teams: a message somebody else wrote is news with
    /// its author, channel, whole text and attachments, once; the bot's own message
    /// and a system notice are not; and a presented message never repeats,
    /// not even once edited.
    #[test]
    fn discord_messages_from_others_are_news_once_and_the_bots_own_never() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(90);
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, profile)
                .unwrap();

            let channel = "100000000000000200";
            let bot = "100000000000000900";
            let message = |id: &str, author: &str, content: &str, edited: Option<&str>| {
                let (name, attachments) = if author == bot {
                    ("Bot", json!([]))
                } else {
                    let photo = json!({
                        "id": "100000000000000509", "url": "https://cdn.example/p.png",
                        "filename": "photo.png", "content_type": "image/png"
                    });
                    ("Ada", json!([photo]))
                };
                json!({
                    "id": id, "channel_id": channel, "guild_id": "100000000000000300",
                    "type": 0, "content": content,
                    "author": {"id": author, "username": author, "global_name": name},
                    "timestamp": "2026-09-26T08:00:00Z", "edited_timestamp": edited,
                    "attachments": attachments,
                })
            };
            let stored = |message: serde_json::Value| {
                observed_fragment(message, |_, _| Ok(b"image".to_vec())).unwrap()
            };
            let mut facts = crate::discord::bot_account_fragment(bot).unwrap();
            // Intake hears the channel from before every message here.
            facts += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            facts += stored(message(
                "100000000000000501",
                "100000000000000400",
                "look at this\nsecond line",
                None,
            ));
            facts += stored(message("100000000000000502", bot, "my own reply", None));
            // Somebody pinning a message is a system notice, not writing.
            let mut pin = message("100000000000000503", "100000000000000400", "", None);
            pin["type"] = json!(6);
            pin["attachments"] = json!([]);
            facts += stored(pin);
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { text, events, .. } = &news else {
                panic!("a Discord message from somebody else is news");
            };
            assert_eq!(events.len(), 1, "{text}");
            // The message once, whole: its author, channel, every line, and
            // the attachment named by the handle of its stored bytes.
            let photo: Blob<blobencodings::RawBytes> = b"image".to_vec().to_blob();
            let photo = crate::files::content_hash_hex(photo.get_handle());
            assert_eq!(
                text,
                &format!(
                    "News: Discord message from Ada in channel {channel} at 2026-09-26T08:00:00 UTC (id 100000000000000501): look at this\nsecond line\n  attachment photo.png: files get files:{photo} @-\n"
                ),
            );
            assert!(!text.contains("my own reply"), "{text}");
            // The stream form: the one item on one line, the body whole, the
            // attachment's command kept, no channel id.
            let News::Report { stream, .. } = &news else {
                unreachable!()
            };
            assert_eq!(
                stream,
                &format!(
                    "[text] Ada at 2026-09-26T08:00:00 UTC (id 100000000000000501): look at this ¶ second line (attachment photo.png: files get files:{photo} @-)\n"
                ),
            );

            // Presented, it is not news again, and neither is its edit.
            let mut output = Vec::new();
            apply_news_to_writer(
                &mut pile,
                &fixture.signer,
                reader_id,
                false,
                &news,
                "",
                &mut output,
            )
            .unwrap();
            pile.commit(
                sources.discord.source,
                &fixture.signer,
                stored(message(
                    "100000000000000501",
                    "100000000000000400",
                    "look at this, edited",
                    Some("2026-09-26T08:05:00Z"),
                )),
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let again = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            assert!(
                matches!(again, News::Quiet),
                "a presented Discord message repeated"
            );
            pile.close().unwrap();
        });
    }

    /// A sentence somebody finished in the voice channel while they went on
    /// speaking is news at once, marked as said by somebody still speaking;
    /// the utterance it belongs to, once stored, is news of its own with the
    /// whole transcript, and the sentence, presented or not, is news no more.
    #[test]
    fn a_sentence_heard_while_speaking_is_news_until_its_utterance_is_stored() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::unix_millisecond;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(90);
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, profile)
                .unwrap();

            let channel = "100000000000000200";
            let speaker = "100000000000000400";
            let start = unix_millisecond(1_791_000_000_000);
            let mut facts = crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            facts += crate::discord::sentence_fragment(
                channel,
                speaker,
                start,
                unix_millisecond(1_791_000_001_300),
                "Hello there.",
            )
            .unwrap();
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let first = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { text, events, .. } = &first else {
                panic!("a sentence heard while speaking is news");
            };
            assert_eq!(events.len(), 1, "{text}");
            assert_eq!(
                text,
                &format!(
                    "News: Discord message from {speaker} in channel {channel} at {} \
                     (still speaking): Hello there.\n",
                    // When it was heard; a voice line has no Discord id.
                    crate::discord::operations::format_interval(unix_millisecond(
                        1_791_000_001_300
                    )),
                ),
            );
            let mut output = Vec::new();
            apply_news_to_writer(
                &mut pile,
                &fixture.signer,
                reader_id,
                false,
                &first,
                "",
                &mut output,
            )
            .unwrap();

            pile.commit(
                sources.discord.source,
                &fixture.signer,
                crate::discord::utterance_fragment(
                    channel,
                    speaker,
                    start,
                    "Hello there. How are you?",
                    Some(b"RIFF".to_vec()),
                    None,
                )
                .unwrap(),
            )
            .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let second = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { text, events, .. } = &second else {
                panic!("the utterance is news of its own");
            };
            assert_eq!(events.len(), 1, "{text}");
            assert_eq!(
                text,
                &format!(
                    "News: Discord message from {speaker} in channel {channel} at {}: Hello \
                     there. How are you?\n",
                    // When the utterance began.
                    crate::discord::operations::format_interval(start),
                ),
            );
            assert!(!text.contains("still speaking"), "{text}");
            pile.close().unwrap();
        });
    }

    #[test]
    fn discord_replies_keep_their_parent_in_reports_and_streams() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(91);
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, profile)
                .unwrap();
            let channel = "100000000000000200";
            let bot = "100000000000000900";
            let parent = "100000000000000500";
            let missing = "100000000000000499";
            let elsewhere = "100000000000000498";
            let message = |id: &str, body: &str, reply: Option<&str>| {
                let mut value = json!({
                    "id": id, "channel_id": channel, "type": 0, "content": body,
                    "author": if id == parent || id == elsewhere {
                        json!({"id": bot, "username": "bot", "global_name": "Bot"})
                    } else {
                        json!({"id": "100000000000000400", "username": "ada", "global_name": "Ada"})
                    },
                    "timestamp": "2026-09-26T08:00:00Z", "attachments": [],
                });
                if id == elsewhere {
                    value["channel_id"] = json!("100000000000000201");
                }
                if let Some(target) = reply {
                    value["type"] = json!(19);
                    value["message_reference"] = json!({"message_id": target, "channel_id": channel});
                }
                observed_fragment(value, |_, _| unreachable!("no attachments")).unwrap()
            };
            let mut facts = crate::discord::bot_account_fragment(bot).unwrap();
            facts += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            facts += message(parent, "Thank you\nfor explaining", None);
            facts += message("100000000000000501", "Sorry for the delay", Some(parent));
            facts += message("100000000000000502", "Why?", None);
            facts += message("100000000000000503", "Which one?", Some(missing));
            facts += message(elsewhere, "Different channel", None);
            facts += message("100000000000000504", "Over there", Some(elsewhere));
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { text, stream, events, .. } = news else {
                panic!("expected Discord news");
            };
            assert_eq!(events.len(), 4);
            for output in [text, stream] {
                assert!(output.contains(r#"(id 100000000000000501) (reply to id=100000000000000500 by Bot: "Thank you for explaining"): Sorry for the delay"#), "{output}");
                assert!(output.contains("(id 100000000000000502): Why?"), "{output}");
                assert!(output.contains("(reply to id=100000000000000499, not stored here): Which one?"), "{output}");
                assert!(output.contains("reply to id=100000000000000498"), "{output}");
                assert!(!output.contains("Different channel"), "{output}");
                assert_eq!(output.matches("reply to id=").count(), 3);
            }
            pile.close().unwrap();
        });
    }

    /// Two versions of one Discord message with the same newest time (as
    /// `discord read` keeps them both) are both in its one report: once
    /// presented, neither would be news again.
    #[test]
    fn discord_versions_with_the_same_time_are_all_presented() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(91);
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, profile)
                .unwrap();
            let channel = "100000000000000200";
            let version = |content: &str| {
                observed_fragment(
                    json!({
                        "id": "100000000000000501", "channel_id": channel, "type": 0,
                        "content": content,
                        "author": {"id": "100000000000000400", "username": "ada",
                                   "global_name": "Ada"},
                        "timestamp": "2026-09-26T08:00:00Z",
                        "edited_timestamp": "2026-09-26T08:05:00Z",
                        "attachments": [],
                    }),
                    |_, _| unreachable!("no attachments"),
                )
                .unwrap()
            };
            let mut facts = version("one wording");
            facts += version("another wording");
            facts += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { text, events, .. } = &news else {
                panic!("a Discord message from somebody else is news");
            };
            assert_eq!(events.len(), 1, "{text}");
            for wording in ["another wording", "one wording"] {
                assert!(
                    text.contains(&format!(
                        "News: Discord message from Ada in channel {channel} at \
                         2026-09-26T08:00:00 UTC (id 100000000000000501) (one of 2 versions \
                         with the same time): {wording}\n"
                    )),
                    "{text}"
                );
            }
            pile.close().unwrap();
        });
    }

    /// The review's R4: versions with the same time are told apart as
    /// `discord read` tells them apart, by their attachment entities. Two
    /// large `report.bin` attachments with different Discord ids and sizes,
    /// neither stored, are two versions and two attachments, each printed
    /// with its size; two that differ in the Discord id alone are two
    /// versions and two attachments as well, and print alike, so once.
    #[test]
    fn discord_versions_are_told_apart_by_their_attachments() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(92);
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, profile)
                .unwrap();
            let channel = "100000000000000200";
            let version = |message: &str, attachment: &str, size: u64| {
                observed_fragment(
                    json!({
                        "id": message, "channel_id": channel, "type": 0,
                        "content": "the report",
                        "author": {"id": "100000000000000400", "username": "ada",
                                   "global_name": "Ada"},
                        "timestamp": "2026-09-26T08:00:00Z",
                        "edited_timestamp": "2026-09-26T08:05:00Z",
                        "attachments": [{
                            "id": attachment, "url": "https://cdn.example/report.bin",
                            "filename": "report.bin",
                            "content_type": "application/octet-stream", "size": size
                        }],
                    }),
                    |_, _| unreachable!("too large to fetch"),
                )
                .unwrap()
            };
            // Sizes past the intake limit, so no version is fetched.
            let large = crate::discord::operations::MAX_ATTACHMENT_BYTES + 1;
            let larger = large + 1_000_000;
            let mut facts = version("100000000000000501", "100000000000000601", large);
            facts += version("100000000000000501", "100000000000000602", larger);
            facts += version("100000000000000502", "100000000000000603", large);
            facts += version("100000000000000502", "100000000000000604", large);
            facts += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_once(&query, reader_id)
            })
            .await
            .unwrap();
            let News::Report { text, events, .. } = &news else {
                panic!("Discord messages from somebody else are news");
            };
            assert_eq!(events.len(), 2, "{text}");
            let version = |message: &str, size: u64| {
                format!(
                    "News: Discord message from Ada in channel {channel} at \
                     2026-09-26T08:00:00 UTC (id {message}) (one of 2 versions with the same \
                     time): the report\n  attachment report.bin: {size} bytes, too large to \
                     store\n"
                )
            };
            assert_eq!(
                text.matches(&version("100000000000000501", larger)).count(),
                1,
                "{text}"
            );
            assert_eq!(
                text.matches(&version("100000000000000501", large)).count(),
                1,
                "{text}"
            );
            assert_eq!(
                text.matches(&version("100000000000000502", large)).count(),
                1,
                "one per message: the second message's two versions print alike\n{text}"
            );
            pile.close().unwrap();
        });
    }

    /// Discord without a network: one channel's message objects, paged as
    /// Discord pages them (`after` gives the messages right after it, every
    /// page newest first) and fetched by id.
    #[derive(Clone, Default)]
    struct DiscordFake {
        messages: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }

    fn discord_fake_id(message: &serde_json::Value) -> u64 {
        message["id"].as_str().unwrap().parse().unwrap()
    }

    impl crate::discord::Source for DiscordFake {
        fn page(
            &mut self,
            _channel_id: &str,
            request: crate::discord::PageRequest,
        ) -> Result<Vec<serde_json::Value>> {
            let mut page: Vec<serde_json::Value> = self
                .messages
                .lock()
                .unwrap()
                .iter()
                .filter(|message| {
                    let id = discord_fake_id(message);
                    request.after.is_none_or(|after| id > after)
                        && request.before.is_none_or(|before| id < before)
                })
                .cloned()
                .collect();
            page.sort_by_key(discord_fake_id);
            let limit = request.limit as usize;
            let mut page: Vec<serde_json::Value> = if request.after.is_some() {
                page.into_iter().take(limit).collect()
            } else {
                page.split_off(page.len().saturating_sub(limit))
            };
            page.reverse();
            Ok(page)
        }

        fn message(
            &mut self,
            _channel_id: &str,
            message_id: u64,
        ) -> Result<Option<serde_json::Value>> {
            Ok(self
                .messages
                .lock()
                .unwrap()
                .iter()
                .find(|message| discord_fake_id(message) == message_id)
                .cloned())
        }

        fn attachment(&mut self, url: &str, _limit: u64) -> Result<Vec<u8>> {
            bail!("no attachment {url}")
        }
    }

    /// Orient's news for `reader` from the pile as it stands, taken as a
    /// watcher takes it: reported, then presented.
    async fn take_news(path: &Path, signer: &SigningKey, reader: Id) -> News {
        let mut pile = open_store_as(path, signer.verifying_key()).unwrap();
        let sources = OrientSources::open(
            &test_storage(),
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            false,
        )
        .await
        .unwrap();
        maintain_sources(&mut pile, signer, &sources).await.unwrap();
        let observation = observe_current_sources(&mut pile, &sources).unwrap();
        let news = read(&mut pile, &observation.snapshot, |view| {
            let query = observation.query(view);
            prepare_news_once(&query, reader)
        })
        .await
        .unwrap();
        apply_news_to_writer(
            &mut pile,
            signer,
            reader,
            false,
            &news,
            "",
            &mut Vec::<u8>::new(),
        )
        .unwrap();
        pile.close().unwrap();
        news
    }

    /// The live sequence on sky, 2026-09-25/26, with the channel's and the
    /// messages' own ids and times. A `discord read` pulled the channel before
    /// intake had ever run: its first pull, a bounded baseline of the bot
    /// joining, the bot's greeting and the reply to it, all printed to the
    /// window that read them. The next day `discord live` began intake of the
    /// channel (its floor the moment it started, the bot's account recorded,
    /// a backfill with nothing newer to store), and orient, reading Discord
    /// for the first time, presented the day-old reply as news. It is the
    /// channel's history, which `discord read` stored: never news. What is
    /// sent from where intake begins is news whoever stored it: one sent
    /// while intake was down that `discord pull` brings in, although intake
    /// has stored nothing in the channel yet, and the gateway's next message.
    #[test]
    fn discord_history_read_before_intake_began_is_never_news() {
        use crate::discord::intake::{floor_at, Done, Intake, Work};
        use serde_json::json;
        crate::test_support::clear_ambient_environment();
        // The Discord faculty runs its own runtime, which must not end inside
        // this one's: only orient's reads run on it.
        let runtime = runtime().unwrap();
        let fixture = TestPile::new();
        let key = fixture.dir.join("discord.key");
        let signer = crate::storage::initialize_signer(&fixture.path, Some(&key)).unwrap();
        let discord = crate::discord::Discord::new(fixture.path.clone(), Some(key));
        let reader_id = id(93);
        runtime.block_on(async {
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(
                &test_storage(),
                &mut pile,
                &NodeKey::Legacy(signer.clone()),
                false,
            )
            .await
            .unwrap();
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &signer, profile)
                .unwrap();
            pile.close().unwrap();
        });

        let channel = "1553078566332403894";
        let bot = "100000000000000900";
        let message = |id: &str, at: &str, author: &str, kind: u64, content: &str| {
            let name = if author == bot { "Bot" } else { "Ada" };
            json!({
                "id": id, "channel_id": channel, "type": kind, "content": content,
                "author": {"id": author, "username": name, "global_name": name},
                "timestamp": at, "edited_timestamp": null,
                "attachments": [], "referenced_message": null,
            })
        };
        let ada = "100000000000000400";
        let fake = DiscordFake::default();
        fake.messages.lock().unwrap().extend([
            // The bot joining the server.
            message(
                "1553078807873724499",
                "2026-09-25T16:20:42.606000+00:00",
                bot,
                7,
                "",
            ),
            message(
                "1553079260489711807",
                "2026-09-25T16:22:30.518000+00:00",
                bot,
                0,
                "hello, it is the bot",
            ),
            message(
                "1553079976620851252",
                "2026-09-25T16:25:21.257000+00:00",
                ada,
                0,
                "thank you, the disk is connected",
            ),
        ]);

        // 2026-09-25T16:25:38Z: `discord read`, the channel's first pull.
        let first = discord
            .pull_channel(channel, None, &mut fake.clone())
            .unwrap();
        assert_eq!(first.observations, 3);
        assert_eq!(
            first.coverage,
            Some(
                crate::discord::CoverageInterval::new(
                    1553078807873724498,
                    1553079976620851252,
                    true
                )
                .unwrap()
            ),
            "the bounded baseline the live commit covered"
        );

        // 2026-09-26T20:41:13.191Z: `discord live` begins intake.
        let floor = floor_at(UNIX_EPOCH + Duration::from_millis(1_790_455_273_191));
        assert_eq!(floor, 1553506755164504063, "the floor intake kept on sky");
        let mut intake = Intake::new(
            discord.clone(),
            Box::new(fake.clone()),
            vec![std::num::NonZeroU64::new(channel.parse().unwrap()).unwrap()],
            false,
            fixture.dir.join("intake"),
            floor,
        );
        assert_eq!(
            intake.handle(Work::Account(bot.to_owned())).unwrap(),
            Done::Recorded
        );
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        let history = runtime.block_on(take_news(&fixture.path, &signer, reader_id));
        assert!(
            matches!(history, News::Quiet),
            "the channel's history is not news: {:?}",
            match &history {
                News::Report { text, .. } => text.as_str(),
                News::Quiet => "",
            }
        );

        // The process exits, as it did five times over; meanwhile a message is
        // sent, and `discord read` brings it in with the history it
        // reconciles. Intake stored none of it, and it is news.
        drop(intake);
        fake.messages.lock().unwrap().push(message(
            "1553511481344004096",
            "2026-09-26T21:00:00.000000+00:00",
            ada,
            0,
            "are you there?",
        ));
        let read = discord
            .pull_channel(channel, None, &mut fake.clone())
            .unwrap();
        assert_eq!(
            read.observations, 5,
            "the one read forward, and the recent page reconciled"
        );
        let News::Report { text, events, .. } =
            runtime.block_on(take_news(&fixture.path, &signer, reader_id))
        else {
            panic!("a message sent while intake was down is news");
        };
        assert_eq!(events.len(), 1, "{text}");
        assert!(
            text.contains(&format!(
                "News: Discord message from Ada in channel {channel} at 2026-09-26T21:00:00 UTC \
                 (id 1553511481344004096): are you there?"
            )),
            "{text}"
        );
        assert!(!text.contains("the disk is connected"), "{text}");

        // Restarted, intake keeps the floor it began with, and the gateway's
        // next message is news.
        let mut intake = Intake::new(
            discord.clone(),
            Box::new(fake.clone()),
            vec![std::num::NonZeroU64::new(channel.parse().unwrap()).unwrap()],
            false,
            fixture.dir.join("intake"),
            floor_at(UNIX_EPOCH + Duration::from_millis(1_790_456_700_000)),
        );
        assert_eq!(
            intake.handle(Work::Account(bot.to_owned())).unwrap(),
            Done::Recorded
        );
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        let heard = message(
            "1553512739635204096",
            "2026-09-26T21:05:00.000000+00:00",
            ada,
            0,
            "never mind",
        );
        fake.messages.lock().unwrap().push(heard.clone());
        let mut gateway = heard;
        gateway["guild_id"] = json!("1553078565199683675");
        assert_eq!(intake.handle(Work::Message(gateway)).unwrap(), Done::Stored);
        let News::Report { text, events, .. } =
            runtime.block_on(take_news(&fixture.path, &signer, reader_id))
        else {
            panic!("a message sent after intake began is news");
        };
        assert_eq!(events.len(), 1, "{text}");
        assert!(
            text.contains(&format!(
                "News: Discord message from Ada in channel {channel} at 2026-09-26T21:05:00 UTC \
                 (id 1553512739635204096): never mind"
            )),
            "{text}"
        );
        assert!(!text.contains("the disk is connected"), "{text}");
    }

    /// What the voice connection hears of somebody is stored through intake
    /// as a Discord message in the voice channel, and is news like a written
    /// one: its transcript is its text, and it carries its audio.
    #[test]
    fn an_utterance_heard_in_voice_is_news_with_its_audio() {
        use crate::discord::intake::{floor_at, Done, Intake, Work};
        crate::test_support::clear_ambient_environment();
        let runtime = runtime().unwrap();
        let fixture = TestPile::new();
        let key = fixture.dir.join("discord.key");
        let signer = crate::storage::initialize_signer(&fixture.path, Some(&key)).unwrap();
        let discord = crate::discord::Discord::new(fixture.path.clone(), Some(key));
        let reader_id = id(94);
        runtime.block_on(async {
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(
                &test_storage(),
                &mut pile,
                &NodeKey::Legacy(signer.clone()),
                false,
            )
            .await
            .unwrap();
            let (profile, _, _) = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "reader".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            pile.commit(sources.relations.source, &signer, profile)
                .unwrap();
            pile.close().unwrap();
        });

        // Hearing alone: no text channel, no DMs.
        let mut intake = Intake::new(
            discord,
            Box::new(DiscordFake::default()),
            Vec::new(),
            false,
            fixture.dir.join("intake"),
            floor_at(UNIX_EPOCH + Duration::from_millis(1_790_455_273_191)),
        );
        let voice = 1553078566332403895_u64;
        let speaker = 100000000000000400_u64;
        let wav = b"RIFF\x24\0\0\0WAVEfmt and the samples".to_vec();
        let utterance = crate::discord::Utterance {
            channel: voice,
            user: speaker,
            start_ms: 1_790_455_300_000,
            transcript: "can you hear me?".to_owned(),
            wav: wav.clone(),
            attachment: None,
            speaker: None,
        };
        assert_eq!(
            intake.handle(Work::Utterance(utterance)).unwrap(),
            Done::Stored
        );

        let News::Report { text, events, .. } =
            runtime.block_on(take_news(&fixture.path, &signer, reader_id))
        else {
            panic!("what somebody said in voice is news");
        };
        assert_eq!(events.len(), 1, "{text}");
        assert!(
            text.contains(&format!(
                "News: Discord message from {speaker} in channel {voice} at {}: can you hear me?",
                // When the utterance began; a voice line has no Discord id.
                crate::discord::operations::format_interval(
                    crate::discord::operations::unix_millisecond(1_790_455_300_000)
                ),
            )),
            "{text}"
        );

        let (handles, audio) = runtime.block_on(async {
            let mut pile = open_store_as(&fixture.path, signer.verifying_key()).unwrap();
            let sources = OrientSources::open(
                &test_storage(),
                &mut pile,
                &NodeKey::Legacy(signer.clone()),
                false,
            )
            .await
            .unwrap();
            maintain_sources(&mut pile, &signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let found = read(&mut pile, &observation.snapshot, |view| {
                let query = observation.query(view);
                let handles: Vec<Inline<inlineencodings::Handle<blobencodings::RawBytes>>> = find!(
                    audio: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
                    pattern!(query.discord, [{
                        _?observation @
                        metadata::tag: archive::kind_message,
                        discord::utterance_audio: ?audio,
                    }])
                )
                .collect();
                let audio = handles
                    .first()
                    .map(|handle| read_bytes(&query.payloads, *handle, "utterance audio"))
                    .transpose()?;
                Ok((handles, audio))
            })
            .await
            .unwrap();
            pile.close().unwrap();
            found
        });
        assert_eq!(handles.len(), 1, "one observation carries the audio");
        assert_eq!(audio, Some(wav));
    }

    /// A pile with a reader, and `discord live`'s intake storing into its
    /// discord collection, which hears the voice channel from
    /// 1_790_455_273_191 ms on.
    struct VoiceNews {
        runtime: tokio::runtime::Runtime,
        fixture: TestPile,
        signer: SigningKey,
        reader: Id,
        intake: crate::discord::intake::Intake,
    }

    const VOICE_NEWS_CHANNEL: u64 = 100000000000000201;

    impl VoiceNews {
        fn new() -> Self {
            use crate::discord::intake::{floor_at, Intake};
            crate::test_support::clear_ambient_environment();
            let runtime = runtime().unwrap();
            let fixture = TestPile::new();
            let key = fixture.dir.join("discord.key");
            let signer = crate::storage::initialize_signer(&fixture.path, Some(&key)).unwrap();
            let discord = crate::discord::Discord::new(fixture.path.clone(), Some(key));
            let reader = id(95);
            runtime.block_on(async {
                let mut pile =
                    open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
                let sources = OrientSources::open(
                    &test_storage(),
                    &mut pile,
                    &NodeKey::Legacy(signer.clone()),
                    false,
                )
                .await
                .unwrap();
                let (profile, _, _) = relations::person_fragment(
                    reader,
                    relations::ProfileInput {
                        label: "reader".to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
                pile.commit(sources.relations.source, &signer, profile)
                    .unwrap();
                pile.close().unwrap();
            });
            let intake = Intake::new(
                discord,
                Box::new(DiscordFake::default()),
                Vec::new(),
                false,
                fixture.dir.join("intake"),
                floor_at(UNIX_EPOCH + Duration::from_millis(1_790_455_273_191)),
            );
            Self {
                runtime,
                fixture,
                signer,
                reader,
                intake,
            }
        }

        /// Ada coming into or leaving the voice channel, seen at `seen_ms`,
        /// stored through intake.
        fn presence(&mut self, presence: crate::discord::Presence, seen_ms: u64) {
            use crate::discord::intake::{Done, Work};
            let change = crate::discord::PresenceChange {
                channel: VOICE_NEWS_CHANNEL,
                user: 100000000000000400,
                name: Some("Ada".to_owned()),
                presence,
                seen_ms,
            };
            assert_eq!(
                self.intake.handle(Work::Presence(change)).unwrap(),
                Done::Stored
            );
        }

        /// The news for the reader, presented to them.
        fn news(&self) -> News {
            self.runtime
                .block_on(take_news(&self.fixture.path, &self.signer, self.reader))
        }
    }

    /// The `News:` lines of a report, in its order.
    fn news_lines(text: &str) -> Vec<&str> {
        text.lines()
            .filter(|line| line.starts_with("News: "))
            .collect()
    }

    /// Somebody coming into or leaving the voice channel is stored through
    /// intake as a notice in that channel, and is news to the same reader
    /// that takes what is said there for news: presented as what happened,
    /// when it was seen, never as something the member said or wrote, and
    /// once.
    #[test]
    fn a_voice_join_and_leave_are_news_like_an_utterance() {
        use crate::discord::intake::{Done, Work};
        use crate::discord::{Presence, Utterance};
        let mut news = VoiceNews::new();
        let voice = VOICE_NEWS_CHANNEL;
        news.presence(Presence::Joined, 1_790_455_300_000);
        let utterance = Utterance {
            channel: voice,
            user: 100000000000000400,
            start_ms: 1_790_455_301_000,
            transcript: "can you hear me?".to_owned(),
            wav: b"RIFF and the samples".to_vec(),
            attachment: None,
            speaker: None,
        };
        assert_eq!(
            news.intake.handle(Work::Utterance(utterance)).unwrap(),
            Done::Stored
        );

        let News::Report {
            text,
            stream,
            events,
            ..
        } = news.news()
        else {
            panic!("somebody joining the voice channel is news");
        };
        assert_eq!(events.len(), 2, "{text}");
        assert_eq!(
            stream,
            "[voice] Ada joined the voice channel at 2026-09-26T20:41:40 UTC\n\
             [voice] Ada at 2026-09-26T20:41:41 UTC: can you hear me?\n"
        );

        assert_eq!(
            news_lines(&text),
            [
                format!(
                    "News: Discord: Ada joined the voice channel {voice} at 2026-09-26T20:41:40 UTC"
                ),
                format!(
                    "News: Discord message from Ada in channel {voice} at 2026-09-26T20:41:41 UTC: \
                     can you hear me?"
                ),
            ],
            "{text}"
        );
        // Each once: the lines are the whole report.
        assert_eq!(text.lines().count(), 2, "{text}");

        // Leaving is news of its own; what was presented is not news again.
        news.presence(Presence::Left, 1_790_455_302_000);
        let News::Report { text, events, .. } = news.news() else {
            panic!("somebody leaving the voice channel is news");
        };
        assert_eq!(events.len(), 1, "{text}");
        assert_eq!(
            news_lines(&text),
            [format!(
                "News: Discord: Ada left the voice channel {voice} at 2026-09-26T20:41:42 UTC"
            )],
            "{text}"
        );
        assert!(
            matches!(news.news(), News::Quiet),
            "a presented change repeated"
        );
    }

    /// A member's comings and goings that are news together are reported in
    /// the order they happened: in another order they say the opposite of
    /// whether the member is in the channel.
    #[test]
    fn voice_joins_and_leaves_are_news_in_the_order_they_happened() {
        use crate::discord::Presence;
        let mut news = VoiceNews::new();
        news.presence(Presence::Joined, 1_790_455_300_000);
        assert!(matches!(news.news(), News::Report { .. }));
        // Ada's connection drops twice while the window is busy.
        for (presence, seen_ms) in [
            (Presence::Left, 1_790_455_580_000),
            (Presence::Joined, 1_790_455_585_000),
            (Presence::Left, 1_790_455_900_000),
            (Presence::Joined, 1_790_455_905_000),
            (Presence::Left, 1_790_455_960_000),
        ] {
            news.presence(presence, seen_ms);
        }
        let News::Report { text, events, .. } = news.news() else {
            panic!("somebody coming and going is news");
        };
        assert_eq!(events.len(), 5, "{text}");
        let verbs = |prefix: &str| -> Vec<String> {
            text.lines()
                .filter_map(|line| line.strip_prefix(prefix))
                .map(|rest| rest.split(' ').next().unwrap().to_owned())
                .collect()
        };
        let happened = ["left", "joined", "left", "joined", "left"];
        assert_eq!(verbs("News: Discord: Ada "), happened, "{text}");
        assert_eq!(text.lines().count(), happened.len(), "{text}");
    }

    /// The windows of [`discord_addressed_news`], and their Relations.
    struct WindowCast {
        relations: Fragment,
        kit: Id,
        nell: Id,
        oz: Id,
    }

    fn window_cast() -> WindowCast {
        let (kit, nell, oz) = (id(130), id(131), id(132));
        let mut relations = Fragment::empty();
        for (person, label) in [(kit, "kit"), (nell, "nell"), (oz, "oz")] {
            relations += relations::person_fragment(
                person,
                relations::ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
        }
        WindowCast {
            relations,
            kit,
            nell,
            oz,
        }
    }

    /// #general and one window's own channel, both heard by intake.
    const GENERAL_CHANNEL: &str = "100000000000000210";
    const OWN_CHANNEL: &str = "100000000000000220";

    /// Ada writes "for everybody" in #general (when `general` is set) and
    /// "for its window" in [`OWN_CHANNEL`], with `addressing` in the
    /// Discord collection beside them. For each reader: whether a watcher
    /// is woken, and the report it prints.
    fn discord_addressed_news(
        cast: WindowCast,
        addressing: Fragment,
        general: bool,
        readers: &[Id],
    ) -> Vec<(bool, String)> {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, cast.relations)
                .unwrap();
            let message = |id: &str, channel: &str, content: &str| {
                observed_fragment(
                    json!({
                        "id": id, "channel_id": channel, "guild_id": "100000000000000300",
                        "type": 0, "content": content,
                        "author": {
                            "id": "100000000000000400",
                            "username": "ada",
                            "global_name": "Ada"
                        },
                        "timestamp": "2026-10-24T08:00:00Z", "edited_timestamp": null,
                        "attachments": [],
                    }),
                    |_, _| Ok(Vec::new()),
                )
                .unwrap()
            };
            let mut facts = crate::discord::bot_account_fragment("100000000000000900").unwrap();
            for channel in [GENERAL_CHANNEL, OWN_CHANNEL] {
                facts += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            }
            if general {
                facts += message("1431000000000000001", GENERAL_CHANNEL, "for everybody");
            }
            facts += message("1431000000000000002", OWN_CHANNEL, "for its window");
            facts += addressing;
            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let mut seen = Vec::new();
            for reader_id in readers {
                let news = read(&mut pile, &observation.snapshot, |reader| {
                    let query = observation.query(reader);
                    prepare_news_once(&query, *reader_id)
                })
                .await
                .unwrap();
                seen.push(match news {
                    News::Report { text, .. } => (true, text),
                    News::Quiet => (false, String::new()),
                });
            }
            pile.close().unwrap();
            seen
        })
    }

    fn addressing(addressees: &[Id], replaces: &[Id]) -> (Fragment, Id) {
        crate::discord::channel_addressing_fragment(
            OWN_CHANNEL,
            addressees.iter().copied(),
            replaces.iter().copied(),
        )
        .unwrap()
    }

    /// A Discord channel nobody in particular is addressed to is for every
    /// window, as every channel was before channels could be addressed.
    #[test]
    fn a_discord_channel_addressed_to_nobody_wakes_every_persona() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        for (woken, text) in discord_addressed_news(cast, Fragment::empty(), true, &readers) {
            assert!(woken, "{text}");
            assert!(text.contains("for everybody"), "{text}");
            assert!(text.contains("for its window"), "{text}");
        }
    }

    /// A channel addressed to one persona wakes only that persona's watcher;
    /// what is written in #general still wakes every window, and the others
    /// are told nothing of that channel (`orient wait` stays quiet for
    /// them when nothing else is new).
    #[test]
    fn a_discord_channel_addressed_to_one_persona_wakes_only_it() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (only_cc, _) = addressing(&[cast.kit], &[]);
        let seen = discord_addressed_news(cast, only_cc.clone(), true, &readers);
        assert!(seen[0].1.contains("for its window"), "{}", seen[0].1);
        assert!(seen[0].1.contains("for everybody"), "{}", seen[0].1);
        for (woken, text) in &seen[1..] {
            assert!(woken, "#general is for everybody");
            assert!(text.contains("for everybody"), "{text}");
            assert!(!text.contains("for its window"), "{text}");
        }

        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let seen = discord_addressed_news(cast, only_cc, false, &readers);
        assert!(seen[0].0, "its own channel wakes it");
        assert_eq!(
            seen[0].1,
            format!(
                "News: Discord message from Ada in channel {OWN_CHANNEL} at 2026-10-24T08:00:00 \
                 UTC (id 1431000000000000002): for its window\n"
            )
        );
        assert_eq!(seen[1], (false, String::new()));
        assert_eq!(seen[2], (false, String::new()));
    }

    /// A channel addressed to two personas is for both of them, and nobody
    /// else.
    #[test]
    fn a_discord_channel_addressed_to_two_personas_wakes_both() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (both, _) = addressing(&[cast.kit, cast.nell], &[]);
        let seen = discord_addressed_news(cast, both, false, &readers);
        assert!(
            seen[0].0 && seen[0].1.contains("for its window"),
            "{}",
            seen[0].1
        );
        assert!(
            seen[1].0 && seen[1].1.contains("for its window"),
            "{}",
            seen[1].1
        );
        assert_eq!(seen[2], (false, String::new()));
    }

    /// An addressing replaces the ones of its channel it names: the channel
    /// readdressed to another persona is that persona's alone, and addressed to
    /// nobody in particular it is everybody's again. Two addressings made
    /// without seeing each other both stand, and the channel is for
    /// everybody either names.
    #[test]
    fn a_discord_channel_is_addressed_by_the_addressings_nothing_replaces() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (first, first_id) = addressing(&[cast.kit], &[]);
        let (second, second_id) = addressing(&[cast.nell], &[first_id]);
        let seen = discord_addressed_news(cast, first.clone() + second.clone(), false, &readers);
        assert_eq!(seen[0], (false, String::new()));
        assert!(seen[1].0, "readdressed to nell");
        assert_eq!(seen[2], (false, String::new()));

        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (cleared, _) = addressing(&[], &[second_id]);
        let seen = discord_addressed_news(
            cast,
            first.clone() + second.clone() + cleared,
            false,
            &readers,
        );
        assert!(seen.iter().all(|(woken, _)| *woken), "{seen:?}");

        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (concurrent, _) = addressing(&[cast.oz], &[first_id]);
        let seen = discord_addressed_news(cast, first + second + concurrent, false, &readers);
        assert_eq!(seen[0], (false, String::new()));
        assert!(seen[1].0 && seen[2].0, "{seen:?}");
    }

    /// A voice channel and a second one, and a text channel, all heard by
    /// intake, for the exclusive voice tests: everything said there is
    /// fictional.
    const EXCLUSIVE_VOICE: &str = "100000000000000230";
    const OTHER_VOICE: &str = "100000000000000240";
    const PLAIN_TEXT: &str = "100000000000000250";
    const SPEAKER: &str = "100000000000000410";

    /// `facts` in the Discord collection beside the bot account and intake
    /// for the three test channels; for each reader, whether a watcher
    /// is woken and the report it prints.
    fn discord_exclusive_news(
        cast: WindowCast,
        facts: Fragment,
        readers: &[Id],
    ) -> Vec<(bool, String)> {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            pile.commit(sources.relations.source, &fixture.signer, cast.relations)
                .unwrap();
            let mut all = crate::discord::bot_account_fragment("100000000000000900").unwrap();
            for channel in [EXCLUSIVE_VOICE, OTHER_VOICE, PLAIN_TEXT] {
                all += crate::discord::intake_fragment(channel, 100000000000000000).unwrap();
            }
            all += facts;
            pile.commit(sources.discord.source, &fixture.signer, all)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let mut seen = Vec::new();
            for reader_id in readers {
                let news = read(&mut pile, &observation.snapshot, |reader| {
                    let query = observation.query(reader);
                    prepare_news_once(&query, *reader_id)
                })
                .await
                .unwrap();
                seen.push(match news {
                    News::Report { text, .. } => (true, text),
                    News::Quiet => (false, String::new()),
                });
            }
            pile.close().unwrap();
            seen
        })
    }

    fn minutes_from_now(minutes: i64) -> Epoch {
        crate::clock::now().unwrap() + hifitime::Duration::from_seconds(60.0 * minutes as f64)
    }

    fn at(minutes: i64) -> IntervalValue {
        crate::clock::point(minutes_from_now(minutes)).unwrap()
    }

    fn audience(periods: &[Id], recipients: &[Id]) -> crate::discord::ExclusiveRecipients {
        crate::discord::ExclusiveRecipients {
            periods: periods.iter().copied().collect(),
            recipients: recipients.iter().copied().collect(),
        }
    }

    /// The [`discord::publisher`] of the one `discord live` in these tests.
    fn publisher() -> Id {
        id(150)
    }

    /// An exclusive utterance begun at `start` as `publisher` published it.
    fn exclusive_said_by(
        publisher: Id,
        channel: &str,
        start: IntervalValue,
        text: &str,
        exclusive: &crate::discord::ExclusiveRecipients,
    ) -> Fragment {
        crate::discord::utterance_line_fragment(
            channel,
            SPEAKER,
            start,
            text,
            None,
            None,
            Some(exclusive),
            Some(publisher),
        )
        .unwrap()
    }

    fn exclusive_said(
        channel: &str,
        minutes: i64,
        text: &str,
        exclusive: &crate::discord::ExclusiveRecipients,
    ) -> Fragment {
        exclusive_said_by(publisher(), channel, at(minutes), text, exclusive)
    }

    /// An exclusive sentence as the test publisher published it.
    fn exclusive_half(
        start: IntervalValue,
        heard: IntervalValue,
        text: &str,
        exclusive: &crate::discord::ExclusiveRecipients,
    ) -> Fragment {
        crate::discord::sentence_line_fragment(
            EXCLUSIVE_VOICE,
            SPEAKER,
            start,
            heard,
            text,
            Some(exclusive),
            Some(publisher()),
        )
        .unwrap()
    }

    /// That `by` applied `period` `minutes` from now.
    fn applied_by(by: Id, period: Id, minutes: i64) -> Fragment {
        crate::discord::exclusive_applied_fragment(
            period,
            "100000000000000900",
            by,
            minutes_from_now(minutes),
        )
        .unwrap()
        .0
    }

    /// That the test publisher applied `period` `minutes` from now.
    fn applied(period: Id, minutes: i64) -> Fragment {
        applied_by(publisher(), period, minutes)
    }

    fn said(channel: &str, minutes: i64, text: &str) -> Fragment {
        crate::discord::utterance_fragment(channel, SPEAKER, at(minutes), text, None, None).unwrap()
    }

    /// A line published in an exclusive period (an utterance, a sentence
    /// finished while its speaker went on, somebody joining) notifies its
    /// requester only; the others get one line that the channel notifies the
    /// requester only, and nothing of what was said there.
    #[test]
    fn an_exclusive_period_notifies_only_its_requester() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (period, period_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-10),
            minutes_from_now(110),
        )
        .unwrap();
        let exclusive = audience(&[period_id], &[cast.kit]);
        let mut facts = period + applied(period_id, -10);
        facts += exclusive_said(EXCLUSIVE_VOICE, -5, "whispered fiction", &exclusive);
        facts += exclusive_half(at(-3), at(-2), "half a fictional sentence", &exclusive);
        facts += crate::discord::presence_line_fragment(
            EXCLUSIVE_VOICE,
            SPEAKER,
            Some("Ada"),
            crate::discord::Presence::Joined,
            at(-4),
            Some(&exclusive),
            Some(publisher()),
        )
        .unwrap();
        let seen = discord_exclusive_news(cast, facts, &readers);
        assert!(seen[0].0, "the requester is notified");
        for line in ["whispered fiction", "half a fictional sentence", "joined"] {
            assert!(seen[0].1.contains(line), "{}", seen[0].1);
        }
        assert!(!seen[0].1.contains("notifies only"), "{}", seen[0].1);
        for (woken, text) in &seen[1..] {
            assert!(woken, "a non-recipient is told the channel is exclusive");
            assert!(
                text.contains(&format!(
                    "[voice] channel {EXCLUSIVE_VOICE} notifies only kit from"
                )),
                "{text}"
            );
            for line in [
                "whispered fiction",
                "half a fictional sentence",
                "joined",
                "Ada",
            ] {
                assert!(!text.contains(line), "{text}");
            }
        }
    }

    /// An exclusive line reaching a host before its period is seen applied
    /// there waits: nobody is notified, its requester included, until the
    /// request and the record that its publisher applied it arrive; then it
    /// notifies its requester alone.
    #[test]
    fn an_exclusive_line_waits_until_its_period_is_seen_applied() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (period, period_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-10),
            minutes_from_now(110),
        )
        .unwrap();
        let start = at(-5);
        let kit = cast.kit;
        let line = || {
            exclusive_said_by(
                publisher(),
                EXCLUSIVE_VOICE,
                start,
                "ahead of its request",
                &audience(&[period_id], &[kit]),
            )
        };
        for seen in discord_exclusive_news(window_cast(), line(), &readers) {
            assert_eq!(seen, (false, String::new()));
        }
        let seen =
            discord_exclusive_news(cast, line() + period + applied(period_id, -10), &readers);
        assert!(
            seen[0].0 && seen[0].1.contains("ahead of its request"),
            "{}",
            seen[0].1
        );
        for (_, text) in &seen[1..] {
            assert!(!text.contains("ahead of its request"), "{text}");
        }
    }

    /// An exclusive line naming nobody notifies nobody.
    #[test]
    fn an_exclusive_line_naming_nobody_notifies_nobody() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let facts = exclusive_said(
            EXCLUSIVE_VOICE,
            -5,
            "for no one",
            &audience(&[id(141)], &[]),
        );
        for seen in discord_exclusive_news(cast, facts, &readers) {
            assert_eq!(seen, (false, String::new()));
        }
    }

    /// An utterance published again after a restart, this time as an
    /// shared message (the period ended, or never reached the new process),
    /// is still exclusive: an exclusive observation of a line is never
    /// widened by another observation of it.
    #[test]
    fn an_exclusive_line_published_again_as_shared_stays_exclusive() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (period, period_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-10),
            minutes_from_now(110),
        )
        .unwrap();
        let exclusive = audience(&[period_id], &[cast.kit]);
        // One utterance, so one start (and one anchor) for both copies.
        let start = at(-5);
        let line = "said once, stored twice";
        let facts = period
            + applied(period_id, -10)
            + exclusive_said_by(publisher(), EXCLUSIVE_VOICE, start, line, &exclusive)
            + crate::discord::utterance_fragment(EXCLUSIVE_VOICE, SPEAKER, start, line, None, None)
                .unwrap();
        let seen = discord_exclusive_news(cast, facts, &readers);
        assert!(
            seen[0].0 && seen[0].1.contains("said once, stored twice"),
            "{}",
            seen[0].1
        );
        for (_, text) in &seen[1..] {
            assert!(!text.contains("said once, stored twice"), "{text}");
        }
    }

    /// After an exclusive period has ended, a non-recipient reading for the
    /// first time gets the line that the channel notified the requester only
    /// and the line that it is shared again, and what was said after the end
    /// (shared, so it notifies everyone), never what was said in the period:
    /// a late reader does not widen a line. An end record written with an
    /// end in the past ends the period when the record was written.
    #[test]
    fn after_an_exclusive_period_ends_its_lines_keep_their_recipients() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell];
        let (period, period_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-180),
            minutes_from_now(60),
        )
        .unwrap();
        let ended = minutes_from_now(-60);
        let (end_record, _) =
            crate::discord::exclusive_end_fragment([period_id], ended, minutes_from_now(-240))
                .unwrap();
        let exclusive = audience(&[period_id], &[cast.kit]);
        let facts = period
            + applied(period_id, -180)
            + end_record
            + exclusive_said(EXCLUSIVE_VOICE, -120, "in the period", &exclusive)
            + said(EXCLUSIVE_VOICE, -30, "after the period");
        let seen = discord_exclusive_news(cast, facts, &readers);
        assert!(seen[0].1.contains("in the period"), "{}", seen[0].1);
        assert!(seen[0].1.contains("after the period"), "{}", seen[0].1);
        assert!(!seen[0].1.contains("notifies only"), "{}", seen[0].1);
        let nell = &seen[1].1;
        assert!(nell.contains("after the period"), "{nell}");
        assert!(!nell.contains("in the period"), "{nell}");
        let ended = ended.to_gregorian_str(hifitime::TimeScale::UTC);
        let minute = &ended[..16];
        assert!(nell.contains("notifies only kit from"), "{nell}");
        assert!(nell.contains(&format!("until {minute}")), "{nell}");
        assert!(
            nell.contains(&format!(
                "shared again: exclusive notifications for kit ended {minute}"
            )),
            "{nell}"
        );
    }

    /// Exclusive periods in two voice channels each notify their own
    /// requester, and a text channel is untouched.
    #[test]
    fn exclusive_periods_on_two_channels_are_independent_and_text_is_untouched() {
        use crate::discord::operations::observed_fragment;
        use serde_json::json;
        let cast = window_cast();
        let readers = [cast.kit, cast.nell, cast.oz];
        let (first, first_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-10),
            minutes_from_now(110),
        )
        .unwrap();
        let (second, second_id) = crate::discord::exclusive_request_fragment(
            OTHER_VOICE,
            cast.nell,
            minutes_from_now(-10),
            minutes_from_now(110),
        )
        .unwrap();
        let text = observed_fragment(
            json!({
                "id": "1431000000000000003", "channel_id": PLAIN_TEXT,
                "guild_id": "100000000000000300", "type": 0, "content": "plain text for all",
                "author": {"id": "100000000000000400", "username": "ada", "global_name": "Ada"},
                "timestamp": "2026-10-24T08:00:00Z", "edited_timestamp": null,
                "attachments": [],
            }),
            |_, _| Ok(Vec::new()),
        )
        .unwrap();
        let facts = first
            + second
            + applied(first_id, -10)
            + applied(second_id, -10)
            + exclusive_said(
                EXCLUSIVE_VOICE,
                -5,
                "kit's fiction",
                &audience(&[first_id], &[cast.kit]),
            )
            + exclusive_said(
                OTHER_VOICE,
                -5,
                "nell's fiction",
                &audience(&[second_id], &[cast.nell]),
            )
            + text;
        let seen = discord_exclusive_news(cast, facts, &readers);
        for (_, text) in &seen {
            assert!(text.contains("plain text for all"), "{text}");
        }
        assert!(seen[0].1.contains("kit's fiction") && !seen[0].1.contains("nell's fiction"));
        assert!(
            seen[0]
                .1
                .contains(&format!("channel {OTHER_VOICE} notifies only nell")),
            "{}",
            seen[0].1
        );
        assert!(seen[1].1.contains("nell's fiction") && !seen[1].1.contains("kit's fiction"));
        assert!(
            seen[1]
                .1
                .contains(&format!("channel {EXCLUSIVE_VOICE} notifies only kit")),
            "{}",
            seen[1].1
        );
        let oz = &seen[2].1;
        assert!(!oz.contains("fiction"), "{oz}");
        assert!(
            oz.contains(&format!("channel {EXCLUSIVE_VOICE} notifies only kit")),
            "{oz}"
        );
        assert!(
            oz.contains(&format!("channel {OTHER_VOICE} notifies only nell")),
            "{oz}"
        );
    }

    /// A request no publisher has applied is pending: others are told it was
    /// requested and that voice is still shared, nothing says it is active or
    /// that the channel notifies only the requester, and what is said there
    /// meanwhile (published shared) reaches everyone.
    #[test]
    fn a_pending_request_is_told_as_requested_never_as_active() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell];
        let (period, _) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-10),
            minutes_from_now(110),
        )
        .unwrap();
        let facts = period + said(EXCLUSIVE_VOICE, -5, "still shared fiction");
        let seen = discord_exclusive_news(cast, facts, &readers);
        let nell = &seen[1].1;
        assert!(
            nell.contains("exclusive notifications requested for kit"),
            "{nell}"
        );
        assert!(nell.contains("pending"), "{nell}");
        assert!(!nell.contains("notifies only"), "{nell}");
        assert!(!nell.to_lowercase().contains("active"), "{nell}");
        for (_, text) in &seen {
            assert!(text.contains("still shared fiction"), "{text}");
        }
    }

    /// An utterance's audience is the intersection over every exclusive
    /// observation of it, sentences included: a final stamped for kit and
    /// nell (as a publisher without the handover fix would) after a sentence
    /// stamped for kit alone reaches kit and never nell.
    #[test]
    fn a_final_never_widens_the_audience_of_its_sentences() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell];
        let (first, first_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-30),
            minutes_from_now(-3),
        )
        .unwrap();
        let (second, second_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.nell,
            minutes_from_now(-3),
            minutes_from_now(60),
        )
        .unwrap();
        let start = at(-5);
        let line = "kit's handover fiction";
        let facts = first
            + second
            + applied(first_id, -30)
            + applied(second_id, -3)
            + exclusive_half(
                start,
                at(-4),
                "kit's half",
                &audience(&[first_id], &[cast.kit]),
            )
            + exclusive_said_by(
                publisher(),
                EXCLUSIVE_VOICE,
                start,
                line,
                &audience(&[first_id, second_id], &[cast.kit, cast.nell]),
            );
        let seen = discord_exclusive_news(cast, facts, &readers);
        assert!(seen[0].1.contains(line), "{}", seen[0].1);
        assert!(!seen[1].1.contains(line), "{}", seen[1].1);
        assert!(!seen[1].1.contains("kit's half"), "{}", seen[1].1);
    }

    /// The end of kit's period while nell's applied period stands in the
    /// same channel does not say the channel is shared again.
    #[test]
    fn an_end_says_shared_again_only_when_no_other_period_stands() {
        let cast = window_cast();
        let readers = [cast.oz];
        let (first, first_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-120),
            minutes_from_now(60),
        )
        .unwrap();
        let (end_record, _) = crate::discord::exclusive_end_fragment(
            [first_id],
            minutes_from_now(-60),
            minutes_from_now(-60),
        )
        .unwrap();
        let (second, second_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.nell,
            minutes_from_now(-50),
            minutes_from_now(60),
        )
        .unwrap();
        let facts = first + applied(first_id, -120) + end_record + second + applied(second_id, -50);
        let oz = &discord_exclusive_news(cast, facts, &readers)[0].1;
        assert!(oz.contains("exclusive notifications for kit ended"), "{oz}");
        assert!(!oz.contains("shared again"), "{oz}");
        assert!(oz.contains("notifies only nell"), "{oz}");
    }

    /// One `discord live` per guild is the supported deployment, and it is
    /// held to that in data: an exclusive line from any publisher but the
    /// one that applied its period, or in a period two publishers applied,
    /// is presented to nobody, its requester included (never widened).
    #[test]
    fn an_exclusive_line_from_another_publisher_is_presented_to_nobody() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell];
        let request = |channel| {
            crate::discord::exclusive_request_fragment(
                channel,
                cast.kit,
                minutes_from_now(-10),
                minutes_from_now(110),
            )
            .unwrap()
        };
        let (first, first_id) = request(EXCLUSIVE_VOICE);
        let (second, second_id) = request(OTHER_VOICE);
        let other = id(151);
        let facts = first
            + applied(first_id, -10)
            + exclusive_said_by(
                other,
                EXCLUSIVE_VOICE,
                at(-5),
                "from a second publisher",
                &audience(&[first_id], &[cast.kit]),
            )
            + second
            + applied(second_id, -10)
            + applied_by(other, second_id, -9)
            + exclusive_said_by(
                publisher(),
                OTHER_VOICE,
                at(-5),
                "in a doubly applied period",
                &audience(&[second_id], &[cast.kit]),
            );
        for (_, text) in discord_exclusive_news(cast, facts, &readers) {
            assert!(!text.contains("from a second publisher"), "{text}");
            assert!(!text.contains("in a doubly applied period"), "{text}");
        }
    }

    /// The publisher of a channel with an applied period publishes only
    /// exclusive lines there while it stands: an ordinary utterance, sentence
    /// or presence line that began then came from another writer (a stale
    /// or second process, or one that predates exclusive voice), and is
    /// presented to nobody. One that began before the period was applied is
    /// shared as ever.
    #[test]
    fn an_ordinary_voice_line_in_an_applied_period_is_presented_to_nobody() {
        let cast = window_cast();
        let readers = [cast.kit, cast.nell];
        let (period, period_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-30),
            minutes_from_now(110),
        )
        .unwrap();
        let facts = period
            + applied(period_id, -10)
            + said(EXCLUSIVE_VOICE, -20, "before it was applied")
            + said(EXCLUSIVE_VOICE, -5, "a stale writer's whole")
            + crate::discord::sentence_fragment(
                EXCLUSIVE_VOICE,
                SPEAKER,
                at(-4),
                at(-3),
                "a stale writer's half",
            )
            .unwrap()
            + crate::discord::presence_fragment(
                EXCLUSIVE_VOICE,
                SPEAKER,
                Some("Ada"),
                crate::discord::Presence::Joined,
                at(-2),
            )
            .unwrap();
        // In another channel, a period that ended two minutes ago: a stale
        // writer's ordinary sentence begun in it and heard after its end is
        // still nobody's.
        let (ended, ended_id) = crate::discord::exclusive_request_fragment(
            OTHER_VOICE,
            cast.kit,
            minutes_from_now(-30),
            minutes_from_now(-2),
        )
        .unwrap();
        let facts = facts
            + ended
            + applied(ended_id, -30)
            + crate::discord::sentence_fragment(
                OTHER_VOICE,
                SPEAKER,
                at(-4),
                at(-1),
                "begun in it, heard after",
            )
            .unwrap()
            + said(OTHER_VOICE, -1, "after it ended");
        for (_, text) in discord_exclusive_news(cast, facts, &readers) {
            assert!(text.contains("before it was applied"), "{text}");
            assert!(text.contains("after it ended"), "{text}");
            for line in [
                "a stale writer's whole",
                "a stale writer's half",
                "joined",
                "begun in it, heard after",
            ] {
                assert!(!text.contains(line), "{text}");
            }
        }
    }

    /// A request pending while another applied period holds the channel is
    /// told as pending behind it, never as voice still being shared.
    #[test]
    fn a_request_pending_behind_a_holder_is_not_told_as_shared() {
        let cast = window_cast();
        let readers = [cast.oz];
        let (first, first_id) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.kit,
            minutes_from_now(-20),
            minutes_from_now(60),
        )
        .unwrap();
        let (second, _) = crate::discord::exclusive_request_fragment(
            EXCLUSIVE_VOICE,
            cast.nell,
            minutes_from_now(-5),
            minutes_from_now(60),
        )
        .unwrap();
        let facts = first + applied(first_id, -20) + second;
        let oz = &discord_exclusive_news(cast, facts, &readers)[0].1;
        assert!(oz.contains("notifies only kit"), "{oz}");
        assert!(
            oz.contains("requested for nell") && oz.contains("pending behind"),
            "{oz}"
        );
        assert!(!oz.contains("still shared"), "{oz}");
    }

    #[test]
    fn cached_attention_reuses_unchanged_sources_across_message_and_receipt_refreshes() {
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), true)
                .await
                .unwrap();

            let ada = *genid();
            let bea = *genid();
            for (person, label) in [(ada, "ada"), (bea, "bea")] {
                let (fragment, _, _) = relations::person_fragment(
                    person,
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
                pile.commit(sources.relations.source, &fixture.signer, fragment)
                    .unwrap();
            }
            sources
                .relations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();

            let now = clock::point_now().unwrap();
            let (goal_frag, goal_id) =
                goals::goal_fragment("ship slice 8", vec!["ada".to_owned()], None, now).unwrap();
            let (note1_frag, note1_id) = goals::note_fragment(
                goal_id,
                "first note",
                vec![],
                vec![],
                vec![],
                Some(bea),
                now,
            )
            .unwrap();
            pile.commit(
                sources.goals.source,
                &fixture.signer,
                goal_frag + note1_frag,
            )
            .unwrap();
            sources
                .goals
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            pile.maintain_attached(sources.goals_status, &fixture.signer)
                .await
                .unwrap();

            let (msg1_frag, msg1_id) =
                message::message_fragment(bea, &message::Recipient::Person(ada), "hello one", now);
            pile.commit(sources.messages.source, &fixture.signer, msg1_frag)
                .unwrap();
            sources
                .messages
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();

            // 1. Initial observation populates all 5 cached slices.
            let snap1 = pile.snapshot().unwrap();
            let mut obs1 = WaitSelection::start(snap1, &sources, None, None)
                .task
                .await
                .unwrap()
                .unwrap();
            let mut cache1 = obs1.attention.take();
            let news1 = {
                let query = obs1.query(&obs1.snapshot);
                prepare_news_once_cached(&query, ada, &mut cache1).unwrap()
            };
            obs1.attention = cache1;
            let News::Report {
                events: events1, ..
            } = news1
            else {
                panic!("expected initial news report");
            };
            assert!(events1.contains(&msg1_id));
            assert!(events1.contains(&note1_id));
            let c1 = obs1.attention.as_ref().unwrap();
            let mail_ptr1 = std::sync::Arc::clone(&c1.mail.as_ref().unwrap().events);
            let teams_ptr1 = std::sync::Arc::clone(&c1.teams.as_ref().unwrap().events);
            let discord_ptr1 = std::sync::Arc::clone(&c1.discord.as_ref().unwrap().events);
            let goals_ptr1 = std::sync::Arc::clone(&c1.goals.as_ref().unwrap().events);

            // 2. One new Message invalidates ONLY the messages slice; all 4 others stay reused by Arc::ptr_eq.
            let (msg2_frag, msg2_id) = message::message_fragment(
                bea,
                &message::Recipient::Person(ada),
                "hello two",
                clock::point_now().unwrap(),
            );
            pile.commit(sources.messages.source, &fixture.signer, msg2_frag)
                .unwrap();
            sources
                .messages
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let snap2 = pile.snapshot().unwrap();
            let mut obs2 = WaitSelection::start(snap2, &sources, Some(&obs1), None)
                .task
                .await
                .unwrap()
                .unwrap();
            {
                let c2 = obs2.attention.as_ref().unwrap();
                assert!(c2.messages.is_none());
                assert!(std::sync::Arc::ptr_eq(
                    &c2.mail.as_ref().unwrap().events,
                    &mail_ptr1
                ));
                assert!(std::sync::Arc::ptr_eq(
                    &c2.teams.as_ref().unwrap().events,
                    &teams_ptr1
                ));
                assert!(std::sync::Arc::ptr_eq(
                    &c2.discord.as_ref().unwrap().events,
                    &discord_ptr1
                ));
                assert!(std::sync::Arc::ptr_eq(
                    &c2.goals.as_ref().unwrap().events,
                    &goals_ptr1
                ));
            }
            let mut cache2 = obs2.attention.take();
            let news2 = {
                let query = obs2.query(&obs2.snapshot);
                prepare_news_once_cached(&query, ada, &mut cache2).unwrap()
            };
            obs2.attention = cache2;
            let News::Report {
                events: events2, ..
            } = news2
            else {
                panic!("expected second news report");
            };
            assert!(events2.contains(&msg2_id));
            assert!(events2.contains(&note1_id));
            let msg_ptr2 = std::sync::Arc::clone(
                &obs2
                    .attention
                    .as_ref()
                    .unwrap()
                    .messages
                    .as_ref()
                    .unwrap()
                    .events,
            );

            // 3. Committing Orient receipts keeps ALL 5 source slices reused and clears pending news.
            let receipts = orient_model::receipt_fragment(
                ada,
                events2.iter().copied(),
                clock::point_now().unwrap(),
            );
            pile.commit(sources.presentations.source, &fixture.signer, receipts)
                .unwrap();
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let snap3 = pile.snapshot().unwrap();
            let mut obs3 = WaitSelection::start(snap3, &sources, Some(&obs2), None)
                .task
                .await
                .unwrap()
                .unwrap();
            {
                let c3 = obs3.attention.as_ref().unwrap();
                assert!(std::sync::Arc::ptr_eq(
                    &c3.messages.as_ref().unwrap().events,
                    &msg_ptr2
                ));
                assert!(std::sync::Arc::ptr_eq(
                    &c3.mail.as_ref().unwrap().events,
                    &mail_ptr1
                ));
                assert!(std::sync::Arc::ptr_eq(
                    &c3.teams.as_ref().unwrap().events,
                    &teams_ptr1
                ));
                assert!(std::sync::Arc::ptr_eq(
                    &c3.discord.as_ref().unwrap().events,
                    &discord_ptr1
                ));
                assert!(std::sync::Arc::ptr_eq(
                    &c3.goals.as_ref().unwrap().events,
                    &goals_ptr1
                ));
            }
            let mut cache3 = obs3.attention.take();
            let news3 = {
                let query = obs3.query(&obs3.snapshot);
                prepare_news_once_cached(&query, ada, &mut cache3).unwrap()
            };
            obs3.attention = cache3;
            assert!(matches!(news3, News::Quiet));

            // 4. One new Goal note invalidates ONLY goals; messages/mail/teams/discord stay reused.
            let (note2_frag, note2_id) = goals::note_fragment(
                goal_id,
                "second note",
                vec![],
                vec![],
                vec![],
                Some(bea),
                clock::point_now().unwrap(),
            )
            .unwrap();
            pile.commit(sources.goals.source, &fixture.signer, note2_frag)
                .unwrap();
            sources
                .goals
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let snap4 = pile.snapshot().unwrap();
            let mut obs4 = WaitSelection::start(snap4, &sources, Some(&obs3), None)
                .task
                .await
                .unwrap()
                .unwrap();
            {
                let c4 = obs4.attention.as_ref().unwrap();
                assert!(c4.goals.is_none());
                assert!(std::sync::Arc::ptr_eq(
                    &c4.messages.as_ref().unwrap().events,
                    &msg_ptr2
                ));
            }
            let mut cache4 = obs4.attention.take();
            let news4 = {
                let query = obs4.query(&obs4.snapshot);
                prepare_news_once_cached(&query, ada, &mut cache4).unwrap()
            };
            obs4.attention = cache4;
            let News::Report {
                events: events4, ..
            } = news4
            else {
                panic!("expected goal note news report");
            };
            assert_eq!(events4, vec![note2_id]);
            pile.close().unwrap();
        });
    }

    #[test]
    fn pending_bulk_path_respects_attributed_and_legacy_receipts() {
        let ada = *genid();
        let bea = *genid();
        let mut view = AttentionView::default();
        let mut receipts = TribleSet::new();
        let mut expected_pending = BTreeSet::new();

        // 10 explicitly presented to ada
        for _ in 0..10 {
            let ev = *genid();
            view.insert(AttentionEvent::Teams(ev));
            receipts += entity! {
                metadata::tag: &crate::schemas::orient::KIND_PRESENTED,
                presentation::persona: ada,
                presentation::event: ev,
            };
        }
        // 5 legacy persona-less receipts (count for every persona)
        for _ in 0..5 {
            let ev = *genid();
            view.insert(AttentionEvent::Teams(ev));
            receipts += entity! {
                metadata::tag: &crate::schemas::orient::KIND_PRESENTED,
                presentation::event: ev,
            };
        }
        // 5 presented ONLY to bea (must stay pending for ada)
        for _ in 0..5 {
            let ev = *genid();
            view.insert(AttentionEvent::Teams(ev));
            expected_pending.insert(ev);
            receipts += entity! {
                metadata::tag: &crate::schemas::orient::KIND_PRESENTED,
                presentation::persona: bea,
                presentation::event: ev,
            };
        }
        // 2 unpresented
        for _ in 0..2 {
            let ev = *genid();
            view.insert(AttentionEvent::Teams(ev));
            expected_pending.insert(ev);
        }
        assert!(view.events.len() > 16);

        let archive = FactArchive::new(vec![
            triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(&receipts),
        ]);
        let got: BTreeSet<Id> = view.pending(&archive, ada).ids().collect();
        assert_eq!(got, expected_pending);
    }

    #[test]
    fn unread_messages_uses_settled_fast_path_despite_unrelated_identity_fork() {
        let ada = *genid();
        let bea = *genid();
        let x = *genid();
        let y = *genid();
        let mut rel = TribleSet::new();
        for (person, label) in [(ada, "ada"), (bea, "bea"), (x, "x"), (y, "y")] {
            let (frag, _, _) = relations::person_fragment(
                person,
                crate::relations::ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            rel += frag.facts().clone();
        }
        // Unrelated forked identity verdict between x and y (same-as + distinct-from).
        let same_frag = relations::identity_verdict_fragment(x, y, true, &[]).unwrap();
        let diff_frag = relations::identity_verdict_fragment(x, y, false, &[]).unwrap();
        rel += same_frag.facts().clone();
        rel += diff_frag.facts().clone();

        let rel_archive = FactArchive::new(vec![
            triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(&rel),
        ]);
        let identities = IdentityIndex::from_relations(&rel_archive);
        assert!(identities.is_settled_for(ada));
        assert!(identities.is_settled_for(bea));
        assert!(!identities.is_settled_for(x));
        assert!(!identities.is_settled_for(y));

        let now = clock::point_now().unwrap();
        let (msg_frag, msg_id) =
            message::message_fragment(bea, &message::Recipient::Person(ada), "hi ada", now);
        let msg_archive = FactArchive::new(vec![
            triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(
                msg_frag.facts(),
            ),
        ]);
        let empty = FactArchive::new(vec![
            triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(
                &TribleSet::new(),
            ),
        ]);
        let fixture = TestPile::new();
        let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
        let snap = pile.snapshot().unwrap();
        let lww = triblespace::core::collection::lww_register::LwwIndex::default()
            .query()
            .unwrap();
        let query = OrientQuery {
            addressed_only: false,
            messages: &msg_archive,
            mail: &empty,
            teams: &empty,
            discord: &empty,
            goals: &empty,
            relations: &rel_archive,
            habits: None,
            presentations: &empty,
            goals_status: &lww,
            payloads: ObservedStore::new(snap),
        };
        let unread = unread_messages(&query, ada).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].id, msg_id);

        // Now settle alias ada2 same-as ada, and add a mixed fork ada2 <-> x
        // plus a message addressed to x: ada must fall back and surface the fork.
        let ada2 = *genid();
        let (ada2_frag, _, _) = relations::person_fragment(
            ada2,
            crate::relations::ProfileInput {
                label: "ada2".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        rel += ada2_frag.facts().clone();
        rel += relations::identity_verdict_fragment(ada, ada2, true, &[])
            .unwrap()
            .facts()
            .clone();
        let settled_people = rel.clone();
        rel += relations::identity_verdict_fragment(ada2, x, true, &[])
            .unwrap()
            .facts()
            .clone();
        rel += relations::identity_verdict_fragment(ada2, x, false, &[])
            .unwrap()
            .facts()
            .clone();
        let rel_forked = FactArchive::new(vec![
            triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(&rel),
        ]);
        let forked_identities = IdentityIndex::from_relations(&rel_forked);
        assert!(!forked_identities.is_settled_for(ada));
        assert!(!forked_identities.is_settled_for(ada2));
        assert!(forked_identities.is_settled_for(bea));

        // The extra recipient on a group send must not turn it into a
        // direct reminder. Exercise both identity paths on the same facts.
        let (mut direct, direct_id) =
            message::message_fragment(ada2, &message::Recipient::Person(ada), "reminder", now);
        direct += entity! { ExclusiveId::force_ref(&direct_id) @
            local_message::from: bea,
            local_message::to: ada2,
        };
        let group = *genid();
        let membership = relations::group_snapshot_fragment(group, "team", &[ada], &[]).unwrap();
        let audience = membership.root().unwrap();
        let (mut broadcast, broadcast_id) = message::message_fragment(
            ada2,
            &message::Recipient::Group {
                anchor: group,
                snapshot: audience,
                basis: crate::schemas::message::GROUP_SNAPSHOT_BASIS_WITNESSED,
            },
            "announcement",
            now,
        );
        broadcast += entity! { ExclusiveId::force_ref(&broadcast_id) @
            local_message::from: bea,
            local_message::to: ada,
        };
        let messages = direct.into_facts() + broadcast.into_facts();
        let mail = archive(&messages);
        let read =
            archive(&(messages + message::read_fragment(direct_id, ada2, None).0.into_facts()));
        for (settled, people) in [(true, settled_people), (false, rel)] {
            let people = archive(&(people + membership.facts().clone()));
            assert_eq!(
                IdentityIndex::from_relations(&people).is_settled_for(ada),
                settled
            );
            let mut check = OrientQuery {
                relations: &people,
                messages: &mail,
                payloads: ObservedStore::new(pile.snapshot().unwrap()),
                ..query
            };
            let rows = unread_messages(&check, ada).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].id, rows[0].from), (direct_id, ada2));
            check.messages = &read;
            assert!(unread_messages(&check, ada).unwrap().is_empty());
        }

        let (msg_to_x, _) =
            message::message_fragment(bea, &message::Recipient::Person(x), "hi x", now);
        let msg_archive_forked = FactArchive::new(vec![
            triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(
                msg_to_x.facts(),
            ),
        ]);
        let snap2 = pile.snapshot().unwrap();
        let query_forked = OrientQuery {
            addressed_only: false,
            messages: &msg_archive_forked,
            mail: &empty,
            teams: &empty,
            discord: &empty,
            goals: &empty,
            relations: &rel_forked,
            habits: None,
            presentations: &empty,
            goals_status: &lww,
            payloads: ObservedStore::new(snap2),
        };
        let err = unread_messages(&query_forked, ada)
            .expect_err("mixed fork touching settled alias ada2 must surface an error");
        assert!(
            format!("{err:#}").contains("unsettled"),
            "expected unsettled fork error, got: {err:#}"
        );
        pile.close().unwrap();
    }

    #[test]
    fn orient_presents_voice_speaker_attribution_for_utterances_and_sentences() {
        use crate::discord::intake::{Done, Work};
        use crate::discord::{Sentence, SpeakerAttribution, UnknownSpeakerReason, Utterance};

        let mut news = VoiceNews::new();
        let voice = VOICE_NEWS_CHANNEL;
        let user = 100000000000000400_u64;
        let jp = id(111);
        let fabio = id(112);

        let identified = Utterance {
            channel: voice,
            user,
            start_ms: 1_790_455_310_000,
            transcript: "did anyone draw a hybrid card?".to_owned(),
            wav: b"RIFF wav".to_vec(),
            attachment: None,
            speaker: Some(SpeakerAttribution::Identified {
                person: jp,
                label: "JP".to_owned(),
                score: 0.22,
                margin: Some(0.09),
            }),
        };
        let unknown = Utterance {
            channel: voice,
            user,
            start_ms: 1_790_455_320_000,
            transcript: "pass the snacks".to_owned(),
            wav: b"RIFF wav2".to_vec(),
            attachment: None,
            speaker: Some(SpeakerAttribution::Unknown {
                reason: UnknownSpeakerReason::AmbiguousMargin,
                best_score: Some(0.16),
                margin: Some(0.01),
            }),
        };
        let live_sentence = Sentence {
            channel: voice,
            user,
            start_ms: 1_790_455_330_000,
            heard_ms: 1_790_455_332_000,
            text: "My turn next.".to_owned(),
            speaker: Some(SpeakerAttribution::Identified {
                person: fabio,
                label: "Fabio".to_owned(),
                score: 0.20,
                margin: Some(0.07),
            }),
        };

        assert_eq!(
            news.intake.handle(Work::Utterance(identified)).unwrap(),
            Done::Stored
        );
        assert_eq!(
            news.intake.handle(Work::Utterance(unknown)).unwrap(),
            Done::Stored
        );
        assert_eq!(
            news.intake.handle(Work::Sentence(live_sentence)).unwrap(),
            Done::Stored
        );

        let News::Report { text, stream, .. } = news.news() else {
            panic!("expected voice news report");
        };
        assert!(
            text.contains("[speaker: JP, score 0.22, margin 0.09]"),
            "{text}"
        );
        assert!(
            text.contains("[speaker: unknown (ambiguous_margin), score 0.16, margin 0.01]"),
            "{text}"
        );
        assert!(
            text.contains("[speaker: Fabio, score 0.20, margin 0.07]"),
            "{text}"
        );
        assert!(
            stream.contains("[voice] 100000000000000400 [speaker: JP, score 0.22, margin 0.09]"),
            "{stream}"
        );
        assert!(
            stream.contains(
                "[voice] 100000000000000400 [speaker: unknown (ambiguous_margin), score 0.16, margin 0.01]"
            ),
            "{stream}"
        );
        assert!(
            stream.contains("[speaker: Fabio, score 0.20, margin 0.07]"),
            "{stream}"
        );
    }

    fn backlog_tai_ns(iso_utc: &str) -> i128 {
        let epoch: Epoch = iso_utc.parse().unwrap();
        interval_key(clock::point(epoch).unwrap()).unwrap()
    }

    fn backlog_point(iso_utc: &str) -> IntervalValue {
        let epoch: Epoch = iso_utc.parse().unwrap();
        clock::point(epoch).unwrap()
    }

    fn add_teams_message(
        facts: &mut Fragment,
        source_id: Id,
        chat_external_id: &str,
        author_id: Id,
        msg_external_id: &str,
        ts_utc: &str,
        body: &str,
    ) -> Id {
        use blobencodings::UTF8String;
        let chat_ext = facts.put::<UTF8String, _>(chat_external_id.to_owned());
        let chat = entity! {
            metadata::tag: teams::kind_chat,
            teams::source: source_id,
            teams::chat_id: chat_ext,
        };
        let chat_id = chat.root().unwrap();
        *facts += chat;

        let msg_ext = facts.put::<UTF8String, _>(msg_external_id.to_owned());
        let logical = entity! {
            metadata::tag: archive::kind_message,
            teams::chat: chat_id,
            teams::message_id: msg_ext,
        };
        let message_id = logical.root().unwrap();
        *facts += logical;

        let present_state: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
            "present".to_owned().to_blob().get_handle();
        let etag = facts.put::<UTF8String, _>(format!("etag-{msg_external_id}"));
        let author_name = facts.put::<UTF8String, _>("Colleague".to_owned());
        let content = facts.put::<UTF8String, _>(body.to_owned());
        let raw = facts.put::<UTF8String, _>("{}".to_owned());
        let pt = backlog_point(ts_utc);
        let obs = entity! {
            metadata::tag: teams::kind_message_observation,
            teams::message: message_id,
            teams::modified_at: pt,
            teams::etag: etag,
        };
        let obs_id = obs.root().unwrap();
        *facts += obs;
        *facts += entity! { ExclusiveId::force_ref(&obs_id) @
            teams::message_state: &present_state,
            metadata::created_at: pt,
            archive::author: author_id,
            teams::author_name: author_name,
            archive::content: content,
            teams::message_raw: raw,
        };
        message_id
    }

    #[test]
    fn teams_backlog_older_than_window_is_summarized_and_receipted_while_recent_stays_verbatim() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use blobencodings::UTF8String;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(211);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let mut teams_facts = Fragment::empty();
            let source_id = id(212);
            let colleague_uid = teams_facts.put::<UTF8String, _>("colleague-1".to_owned());
            let author = entity! {
                metadata::tag: archive::kind_author,
                teams::source: source_id,
                teams::user_id: colleague_uid,
            };
            let author_id = author.root().unwrap();
            teams_facts += author;

            let mut expected_ids = BTreeSet::new();
            let old_specs = [
                ("chat-alpha", "old-1", "2026-11-24T10:00:00 UTC", "old teams line 1"),
                ("chat-beta", "old-2", "2026-11-24T11:00:00 UTC", "old teams line 2"),
                ("chat-alpha", "old-3", "2026-11-24T12:00:00 UTC", "old teams line 3"),
                ("chat-beta", "old-4", "2026-11-24T13:00:00 UTC", "old teams line 4"),
                ("chat-alpha", "old-5", "2026-11-24T14:00:00 UTC", "old teams line 5"),
                ("chat-beta", "old-6", "2026-11-24T15:00:00 UTC", "old teams line 6"),
                ("chat-alpha", "old-7", "2026-11-24T16:00:00 UTC", "old teams line 7"),
            ];
            for (chat, mid, ts, body) in old_specs {
                expected_ids.insert(add_teams_message(
                    &mut teams_facts, source_id, chat, author_id, mid, ts, body,
                ));
            }
            let recent_1 = add_teams_message(
                &mut teams_facts,
                source_id,
                "chat-alpha",
                author_id,
                "new-1",
                "2026-11-24T17:45:00 UTC",
                "fresh teams line 1",
            );
            let recent_2 = add_teams_message(
                &mut teams_facts,
                source_id,
                "chat-beta",
                author_id,
                "new-2",
                "2026-11-24T17:55:00 UTC",
                "fresh teams line 2",
            );
            expected_ids.insert(recent_1);
            expected_ids.insert(recent_2);

            pile.commit(sources.teams.source, &fixture.signer, teams_facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();
            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report {
                text,
                stream,
                events,
                messages_only,
                ..
            } = &news
            else {
                panic!("expected Teams backlog report");
            };
            assert!(!messages_only);
            assert!(
                text.contains(
                    "News: Teams backlog: 7 older message(s) across 2 chat(s) (chat-alpha, chat-beta) from 2026-11-24T10:00:00 UTC to 2026-11-24T16:00:00 UTC (use teams_read to inspect)\n"
                ),
                "{text}"
            );
            assert!(
                stream.contains(
                    "Teams backlog: 7 older message(s) across 2 chat(s) (chat-alpha, chat-beta) from 2026-11-24T10:00:00 UTC to 2026-11-24T16:00:00 UTC (use teams_read to inspect)\n"
                ),
                "{stream}"
            );
            assert!(!text.contains("old teams line"), "{text}");
            assert!(!stream.contains("old teams line"), "{stream}");
            assert!(text.contains("fresh teams line 1"), "{text}");
            assert!(text.contains("fresh teams line 2"), "{text}");
            assert!(stream.contains("fresh teams line 1"), "{stream}");
            assert!(stream.contains("fresh teams line 2"), "{stream}");
            assert_eq!(events.iter().copied().collect::<BTreeSet<_>>(), expected_ids);

            let mut out = Vec::new();
            apply_news_to_writer(&mut pile, &fixture.signer, reader_id, false, &news, "", &mut out)
                .unwrap();
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let after = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            assert!(matches!(after, News::Quiet), "summarized backlog repeated");
            pile.close().unwrap();
        });
    }

    #[test]
    fn discord_backlog_summarizes_without_reading_old_bodies_and_keeps_recent_verbatim() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(213);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let ch1 = "100000000000000210";
            let ch2 = "100000000000000211";
            let bot = "100000000000000910";
            let author = "100000000000000401";
            let mut facts = crate::discord::bot_account_fragment(bot).unwrap();
            facts += crate::discord::intake_fragment(ch1, 100_000_000_000_000_000).unwrap();
            facts += crate::discord::intake_fragment(ch2, 100_000_000_000_000_000).unwrap();

            let make_msg = |mid: &str, ch: &str, ts: &str, content: &str| {
                observed_fragment(
                    json!({
                        "id": mid, "channel_id": ch, "guild_id": "100000000000000300",
                        "type": 0, "content": content,
                        "author": {"id": author, "username": author, "global_name": "JP"},
                        "timestamp": ts, "edited_timestamp": null, "attachments": [],
                    }),
                    |_, _| Ok(Vec::new()),
                )
                .unwrap()
            };
            for (idx, (ch, ts)) in [
                (ch1, "2026-11-24T10:00:00Z"),
                (ch2, "2026-11-24T11:00:00Z"),
                (ch1, "2026-11-24T12:00:00Z"),
                (ch2, "2026-11-24T13:00:00Z"),
                (ch1, "2026-11-24T14:00:00Z"),
                (ch2, "2026-11-24T15:00:00Z"),
            ]
            .into_iter()
            .enumerate()
            {
                facts += make_msg(
                    &format!("10000000000000070{idx}"),
                    ch,
                    ts,
                    &format!("old discord body {idx}"),
                );
            }
            // Seventh old message: valid observation with an UNSTORED content blob
            // handle, proving backlog summarization never fetches old message bodies.
            let ch1_ent = find!(
                ch: Id,
                pattern!(facts.facts(), [{ ?ch @ discord::channel_id: _?h }])
            )
            .next()
            .unwrap();
            let author_ent = find!(
                a: Id,
                pattern!(facts.facts(), [{ _?obs @ metadata::tag: archive::kind_message, archive::author: ?a }])
            )
            .next()
            .unwrap();
            let ghost_anchor = id(214);
            let ghost_content: discord_model::TextHandle =
                "missing old discord body never committed"
                    .to_owned()
                    .to_blob()
                    .get_handle();
            facts += entity! {
                metadata::tag: archive::kind_message,
                discord::message: ghost_anchor,
                discord::channel: ch1_ent,
                archive::author: author_ent,
                metadata::created_at: backlog_point("2026-11-24T16:00:00 UTC"),
                archive::content: ghost_content,
            };

            // One recent message within the 1-hour delivery window.
            facts += make_msg(
                "100000000000000799",
                ch1,
                "2026-11-24T17:50:00Z",
                "fresh discord message right now",
            );

            pile.commit(sources.discord.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report {
                text,
                stream,
                events,
                ..
            } = &news
            else {
                panic!("expected Discord backlog report");
            };
            assert!(
                text.contains(
                    "News: Discord backlog: 7 older message(s) across 2 channel(s) (100000000000000210, 100000000000000211) from 2026-11-24T10:00:00 UTC to 2026-11-24T16:00:00 UTC (use discord_read to inspect)\n"
                ),
                "{text}"
            );
            assert!(
                stream.contains(
                    "Discord backlog: 7 older message(s) across 2 channel(s) (100000000000000210, 100000000000000211) from 2026-11-24T10:00:00 UTC to 2026-11-24T16:00:00 UTC (use discord_read to inspect)\n"
                ),
                "{stream}"
            );
            assert!(!text.contains("old discord body"), "{text}");
            assert!(text.contains("fresh discord message right now"), "{text}");
            assert!(stream.contains("fresh discord message right now"), "{stream}");
            assert_eq!(events.len(), 8);
            assert!(events.contains(&ghost_anchor));

            let mut out = Vec::new();
            apply_news_to_writer(&mut pile, &fixture.signer, reader_id, false, &news, "", &mut out)
                .unwrap();
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let after = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            assert!(matches!(after, News::Quiet), "summarized Discord backlog repeated");
            pile.close().unwrap();
        });
    }

    #[test]
    fn mail_backlog_summarizes_older_unread_and_keeps_recent_verbatim() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(215);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let inbox = id(216);
            let mut mail_facts = Fragment::empty();
            let (cfg_frag, cfg_id) = mail_model::account_config_fragment(
                inbox,
                mail_model::AccountConfigInput {
                    address: "box@example.test".into(),
                    display_name: "Box".into(),
                    imap_endpoint: "imap.example.test:993".into(),
                    smtp_endpoint: "smtp.example.test:465".into(),
                    username: "box@example.test".into(),
                    credential: id(217),
                    enabled: true,
                    quiet: false,
                    predecessors: vec![],
                },
            )
            .unwrap();
            mail_facts += cfg_frag;

            let old_dates = [
                (1u32, "Tue, 24 Nov 2026 10:00:00 +0000"),
                (2, "Tue, 24 Nov 2026 11:00:00 +0000"),
                (3, "Tue, 24 Nov 2026 12:00:00 +0000"),
                (4, "Tue, 24 Nov 2026 13:00:00 +0000"),
                (5, "Tue, 24 Nov 2026 14:00:00 +0000"),
                (6, "Tue, 24 Nov 2026 15:00:00 +0000"),
                (7, "Tue, 24 Nov 2026 16:00:00 +0000"),
            ];
            for (uid, date) in old_dates {
                let raw = format!(
                    "Message-ID: <old-{uid}@example.test>\r\nDate: {date}\r\n\
                     From: sender@example.test\r\nTo: box@example.test\r\n\
                     Subject: old mail subject {uid}\r\n\r\nbody {uid}\r\n"
                );
                mail_facts +=
                    mail_model::imap_publication(inbox, cfg_id, "INBOX", 1, uid, raw.as_bytes())
                        .unwrap()
                        .mail;
            }
            let recent_raw = "Message-ID: <fresh-8@example.test>\r\n\
                Date: Tue, 24 Nov 2026 17:45:00 +0000\r\n\
                From: sender@example.test\r\nTo: box@example.test\r\n\
                Subject: fresh mail subject\r\n\r\nrecent body\r\n";
            mail_facts +=
                mail_model::imap_publication(inbox, cfg_id, "INBOX", 1, 8, recent_raw.as_bytes())
                    .unwrap()
                    .mail;

            pile.commit(sources.mail.source, &fixture.signer, mail_facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report {
                text,
                stream,
                events,
                ..
            } = &news
            else {
                panic!("expected Mail backlog report");
            };
            assert!(
                text.contains(
                    "News: Mail backlog: 7 older message(s) from 2026-11-24T10:00:00 UTC to 2026-11-24T16:00:00 UTC (use mail_list to inspect)\n"
                ),
                "{text}"
            );
            assert!(
                stream.contains(
                    "Mail backlog: 7 older message(s) from 2026-11-24T10:00:00 UTC to 2026-11-24T16:00:00 UTC (use mail_list to inspect)\n"
                ),
                "{stream}"
            );
            assert!(!text.contains("old mail subject"), "{text}");
            assert!(text.contains("fresh mail subject"), "{text}");
            assert!(stream.contains("fresh mail subject"), "{stream}");
            assert_eq!(events.len(), 8);
            pile.close().unwrap();
        });
    }

    #[test]
    fn small_older_batch_stays_verbatim_without_summarizing() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use blobencodings::UTF8String;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(218);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            // 4 old Discord messages + 4 old Teams messages (each <= BACKLOG_VERBATIM_LIMIT = 5).
            let ch = "100000000000000210";
            let bot = "100000000000000910";
            let author = "100000000000000401";
            let mut d_facts = crate::discord::bot_account_fragment(bot).unwrap();
            d_facts += crate::discord::intake_fragment(ch, 100_000_000_000_000_000).unwrap();
            for i in 1..=4 {
                d_facts += observed_fragment(
                    json!({
                        "id": format!("10000000000000080{i}"), "channel_id": ch,
                        "guild_id": "100000000000000300", "type": 0,
                        "content": format!("small old discord {i}"),
                        "author": {"id": author, "username": author, "global_name": "JP"},
                        "timestamp": format!("2026-11-22T1{i}:00:00Z"),
                        "edited_timestamp": null, "attachments": [],
                    }),
                    |_, _| Ok(Vec::new()),
                )
                .unwrap();
            }
            pile.commit(sources.discord.source, &fixture.signer, d_facts)
                .unwrap();

            let mut t_facts = Fragment::empty();
            let source_id = id(219);
            let uid = t_facts.put::<UTF8String, _>("colleague-2".to_owned());
            let t_author = entity! {
                metadata::tag: archive::kind_author,
                teams::source: source_id,
                teams::user_id: uid,
            };
            let t_author_id = t_author.root().unwrap();
            t_facts += t_author;
            for i in 1..=4 {
                add_teams_message(
                    &mut t_facts,
                    source_id,
                    "chat-small",
                    t_author_id,
                    &format!("small-{i}"),
                    &format!("2026-11-22T1{i}:00:00 UTC"),
                    &format!("small old teams {i}"),
                );
            }
            pile.commit(sources.teams.source, &fixture.signer, t_facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report {
                text,
                stream,
                events,
                ..
            } = news
            else {
                panic!("expected verbatim report");
            };
            assert!(!text.contains("backlog:"), "{text}");
            assert!(!stream.contains("backlog:"), "{stream}");
            for i in 1..=4 {
                assert!(text.contains(&format!("small old discord {i}")), "{text}");
                assert!(text.contains(&format!("small old teams {i}")), "{text}");
            }
            assert_eq!(events.len(), 8);
            pile.close().unwrap();
        });
    }

    #[test]
    fn backlog_summary_respects_claimed_page_budget_and_defers_all_its_ids() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            use crate::discord::operations::observed_fragment;
            use serde_json::json;
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(220);
            let peer_id = id(221);
            let mut people = Fragment::empty();
            people += relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            people += relations::person_fragment(
                peer_id,
                relations::ProfileInput {
                    label: "peer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let mut msg_facts = Fragment::empty();
            let body = msg_facts.put("direct colony note".to_owned());
            let env = message::envelope_fragment(
                peer_id,
                reader_id,
                body,
                backlog_point("2026-11-24T17:59:00 UTC"),
                None,
                None,
            );
            let message_id = env.root().unwrap();
            msg_facts += env;
            pile.commit(sources.messages.source, &fixture.signer, msg_facts)
                .unwrap();

            let ch = "100000000000000210";
            let bot = "100000000000000910";
            let author = "100000000000000401";
            let mut d_facts = crate::discord::bot_account_fragment(bot).unwrap();
            d_facts += crate::discord::intake_fragment(ch, 100_000_000_000_000_000).unwrap();
            for i in 0..7 {
                d_facts += observed_fragment(
                    json!({
                        "id": format!("10000000000000090{i}"), "channel_id": ch,
                        "guild_id": "100000000000000300", "type": 0,
                        "content": format!("deferred old discord {i}"),
                        "author": {"id": author, "username": author, "global_name": "JP"},
                        "timestamp": format!("2026-11-24T1{i}:00:00Z"),
                        "edited_timestamp": null, "attachments": [],
                    }),
                    |_, _| Ok(Vec::new()),
                )
                .unwrap();
            }
            pile.commit(sources.discord.source, &fixture.signer, d_facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let page1 = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, 1, now)
            })
            .await
            .unwrap();
            let News::Report {
                text,
                stream,
                events,
                messages_only,
                ..
            } = &page1
            else {
                panic!("expected page 1");
            };
            assert!(*messages_only);
            assert_eq!(events, &vec![message_id]);
            assert!(text.contains("direct colony note"), "{text}");
            assert!(!text.contains("Discord backlog"), "{text}");
            assert!(!stream.contains("Discord backlog"), "{stream}");

            let mut out = Vec::new();
            apply_news_to_writer(
                &mut pile,
                &fixture.signer,
                reader_id,
                false,
                &page1,
                "",
                &mut out,
            )
            .unwrap();
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();

            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let page2 = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report {
                text,
                events,
                messages_only,
                ..
            } = &page2
            else {
                panic!("expected page 2");
            };
            assert!(!messages_only);
            assert!(
                text.contains("News: Discord backlog: 7 older message(s)"),
                "{text}"
            );
            assert_eq!(events.len(), 7);
            assert!(!events.contains(&message_id));

            let mut out = Vec::new();
            apply_news_to_writer(
                &mut pile,
                &fixture.signer,
                reader_id,
                false,
                &page2,
                "",
                &mut out,
            )
            .unwrap();
            sources
                .presentations
                .maintain(&mut pile, &fixture.signer)
                .await
                .unwrap();

            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let page3 = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            assert!(matches!(page3, News::Quiet));
            pile.close().unwrap();
        });
    }

    fn teams_obs_input(
        chat_id: &str,
        message_id: &str,
        author_name: &str,
        content: Option<&str>,
        ts_utc: &str,
        deleted_utc: Option<&str>,
        etag: &str,
    ) -> teams_model::MessageObservationInput {
        let pt = backlog_point(ts_utc);
        teams_model::MessageObservationInput {
            chat_id: chat_id.to_owned(),
            message_id: message_id.to_owned(),
            raw: BTreeSet::from([format!("{{\"id\":\"{message_id}\",\"etag\":\"{etag}\"}}")]),
            author_user_id: Some("colleague-uid".to_owned()),
            author_name: Some(author_name.to_owned()),
            content: content.map(str::to_owned),
            created_at: Some(pt),
            modified_at: pt,
            deleted_at: deleted_utc.map(backlog_point),
            etag: etag.to_owned(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn teams_news_shows_both_unordered_versions_with_conflict_marks() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(230);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let tenant = "tenant.example";
            let src_frag = teams_model::source_fragment(tenant);
            let source_id = src_frag.root().unwrap();
            let (obs1_frag, obs1) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-conflict",
                    "msg-fork",
                    "Alice",
                    Some("first branch text"),
                    "2026-11-24T17:50:00 UTC",
                    None,
                    "etag-1",
                ),
            )
            .unwrap();
            let (obs2_frag, obs2) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-conflict",
                    "msg-fork",
                    "Alice",
                    Some("second branch text"),
                    "2026-11-24T17:50:00 UTC",
                    None,
                    "etag-2",
                ),
            )
            .unwrap();
            let cov1 = teams_model::coverage_fragment(
                source_id,
                1,
                [],
                "https://graph.example/delta",
                "https://graph.example/delta?c=1",
                "delta",
                [obs1],
            )
            .unwrap();
            let cov2 = teams_model::coverage_fragment(
                source_id,
                1,
                [],
                "https://graph.example/delta",
                "https://graph.example/delta?c=2",
                "delta",
                [obs2],
            )
            .unwrap();

            let mut facts = src_frag;
            facts += obs1_frag;
            facts += obs2_frag;
            facts += cov1;
            facts += cov2;
            pile.commit(sources.teams.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report {
                text,
                stream,
                events,
                ..
            } = news
            else {
                panic!("expected Teams conflict news");
            };
            assert_eq!(events.len(), 1);
            assert!(text.contains("first branch text"), "{text}");
            assert!(text.contains("second branch text"), "{text}");
            assert!(text.contains("(version 1 of 2)"), "{text}");
            assert!(text.contains("(version 2 of 2)"), "{text}");
            assert!(stream.contains("first branch text"), "{stream}");
            assert!(stream.contains("second branch text"), "{stream}");
            assert!(stream.contains("(version 1 of 2)"), "{stream}");
            assert!(stream.contains("(version 2 of 2)"), "{stream}");
            pile.close().unwrap();
        });
    }

    #[test]
    fn teams_news_keeps_message_restored_after_earlier_deletion_or_tombstone() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(231);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let tenant = "tenant.example";
            let src_frag = teams_model::source_fragment(tenant);
            let source_id = src_frag.root().unwrap();
            let (obs1_frag, obs1) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-restore",
                    "msg-restore",
                    "Bob",
                    Some("initial text"),
                    "2026-11-24T17:10:00 UTC",
                    None,
                    "etag-1",
                ),
            )
            .unwrap();
            let msg_id = find!(
                m: Id,
                pattern!(obs1_frag.facts(), [{ obs1 @ teams::message: ?m }])
            )
            .next()
            .unwrap();
            let cov1 = teams_model::coverage_fragment(
                source_id,
                1,
                [],
                "https://graph.example/delta",
                "https://graph.example/delta?c=1",
                "delta",
                [obs1],
            )
            .unwrap();
            let cov1_id = cov1.root().unwrap();

            let tomb_frag = entity! {
                metadata::tag: teams::kind_message_tombstone,
                teams::message: msg_id,
            };
            let tomb_id = tomb_frag.root().unwrap();
            let cov2 = teams_model::coverage_fragment(
                source_id,
                2,
                [cov1_id],
                "https://graph.example/delta?c=1",
                "https://graph.example/delta?c=2",
                "delta",
                [tomb_id],
            )
            .unwrap();
            let cov2_id = cov2.root().unwrap();

            let (obs3_frag, obs3) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-restore",
                    "msg-restore",
                    "Bob",
                    Some("restored text"),
                    "2026-11-24T17:50:00 UTC",
                    None,
                    "etag-3",
                ),
            )
            .unwrap();
            let cov3 = teams_model::coverage_fragment(
                source_id,
                3,
                [cov2_id],
                "https://graph.example/delta?c=2",
                "https://graph.example/delta?c=3",
                "delta",
                [obs3],
            )
            .unwrap();

            let mut facts = src_frag;
            facts += obs1_frag;
            facts += cov1;
            facts += tomb_frag;
            facts += cov2;
            facts += obs3_frag;
            facts += cov3;
            pile.commit(sources.teams.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report { text, stream, .. } = news else {
                panic!("restored Teams message was dropped by earlier tombstone");
            };
            assert!(
                text.contains("News: new Teams message from Bob: restored text\n"),
                "{text}"
            );
            assert!(stream.contains("Teams Bob: restored text\n"), "{stream}");
            assert!(!text.contains("concurrent deletion"), "{text}");
            pile.close().unwrap();
        });
    }

    #[test]
    fn teams_news_keeps_message_with_concurrent_deletion_and_marks_it() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(232);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let tenant = "tenant.example";
            let src_frag = teams_model::source_fragment(tenant);
            let source_id = src_frag.root().unwrap();
            let (obs1_frag, obs1) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-concurrent-del",
                    "msg-cd",
                    "Carol",
                    Some("base text"),
                    "2026-11-24T17:10:00 UTC",
                    None,
                    "etag-1",
                ),
            )
            .unwrap();
            let msg_id = find!(
                m: Id,
                pattern!(obs1_frag.facts(), [{ obs1 @ teams::message: ?m }])
            )
            .next()
            .unwrap();
            let cov1 = teams_model::coverage_fragment(
                source_id,
                1,
                [],
                "https://graph.example/delta",
                "https://graph.example/delta?c=1",
                "delta",
                [obs1],
            )
            .unwrap();
            let cov1_id = cov1.root().unwrap();

            // Branch A: edited present version.
            let (obs2_frag, obs2) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-concurrent-del",
                    "msg-cd",
                    "Carol",
                    Some("edited concurrently"),
                    "2026-11-24T17:50:00 UTC",
                    None,
                    "etag-2",
                ),
            )
            .unwrap();
            let cov2a = teams_model::coverage_fragment(
                source_id,
                2,
                [cov1_id],
                "https://graph.example/delta?c=1",
                "https://graph.example/delta?c=2a",
                "delta",
                [obs2],
            )
            .unwrap();

            // Branch B (concurrent with Branch A): source tombstone.
            let tomb_frag = entity! {
                metadata::tag: teams::kind_message_tombstone,
                teams::message: msg_id,
            };
            let tomb_id = tomb_frag.root().unwrap();
            let cov2b = teams_model::coverage_fragment(
                source_id,
                2,
                [cov1_id],
                "https://graph.example/delta?c=1",
                "https://graph.example/delta?c=2b",
                "delta",
                [tomb_id],
            )
            .unwrap();

            let mut facts = src_frag;
            facts += obs1_frag;
            facts += cov1;
            facts += obs2_frag;
            facts += cov2a;
            facts += tomb_frag;
            facts += cov2b;
            pile.commit(sources.teams.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            let News::Report { text, stream, .. } = news else {
                panic!("concurrently edited Teams message was dropped by concurrent tombstone");
            };
            assert!(
                text.contains(
                    "News: new Teams message from Carol (concurrent deletion also observed): edited concurrently\n"
                ),
                "{text}"
            );
            assert!(
                stream.contains(
                    "Teams Carol (concurrent deletion also observed): edited concurrently\n"
                ),
                "{stream}"
            );
            pile.close().unwrap();
        });
    }

    #[test]
    fn teams_news_drops_message_when_deletion_causally_supersedes_present() {
        crate::test_support::clear_ambient_environment();
        runtime().unwrap().block_on(async {
            let fixture = TestPile::new();
            let mut pile = open_store_as(&fixture.path, fixture.signer.verifying_key()).unwrap();
            let sources = OrientSources::open(&test_storage(), &mut pile, &fixture.node(), false)
                .await
                .unwrap();
            let reader_id = id(233);
            let people = relations::person_fragment(
                reader_id,
                relations::ProfileInput {
                    label: "observer".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
            pile.commit(sources.relations.source, &fixture.signer, people)
                .unwrap();

            let tenant = "tenant.example";
            let src_frag = teams_model::source_fragment(tenant);
            let source_id = src_frag.root().unwrap();
            let (obs1_frag, obs1) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-del",
                    "msg-del-tomb",
                    "Dave",
                    Some("soon deleted"),
                    "2026-11-24T17:10:00 UTC",
                    None,
                    "etag-1",
                ),
            )
            .unwrap();
            let msg_id = find!(
                m: Id,
                pattern!(obs1_frag.facts(), [{ obs1 @ teams::message: ?m }])
            )
            .next()
            .unwrap();
            let (obs2_frag, obs2) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-del",
                    "msg-del-obs",
                    "Dave",
                    Some("soon soft deleted"),
                    "2026-11-24T17:10:00 UTC",
                    None,
                    "etag-2",
                ),
            )
            .unwrap();
            let cov1 = teams_model::coverage_fragment(
                source_id,
                1,
                [],
                "https://graph.example/delta",
                "https://graph.example/delta?c=1",
                "delta",
                [obs1, obs2],
            )
            .unwrap();
            let cov1_id = cov1.root().unwrap();

            let tomb_frag = entity! {
                metadata::tag: teams::kind_message_tombstone,
                teams::message: msg_id,
            };
            let tomb_id = tomb_frag.root().unwrap();
            let (del_obs_frag, del_obs) = teams_model::observation_fragment(
                tenant,
                source_id,
                teams_obs_input(
                    "chat-del",
                    "msg-del-obs",
                    "Dave",
                    None,
                    "2026-11-24T17:50:00 UTC",
                    Some("2026-11-24T17:50:00 UTC"),
                    "etag-2-del",
                ),
            )
            .unwrap();
            let cov2 = teams_model::coverage_fragment(
                source_id,
                2,
                [cov1_id],
                "https://graph.example/delta?c=1",
                "https://graph.example/delta?c=2",
                "delta",
                [tomb_id, del_obs],
            )
            .unwrap();

            let mut facts = src_frag;
            facts += obs1_frag;
            facts += obs2_frag;
            facts += cov1;
            facts += tomb_frag;
            facts += del_obs_frag;
            facts += cov2;
            pile.commit(sources.teams.source, &fixture.signer, facts)
                .unwrap();
            maintain_sources(&mut pile, &fixture.signer, &sources)
                .await
                .unwrap();

            let now = backlog_tai_ns("2026-11-24T18:00:00 UTC");
            let observation = observe_current_sources(&mut pile, &sources).unwrap();
            let news = read(&mut pile, &observation.snapshot, |reader| {
                let query = observation.query(reader);
                prepare_news_batch_at(&query, reader_id, &mut None, CLAIMED_NEWS_BYTES, now)
            })
            .await
            .unwrap();
            assert!(
                matches!(news, News::Quiet),
                "causally deleted Teams messages stayed in news"
            );
            pile.close().unwrap();
        });
    }

    #[test]
    fn message_presented_while_older_selection_is_in_flight_is_not_reoffered_at_ready() {
        use super::next::quiet_snapshot_test::{Boundary, Rendezvous};
        use crate::message::operations::{Message, SendOptions};
        use crate::orient::owner_tests::{main_receipt, Fixture};
        use std::sync::mpsc;

        const FINISHED: &str = "stale message selection test finished";
        let f = Fixture::new();
        // Present the initial fixture message so arm starts quiet.
        f.commit_receipts(main_receipt(f.event));

        enum Seen {
            Selection {
                held: bool,
            },
            Offer {
                text: String,
                claim: PresentationClaim,
            },
        }
        let (seen_tx, seen) = mpsc::channel::<Seen>();
        let (release_tx, release) = mpsc::channel::<()>();
        let (reply_tx, reply) = mpsc::channel::<bool>();
        let started_tx = seen_tx.clone();
        let hold = std::sync::Arc::new(SelectionHold::new(
            move |held| {
                let _ = started_tx.send(Seen::Selection { held });
            },
            release,
        ));
        let (window, entered) = Rendezvous::unarmed(Boundary::Ordinary);
        let window = std::sync::Arc::new(window);
        let storage = Storage::new(f.pile.clone(), Some(f.key.clone()));
        let persona = format!("{:x}", f.ada);
        let waiter_hold = hold.clone();
        let waiter_window = window.clone();
        let wait = std::thread::spawn(move || {
            let place = habits::ConditionPlace::of(&storage);
            storage.with_store(|pile, signer, runtime| {
                let claimed = std::cell::RefCell::new(None::<PresentationClaim>);
                let mut claim = |offered: &PresentationClaim| {
                    *claimed.borrow_mut() = Some(offered.clone());
                    Ok(())
                };
                let mut emit = |part| match part {
                    crate::out::Part::Text { text } => {
                        let claim = claimed.borrow_mut().take().expect("an offer has its claim");
                        seen_tx.send(Seen::Offer { text, claim }).unwrap();
                        if reply.recv_timeout(Duration::from_secs(60))? {
                            Ok(())
                        } else {
                            bail!(FINISHED)
                        }
                    }
                    _ => Ok(()),
                };
                let options = WaitOptions {
                    timeout: Some(Duration::from_secs(30)),
                    poll_interval: Duration::from_millis(10),
                    form: NewsForm::Report,
                    evaluate_habits: false,
                    habit_root: None,
                };
                runtime.block_on(observe_wait(
                    false,
                    &storage,
                    pile,
                    &NodeKey::Legacy(signer.clone()),
                    &place,
                    Some(&persona),
                    &options,
                    Duration::from_secs(180),
                    None,
                    true,
                    None,
                    &mut Out::new(&mut emit),
                    Some(&mut claim),
                    Some(&*waiter_window),
                    Some(&waiter_hold),
                ))
            })
        });
        let next = || {
            seen.recv_timeout(Duration::from_secs(30))
                .expect("the wait reports within 30s")
        };

        // 1. Initial arm selection runs and settles quiet, then pause at
        //    Boundary::Ordinary before sending `stale_msg` so its commit and
        //    Rank9 attach are both complete before the held selection snapshots.
        assert!(matches!(next(), Seen::Selection { held: false }));
        let go = window.arm();
        assert_eq!(
            entered.recv_timeout(Duration::from_secs(30)).unwrap(),
            Boundary::Ordinary
        );

        // 2. Send `stale_msg` completely (commit + attach), arm SelectionHold,
        //    and let the wait take the snapshot containing `stale_msg` unreceipted.
        let messages = Message::new(f.pile.clone(), Some(f.key.clone()));
        let sent_stale = messages
            .send(&SendOptions {
                from: "scratch-sender",
                to: "scratch-ada",
                text: "already confirmed while selection in flight",
            })
            .unwrap();
        hold.arm();
        go.send(()).unwrap();
        assert!(matches!(next(), Seen::Selection { held: true }));

        // 3. While that older selection is held, confirm `stale_msg` as presented.
        f.commit_receipts(main_receipt(sent_stale.id));

        // 4. Release the older selection. It must NOT offer `stale_msg`.
        release_tx.send(()).unwrap();

        // 5. Send a second genuinely unpresented message (`fresh_msg`) to prove
        //    the wait is still live and delivers ONLY `fresh_msg`.
        let sent_fresh = messages
            .send(&SendOptions {
                from: "scratch-sender",
                to: "scratch-ada",
                text: "genuinely fresh after stale confirmation",
            })
            .unwrap();

        let (text, claim) = loop {
            match next() {
                Seen::Selection { .. } => continue,
                Seen::Offer { text, claim } => break (text, claim),
            }
        };
        let _ = reply_tx.send(false);
        let _ = wait.join();

        assert!(
            !text.contains("already confirmed while selection in flight"),
            "stale pre-receipt selection re-offered already-presented message: {text}"
        );
        assert!(
            !claim.events.contains(&sent_stale.id),
            "claim repeated already-presented id: {:?}",
            claim.events
        );
        assert!(
            text.contains("genuinely fresh after stale confirmation"),
            "missing fresh message: {text}"
        );
        assert_eq!(claim.events, vec![sent_fresh.id]);
    }

    #[test]
    fn partial_message_confirmation_while_selection_is_in_flight_keeps_unconfirmed_sibling() {
        use super::next::quiet_snapshot_test::{Boundary, Rendezvous};
        use crate::message::operations::{Message, SendOptions};
        use crate::orient::owner_tests::{main_receipt, Fixture};
        use std::sync::mpsc;

        const FINISHED: &str = "partial stale message selection test finished";
        let f = Fixture::new();
        f.commit_receipts(main_receipt(f.event));

        enum Seen {
            Selection {
                held: bool,
            },
            Offer {
                text: String,
                claim: PresentationClaim,
            },
        }
        let (seen_tx, seen) = mpsc::channel::<Seen>();
        let (release_tx, release) = mpsc::channel::<()>();
        let (reply_tx, reply) = mpsc::channel::<bool>();
        let started_tx = seen_tx.clone();
        let hold = std::sync::Arc::new(SelectionHold::new(
            move |held| {
                let _ = started_tx.send(Seen::Selection { held });
            },
            release,
        ));
        let (window, entered) = Rendezvous::unarmed(Boundary::Ordinary);
        let window = std::sync::Arc::new(window);
        let storage = Storage::new(f.pile.clone(), Some(f.key.clone()));
        let persona = format!("{:x}", f.ada);
        let waiter_hold = hold.clone();
        let waiter_window = window.clone();
        let wait = std::thread::spawn(move || {
            let place = habits::ConditionPlace::of(&storage);
            storage.with_store(|pile, signer, runtime| {
                let claimed = std::cell::RefCell::new(None::<PresentationClaim>);
                let mut claim = |offered: &PresentationClaim| {
                    *claimed.borrow_mut() = Some(offered.clone());
                    Ok(())
                };
                let mut emit = |part| match part {
                    crate::out::Part::Text { text } => {
                        let claim = claimed.borrow_mut().take().expect("an offer has its claim");
                        seen_tx.send(Seen::Offer { text, claim }).unwrap();
                        if reply.recv_timeout(Duration::from_secs(60))? {
                            Ok(())
                        } else {
                            bail!(FINISHED)
                        }
                    }
                    _ => Ok(()),
                };
                let options = WaitOptions {
                    timeout: Some(Duration::from_secs(30)),
                    poll_interval: Duration::from_millis(10),
                    form: NewsForm::Report,
                    evaluate_habits: false,
                    habit_root: None,
                };
                runtime.block_on(observe_wait(
                    false,
                    &storage,
                    pile,
                    &NodeKey::Legacy(signer.clone()),
                    &place,
                    Some(&persona),
                    &options,
                    Duration::from_secs(180),
                    None,
                    true,
                    None,
                    &mut Out::new(&mut emit),
                    Some(&mut claim),
                    Some(&*waiter_window),
                    Some(&waiter_hold),
                ))
            })
        });
        let next = || {
            seen.recv_timeout(Duration::from_secs(30))
                .expect("the wait reports within 30s")
        };

        assert!(matches!(next(), Seen::Selection { held: false }));
        let go = window.arm();
        assert_eq!(
            entered.recv_timeout(Duration::from_secs(30)).unwrap(),
            Boundary::Ordinary
        );

        let messages = Message::new(f.pile.clone(), Some(f.key.clone()));
        let sent_confirmed = messages
            .send(&SendOptions {
                from: "scratch-sender",
                to: "scratch-ada",
                text: "confirmed sibling while held",
            })
            .unwrap();
        let sent_remaining = messages
            .send(&SendOptions {
                from: "scratch-sender",
                to: "scratch-ada",
                text: "still unpresented sibling",
            })
            .unwrap();
        hold.arm();
        go.send(()).unwrap();
        assert!(matches!(next(), Seen::Selection { held: true }));

        // Confirm ONLY the first message while the selection holding both is paused.
        f.commit_receipts(main_receipt(sent_confirmed.id));
        release_tx.send(()).unwrap();

        let (text, claim) = loop {
            match next() {
                Seen::Selection { .. } => continue,
                Seen::Offer { text, claim } => break (text, claim),
            }
        };
        let _ = reply_tx.send(false);
        let _ = wait.join();

        assert!(
            !text.contains("confirmed sibling while held"),
            "re-offered confirmed sibling: {text}"
        );
        assert!(
            text.contains("still unpresented sibling"),
            "dropped unconfirmed sibling: {text}"
        );
        assert_eq!(claim.events, vec![sent_remaining.id]);
    }
}


/// Pure read-only Knowledge (standing `cover` beliefs + topic/author readings) and
/// Goals (`orient goals --doing-limit {d} --todo-limit {t}` + Horizons) rendered from
/// one already-frozen [`FacultySnapshot`], matching `orient wake --pairs` without
/// writing, maintaining, or opening a second store.
#[derive(Clone, Debug, Default)]
pub struct FrozenWakeSupplemental {
    pub pairs: Vec<(String, String)>,
    pub uncovered_foundations: BTreeSet<(CollectionHandle, [u8; 32])>,
    pub missing_blobs: usize,
    pub unavailable_attachments: usize,
}

fn canonical_latest_handle(source: Collection<SimpleArchive>) -> CollectionHandle {
    let mut scratch = triblespace::core::repo::memoryrepo::MemoryRepo::for_host(
        ed25519_dalek::SigningKey::from_bytes(&[0u8; 32]).verifying_key(),
    );
    scratch
        .attach(source, triblespace::core::collection::latest::latest_states(metadata::supersedes.id()))
        .expect("canonical latest_states descriptor")
        .handle()
}

fn canonical_goals_status_handle(source: Collection<SimpleArchive>) -> CollectionHandle {
    let mut scratch = triblespace::core::repo::memoryrepo::MemoryRepo::for_host(
        ed25519_dalek::SigningKey::from_bytes(&[0u8; 32]).verifying_key(),
    );
    goals::status_register_for_source(&mut scratch, source)
        .expect("canonical goals status LWW descriptor")
        .handle()
}

fn canonical_knowledge_topic_handle(source: Collection<SimpleArchive>) -> CollectionHandle {
    let mut scratch = triblespace::core::repo::memoryrepo::MemoryRepo::for_host(
        ed25519_dalek::SigningKey::from_bytes(&[0u8; 32]).verifying_key(),
    );
    knowledge_model::recall::topic_index(&mut scratch, source)
        .expect("canonical knowledge topic BM25 descriptor")
        .handle()
}

/// Render the supplemental Knowledge and Goals wake pairs from one frozen snapshot
/// using exact canonical attachments (`LatestBlob`, `PortableBM25Blob`, and Goals'
/// `status_of` + `created_at` `LwwRegisterBlob`). Never writes, maintains, or scans
/// `attached_to`.
#[allow(clippy::too_many_arguments)]
pub fn render_frozen_wake_supplemental(
    snapshot: &triblespace::core::repo::pile::PileSnapshot,
    knowledge: Option<(
        Collection<SimpleArchive>,
        &FactArchive,
        &Support<SimpleArchive>,
    )>,
    goals_input: Option<(
        Collection<SimpleArchive>,
        &FactArchive,
        &Support<SimpleArchive>,
    )>,
    about: Option<&str>,
    preferred_author: Option<Id>,
    memory_budget_chars: usize,
    doing_limit: usize,
    todo_limit: usize,
) -> Result<FrozenWakeSupplemental> {
    use std::cell::Cell;
    use triblespace::core::collection::latest::{LatestBlob, LatestIndex};
    use triblespace_search::portable_bm25::PortableBM25Blob;

    let mut out = FrozenWakeSupplemental::default();
    let missing_count = Cell::new(0usize);
    let unreadable = |error: &anyhow::Error| -> Option<String> {
        let err: &(dyn std::error::Error + 'static) = error.as_ref();
        if triblespace::core::repo::recovery_chain(err)
            .any(|e| e.downcast_ref::<MissingBlob>().is_some())
        {
            missing_count.set(missing_count.get() + 1);
            return Some("not resident".to_owned());
        }
        if let Some(view_err) = triblespace::core::repo::recovery_chain(err)
            .find_map(|e| e.downcast_ref::<anybytes::view::ViewError>())
        {
            missing_count.set(missing_count.get() + 1);
            return Some(format!("undecodable: {view_err}"));
        }
        None
    };

    let record_extra = |out: &mut FrozenWakeSupplemental,
                        handle: CollectionHandle,
                        residual: &Support<SimpleArchive>,
                        already_unread: &Support<SimpleArchive>| {
        for member in residual.members() {
            if !already_unread.contains(member) {
                out.uncovered_foundations.insert((handle, member.raw));
            }
        }
    };

    if let Some((source, facts, unread_facts)) = knowledge {
        let latest_handle = canonical_latest_handle(source);
        match Collection::<LatestBlob>::open(snapshot, latest_handle) {
            Ok(latest_col) => {
                let selected = snapshot
                    .attached_acquiring(latest_col)
                    .context("select stored Knowledge supersession index")?;
                record_extra(&mut out, source.handle(), selected.residual(), unread_facts);
                let latest_index = selected
                    .view::<LatestIndex>()
                    .context("read stored Knowledge supersession index")?;

                let cover_beliefs =
                    knowledge_model::cover_fragments(snapshot, facts, &latest_index, &unreadable)?;
                let mut shown = BTreeSet::new();
                for belief in cover_beliefs.beliefs {
                    let Some(show) = belief.show else {
                        continue;
                    };
                    if !shown.insert(belief.revision) {
                        continue;
                    }
                    let command = if belief.sole_head {
                        format!("knowledge show {:x}", belief.revision)
                    } else {
                        format!("knowledge show --exact {:x}", belief.revision)
                    };
                    out.pairs.push((command, show));
                }

                let topic_query = about.map(str::trim).filter(|s| !s.is_empty());
                if topic_query.is_some() || preferred_author.is_some() {
                    let ranked = if let Some(query) = topic_query {
                        let bm25_handle = canonical_knowledge_topic_handle(source);
                        match Collection::<PortableBM25Blob>::open(snapshot, bm25_handle) {
                            Ok(bm25_col) => {
                                let bm25_sel = snapshot
                                    .attached_acquiring(bm25_col)
                                    .context("select stored Knowledge topic BM25 index")?;
                                record_extra(
                                    &mut out,
                                    source.handle(),
                                    bm25_sel.residual(),
                                    unread_facts,
                                );
                                let index = bm25_sel
                                    .view::<knowledge_model::recall::TopicIndex>()
                                    .context("read stored Knowledge topic BM25 index")?;
                                knowledge_model::recall::ranked_bodies(&index, query)
                                    .unwrap_or_default()
                            }
                            Err(_) => {
                                if !source.admitted(snapshot)?.is_empty() {
                                    out.unavailable_attachments += 1;
                                }
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    let cover_opts = CoverOpts {
                        about: about.map(str::to_owned),
                        preferred_author,
                        ..CoverOpts::plain(memory_budget_chars)
                    };
                    let topic = knowledge_model::recall::TopicReadings::select(
                        snapshot,
                        facts,
                        &latest_index,
                        &ranked,
                        &cover_opts,
                        true,
                        &unreadable,
                    )?;
                    for (revision, show) in topic.pages {
                        out.pairs
                            .push((format!("knowledge show --exact {revision:x}"), show));
                    }
                }
            }
            Err(_) => {
                if !source.admitted(snapshot)?.is_empty() {
                    out.unavailable_attachments += 1;
                }
            }
        }
    }

    if let Some((source, facts, unread_facts)) = goals_input {
        let status_handle = canonical_goals_status_handle(source);
        match Collection::<LwwRegisterBlob>::open(snapshot, status_handle) {
            Ok(status_col) => {
                let selected = snapshot
                    .attached_acquiring(status_col)
                    .context("select stored Goals LWW status register")?;
                record_extra(&mut out, source.handle(), selected.residual(), unread_facts);
                let lww_query = selected
                    .view::<LwwIndex>()
                    .context("read stored Goals LWW status register")?
                    .query()?;
                let query = GoalsQuery {
                    goals: facts,
                    goals_status: &lww_query,
                    payloads: snapshot.clone(),
                };
                let (mut goals_text, _) =
                    render_native_goals_goals(&query, doing_limit, todo_limit, &unreadable)?;
                goals_text.push_str(&render_native_horizons(&query, &unreadable)?);
                out.pairs
                    .push((goals_command(doing_limit, todo_limit), goals_text));
            }
            Err(_) => {
                if !source.admitted(snapshot)?.is_empty() {
                    out.unavailable_attachments += 1;
                }
            }
        }
    }

    out.missing_blobs = missing_count.get();
    Ok(out)
}
