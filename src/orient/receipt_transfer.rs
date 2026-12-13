//! Carry one persona's evidence of presentation from one receipt root to
//! another, when that persona's zooid moves between hosts.
//!
//! Receipt roots are signer-private (`collection_names::private_policy`): the
//! old host's key can read its root and nobody else's, the new host's key can
//! write its root and nobody else's. So a move is two halves, each run with its
//! own host's key, and the bytes between them are an ordinary SimpleArchive.
//! The CLI binds them with the archive's digest, which the operator carries
//! from the exporting host separately (the archive itself proves nothing:
//! a valid archive with invented events would suppress real news).
//!
//! - [`export`] on the old host. It refuses while an owner on this host holds
//!   the persona's owner lock (something here still delivers for it), and
//!   while the persona's delivery ledger here holds an offered delivery
//!   (settlement records receipts before it marks a delivery settled, so
//!   nothing else can still be unrecorded). Neither proves the moving run has
//!   ended: that stays the operator's check. It brings the receipt projection
//!   forward and selects exactly the receipts that count for the persona
//!   there. A receipt scoped to the persona is copied as it is. One naming
//!   nobody counted there for every persona of that signer; it is written
//!   scoped to the moving persona, so in the new root it speaks for nobody
//!   else. Event ids and exact (habit, due_at) pairs are kept, with every
//!   observation time. A receipt whose shape is ambiguous (several events,
//!   several habits or instants, an event and a habit, or other personas
//!   beside this one) is left out and counted: it can only cost a duplicate.
//!   No receipt changes on this host; the export may bring the receipt
//!   projection forward and creates the owner lock file if it was missing.
//! - [`adopt`] on the new host. Every subject in the archive must be one
//!   intrinsic receipt for exactly this persona, of exactly one shape, with
//!   nothing but observation times beside it; otherwise nothing is adopted.
//!   Only what this root does not already hold is committed; a repeat
//!   commits nothing.
//!
//! Only evidence of presentation travels. Nothing is baselined: an event the
//! old host never presented (one that arrived between stop and start) stays
//! news. A receipt the export could not read is simply absent, so the worst
//! case is a duplicate, never suppressed news. Delivery ledgers and custody
//! stay local to their host. The reverse move is the same two halves the
//! other way.

use super::*;

/// What [`export`] selected.
#[derive(Debug)]
pub struct ReceiptExport {
    pub persona: Id,
    /// Receipts scoped to `persona`, ready for [`adopt`].
    pub facts: TribleSet,
    /// Distinct presented events.
    pub events: usize,
    /// Distinct presented (habit, due_at) occurrences.
    pub due: usize,
    /// Source receipts that named nobody and are now scoped to `persona`.
    pub unscoped: usize,
    /// Receipts that counted for `persona` but were ambiguous (several events,
    /// habits or instants, or several personas besides it), left out: their
    /// events may be shown again after the move.
    pub ambiguous: usize,
    /// Why the receipt projection could not be brought forward, if it could
    /// not: receipts committed since its last upkeep are then left out, and
    /// may be presented again after the move.
    pub lag: Option<String>,
}

/// What [`adopt`] recorded.
#[derive(Debug, PartialEq, Eq)]
pub struct ReceiptAdoption {
    /// Distinct events and due occurrences in the archive.
    pub events: usize,
    pub due: usize,
    /// Receipts this root did not hold yet, in full or in part.
    pub added: usize,
    /// Receipts it already held with every observation time.
    pub already: usize,
}

/// What one receipt says was presented.
#[derive(Clone, Copy)]
enum Shape {
    Event(Id),
    Due(Id, IntervalValue),
}

/// One receipt's shape, if it has exactly one: one event and no habit or
/// instant, or one habit and one instant and no event. Several values would
/// make a find a Cartesian product of claims nobody made together.
fn shape<F: TriblePattern>(facts: &F, receipt: Id) -> Option<Shape> {
    let events: Vec<Id> = find!(
        event: Id,
        pattern!(facts, [{ receipt @ presentation::event: ?event }])
    )
    .take(2)
    .collect();
    let habits: Vec<Id> = find!(
        habit: Id,
        pattern!(facts, [{ receipt @ presentation::habit: ?habit }])
    )
    .take(2)
    .collect();
    let instants: Vec<IntervalValue> = find!(
        due_at: IntervalValue,
        pattern!(facts, [{ receipt @ presentation::due_at: ?due_at }])
    )
    .take(2)
    .collect();
    match (events.as_slice(), habits.as_slice(), instants.as_slice()) {
        ([event], [], []) => Some(Shape::Event(*event)),
        ([], [habit], [due_at]) => Some(Shape::Due(*habit, *due_at)),
        _ => None,
    }
}

fn personas_of<F: TriblePattern>(facts: &F, receipt: Id) -> Vec<Id> {
    find!(
        named: Id,
        pattern!(facts, [{ receipt @ presentation::persona: ?named }])
    )
    .collect()
}

/// The intrinsic receipt saying `shape` was presented to `persona`.
fn receipt_entity(persona: Id, shape: Shape) -> Fragment {
    match shape {
        Shape::Event(event) => entity! {
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &persona,
            presentation::event: &event,
        },
        Shape::Due(habit, due_at) => entity! {
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &persona,
            presentation::habit: &habit,
            presentation::due_at: &due_at,
        },
    }
}

/// Where this host's owner of a persona keeps its lock and delivery ledger,
/// for [`export`] to check. Named explicitly: a default or mistyped directory
/// holds no lock and no ledger, and would let an export pass beside an active
/// delivery (Astra's review of 57747b1d).
pub struct OwnerCheck<'a> {
    /// The owner directory, which must exist. For an Erlkönig node it is
    /// `<data-dir>/orient` of the node that delivered for the persona.
    pub owner_dir: &'a Path,
    /// The pile path the owner keys its lock and ledger on.
    pub pile: &'a Path,
    /// Refuse when the persona has no delivery ledger there. Only a persona
    /// no claimed owner on this host ever delivered for has none.
    pub ledger_required: bool,
}

pub(super) async fn export(
    routing: &Storage,
    pile: &mut FacultyStore,
    signer: &SigningKey,
    persona: &str,
    owner: Option<OwnerCheck<'_>>,
) -> Result<ReceiptExport> {
    let persona = resolve(routing, pile, signer, persona).await?;
    // Held for the export: no owner here delivers for this persona meanwhile.
    let _owner = match owner {
        Some(check) => Some(check_owner(&check, persona)?),
        None => None,
    };
    let receipts = ReceiptSource::open(routing, pile, signer).await?;
    // Read through the projection a selector reads, brought forward first. A
    // receipt it cannot attach is left out: a duplicate later, never a
    // suppression.
    let lag = receipts
        .maintain(pile, signer)
        .await
        .err()
        .map(|error| format!("{error:#}"));
    let snapshot = pile
        .snapshot()
        .context("freeze Orient receipts for export")?;
    let observed = receipts.observe(&snapshot)?;
    let facts = observed.view();

    let mut out = Fragment::empty();
    let mut events = BTreeSet::new();
    let mut due = BTreeSet::new();
    let (mut unscoped, mut ambiguous) = (0, 0);
    for receipt in find!(
        receipt: Id,
        pattern!(facts, [{ ?receipt @ metadata::tag: &KIND_PRESENTED }])
    ) {
        let named = personas_of(facts, receipt);
        if !named.is_empty() && !named.contains(&persona) {
            continue;
        }
        if named.len() > 1 {
            // It names this persona and others: whom it speaks for is unclear.
            ambiguous += 1;
            continue;
        }
        let Some(shape) = shape(facts, receipt) else {
            ambiguous += 1;
            continue;
        };
        unscoped += usize::from(named.is_empty());
        match shape {
            Shape::Event(event) => events.insert(event),
            Shape::Due(habit, due_at) => due.insert((habit, due_at)),
        };
        out += with_times(receipt_entity(persona, shape), observed_at(facts, receipt));
    }
    Ok(ReceiptExport {
        persona,
        facts: out.facts().clone(),
        events: events.len(),
        due: due.len(),
        unscoped,
        ambiguous,
        lag,
    })
}

pub(super) async fn adopt(
    routing: &Storage,
    pile: &mut FacultyStore,
    signer: &SigningKey,
    persona: &str,
    facts: &TribleSet,
) -> Result<ReceiptAdoption> {
    let persona = resolve(routing, pile, signer, persona).await?;
    let receipts = check_export(facts, persona)?;

    let source = ReceiptSource::open(routing, pile, signer).await?;
    // Read what this root already holds through its projection, brought
    // forward first; if that fails, a receipt it holds may be committed again,
    // which changes nothing it says.
    let _ = source.maintain(pile, signer).await;
    let snapshot = pile
        .snapshot()
        .context("freeze Orient receipts for adoption")?;
    let observed = source.observe(&snapshot)?;
    let here = observed.view();

    let mut out = Fragment::empty();
    let mut events = BTreeSet::new();
    let mut due = BTreeSet::new();
    let (mut added, mut already) = (0, 0);
    for (receipt, shape) in receipts {
        match shape {
            Shape::Event(event) => events.insert(event),
            Shape::Due(habit, due_at) => due.insert((habit, due_at)),
        };
        let held = exists!(pattern!(here, [{ receipt @ metadata::tag: &KIND_PRESENTED }]));
        let missing_times: Vec<IntervalValue> = observed_at(facts, receipt)
            .into_iter()
            .filter(|time| !exists!(pattern!(here, [{ receipt @ metadata::created_at: time }])))
            .collect();
        if held && missing_times.is_empty() {
            already += 1;
            continue;
        }
        added += 1;
        if !held {
            out += receipt_entity(persona, shape);
        }
        if !missing_times.is_empty() {
            out +=
                entity! { ExclusiveId::force_ref(&receipt) @ metadata::created_at*: missing_times };
        }
    }
    if !out.facts().is_empty() {
        require_presentation_write(&pile.snapshot()?, source.source, signer)?;
        pile.commit(source.source, signer, out)
            .context("commit adopted Orient receipts")?;
        // The zooid starts here next: its selector reads the projection, so
        // bring it forward now rather than at the maintainer's next pass.
        source.maintain(pile, signer).await.context(
            "adopted receipts are committed, but their projection was not brought forward",
        )?;
    }
    Ok(ReceiptAdoption {
        events: events.len(),
        due: due.len(),
        added,
        already,
    })
}

/// Every subject of an export is one intrinsic receipt for exactly
/// `persona`, of exactly one shape, with only observation times beside it.
/// Anything else means the archive is not this persona's export, and nothing
/// of it is adopted.
fn check_export(facts: &TribleSet, persona: Id) -> Result<Vec<(Id, Shape)>> {
    let allowed: BTreeSet<Id> = [
        metadata::tag.id(),
        metadata::created_at.id(),
        presentation::persona.id(),
        presentation::event.id(),
        presentation::habit.id(),
        presentation::due_at.id(),
    ]
    .into();
    let mut subjects = BTreeSet::new();
    for trible in facts.iter() {
        if !allowed.contains(trible.a()) {
            bail!(
                "{:x} carries attribute {:x}: not a receipt export",
                trible.e(),
                trible.a()
            );
        }
        subjects.insert(*trible.e());
    }
    let mut receipts = Vec::with_capacity(subjects.len());
    for receipt in subjects {
        let tags: Vec<Id> = find!(
            tag: Id,
            pattern!(facts, [{ receipt @ metadata::tag: ?tag }])
        )
        .collect();
        if tags.as_slice() != [KIND_PRESENTED] {
            bail!("{receipt:x} is not a receipt: it must carry exactly one presentation tag");
        }
        let named = personas_of(facts, receipt);
        if named.as_slice() != [persona] {
            bail!(
                "receipt {receipt:x} names another persona ({}), not {persona:x}: this export is not for this persona",
                if named.is_empty() {
                    "none".to_owned()
                } else {
                    named.iter().map(|id| fmt_id(*id)).collect::<Vec<_>>().join(", ")
                }
            );
        }
        let Some(shape) = shape(facts, receipt) else {
            bail!("receipt {receipt:x} is ambiguous: not exactly one event or one (habit, due_at)");
        };
        if receipt_entity(persona, shape).root() != Some(receipt) {
            bail!("receipt {receipt:x} is not the intrinsic receipt of what it names");
        }
        receipts.push((receipt, shape));
    }
    Ok(receipts)
}

/// Take the persona's owner lock and refuse on an offered delivery, in the
/// directory the operator named, which must exist.
fn check_owner(check: &OwnerCheck<'_>, persona: Id) -> Result<crate::orient::delivery::OwnerLock> {
    if !check.owner_dir.is_dir() {
        bail!(
            "owner directory {} does not exist: name the directory where this host's owner keeps its locks and ledgers (an Erlkönig node's <data-dir>/orient)",
            check.owner_dir.display()
        );
    }
    let ledger = crate::orient::ledger::DeliveryLedger::path(check.owner_dir, check.pile, persona)?;
    if check.ledger_required && !ledger.is_dir() {
        bail!(
            "no delivery ledger for {persona:x} at {}: if no owner on this host ever delivered for this persona, say so explicitly with --no-delivery-ledger",
            ledger.display()
        );
    }
    let owner = crate::orient::delivery::OwnerLock::acquire(check.owner_dir, check.pile, persona)
        .context(
            "an owner on this host still delivers for this persona: stop it before exporting its receipts",
        )?;
    // An offered delivery may already be in the zooid's context with its
    // receipts still unrecorded: exporting now would leave them behind.
    crate::orient::ledger::DeliveryLedger::refuse_if_held(check.owner_dir, check.pile, persona)?;
    Ok(owner)
}

async fn resolve(
    routing: &Storage,
    pile: &mut FacultyStore,
    signer: &SigningKey,
    persona: &str,
) -> Result<Id> {
    let relations =
        OrientSource::open(routing, pile, signer, RELATIONS_SCOPE_ID, "Relations").await?;
    let snapshot = pile
        .snapshot()
        .context("freeze Relations for a receipt move")?;
    let relations = relations.observe(&snapshot)?;
    resolve_resident_persona(relations.view(), &snapshot, persona)
        .context("resolve the moving persona from resident Relations")
}

/// Every observation time of a receipt: annotations of its identity.
fn observed_at<F: TriblePattern>(facts: &F, receipt: Id) -> Vec<IntervalValue> {
    find!(
        created: IntervalValue,
        pattern!(facts, [{ receipt @ metadata::created_at: ?created }])
    )
    .collect()
}

/// An intrinsic receipt with its observation times attached.
fn with_times(receipt: Fragment, times: Vec<IntervalValue>) -> Fragment {
    let id = receipt.root().expect("one receipt entity");
    let mut fragment = receipt;
    if !times.is_empty() {
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at*: times };
    }
    fragment
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orient::delivery::{OwnerBusy, OwnerLock};
    use crate::orient::ledger::{
        Binding, DeliveryEntry, DeliveryLedger, DeliveryState, HeldDeliveries,
    };

    /// One host: its own pile, its own key, its own signer-private receipt root.
    struct Host {
        store: FacultyStore,
        signer: SigningKey,
        receipts: ReceiptSource,
        path: PathBuf,
        _directory: tempfile::TempDir,
    }

    impl Host {
        fn new(seed: u8) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("host.pile");
            std::fs::File::create(&path).unwrap();
            let signer = SigningKey::from_bytes(&[seed; 32]);
            let mut store = crate::storage::open_store_as(&path, signer.verifying_key()).unwrap();
            let receipts = ReceiptSource::register(&mut store, &signer).unwrap();
            Self {
                store,
                signer,
                receipts,
                path,
                _directory: directory,
            }
        }

        fn record(&mut self, facts: Fragment) {
            self.store
                .commit(self.receipts.source, &self.signer, facts)
                .unwrap();
        }

        /// The receipt projection as a selector reads it, brought forward first.
        fn presented(&mut self) -> FactArchive {
            test_block_on(self.receipts.maintain(&mut self.store, &self.signer)).unwrap();
            let snapshot = self.store.snapshot().unwrap();
            self.receipts.observe(&snapshot).unwrap().view
        }

        fn source_facts(&mut self) -> TribleSet {
            self.store
                .snapshot()
                .unwrap()
                .collection(self.receipts.source)
                .unwrap()
                .view::<TribleSet>()
                .unwrap()
        }

        fn export(&mut self, persona: Id) -> Result<ReceiptExport> {
            test_block_on(export(
                &test_storage(),
                &mut self.store,
                &self.signer,
                &fmt_id(persona),
                None,
            ))
        }

        fn export_owned(
            &mut self,
            persona: Id,
            owners: &Path,
            ledger_required: bool,
        ) -> Result<ReceiptExport> {
            let path = self.path.clone();
            test_block_on(export(
                &test_storage(),
                &mut self.store,
                &self.signer,
                &fmt_id(persona),
                Some(OwnerCheck {
                    owner_dir: owners,
                    pile: &path,
                    ledger_required,
                }),
            ))
        }

        fn adopt(&mut self, persona: Id, facts: &TribleSet) -> Result<ReceiptAdoption> {
            test_block_on(adopt(
                &test_storage(),
                &mut self.store,
                &self.signer,
                &fmt_id(persona),
                facts,
            ))
        }

        /// Adopting `facts` fails and the receipt root does not change. (A
        /// first call on a scratch pile may register its Relations collection;
        /// that is the fixture's standalone routing, not an adoption.)
        fn refuses(&mut self, persona: Id, facts: &TribleSet) -> String {
            let before = self.source_facts();
            let error = self.adopt(persona, facts).unwrap_err();
            assert_eq!(self.source_facts(), before);
            format!("{error:#}")
        }
    }

    fn due_at(since: i64) -> IntervalValue {
        clock::point(Epoch::from_tai_seconds(since as f64)).unwrap()
    }

    fn at(seconds: f64) -> IntervalValue {
        clock::point(Epoch::from_unix_seconds(seconds)).unwrap()
    }

    /// Astra's rehearsal (goal ad12ea7f, note 266ded83): two receipt roots,
    /// two personas, one shared event, one due occurrence, one new event
    /// between stop and start; then a repeat, and the reverse move.
    #[test]
    fn a_moving_persona_keeps_what_it_was_shown_and_nothing_else_changes() {
        let mut sky = Host::new(81);
        let mut stars = Host::new(82);
        let (moving, other) = (*fucid(), *fucid());
        // `shared` was presented to both personas, `unscoped` by a receipt
        // naming nobody, `other_only` to the other persona only. `arrived`
        // came in after the old run stopped: no receipt anywhere.
        let (shared, unscoped, other_only, arrived) = (*fucid(), *fucid(), *fucid(), *fucid());
        let (habit, unscoped_habit) = (*fucid(), *fucid());
        let (since, unscoped_since) = (1_800_000_000_i64, 1_800_000_600_i64);
        let (shown, again) = (at(1_765_000_000.0), at(1_765_000_010.0));
        sky.record(orient_model::receipt_fragment(moving, [shared], shown));
        sky.record(orient_model::receipt_fragment(moving, [shared], again));
        sky.record(orient_model::receipt_fragment(
            other,
            [shared, other_only],
            shown,
        ));
        sky.record(super::super::tests::unscoped_receipt_fragment(
            [unscoped],
            shown,
        ));
        sky.record(orient_model::habit_receipt_fragment(
            moving,
            [(habit, due_at(since))],
            shown,
        ));
        sky.record(super::super::tests::unscoped_habit_receipt_fragment(
            [(unscoped_habit, due_at(unscoped_since))],
            shown,
        ));
        let sky_before = sky.source_facts();

        let moved = sky.export(moving).unwrap();
        assert_eq!(moved.persona, moving);
        assert_eq!(
            (moved.events, moved.due, moved.unscoped, moved.ambiguous),
            (2, 2, 2, 0)
        );
        assert!(moved.lag.is_none(), "{:?}", moved.lag);
        assert_eq!(
            stars.adopt(moving, &moved.facts).unwrap(),
            ReceiptAdoption {
                events: 2,
                due: 2,
                added: 4,
                already: 0
            }
        );

        let there = stars.presented();
        for event in [shared, unscoped] {
            assert!(
                event_presented(&there, moving, event),
                "the moving persona was shown {event:x} on the old host"
            );
        }
        assert!(habit_due_presented(&there, moving, habit, since));
        assert!(habit_due_presented(
            &there,
            moving,
            unscoped_habit,
            unscoped_since
        ));
        assert!(
            !event_presented(&there, moving, arrived),
            "an event that arrived between stop and start stays news"
        );
        assert!(!event_presented(&there, moving, other_only));
        for event in [shared, unscoped, other_only, arrived] {
            assert!(
                !event_presented(&there, other, event),
                "the other persona's news is untouched: {event:x}"
            );
        }
        assert!(!habit_due_presented(&there, other, habit, since));
        assert!(
            !habit_due_presented(&there, other, unscoped_habit, unscoped_since),
            "an unscoped receipt speaks only for the moving persona in its new root"
        );
        // Every observation time travels with its receipt.
        let shared_receipt = orient_model::receipt_fragment(moving, [shared], shown)
            .root()
            .unwrap();
        let times: BTreeSet<IntervalValue> = find!(
            created: IntervalValue,
            pattern!(&there, [{ shared_receipt @ metadata::created_at: ?created }])
        )
        .collect();
        assert_eq!(times, BTreeSet::from([shown, again]));
        assert_eq!(sky.source_facts(), sky_before, "the old root is only read");

        // A repeat commits nothing at all.
        let before = stars.store.snapshot().unwrap();
        assert_eq!(
            stars.adopt(moving, &moved.facts).unwrap(),
            ReceiptAdoption {
                events: 2,
                due: 2,
                added: 0,
                already: 4
            }
        );
        assert!(stars
            .store
            .snapshot()
            .unwrap()
            .changes_since(&before)
            .is_empty());

        // The reverse move carries the same evidence back.
        let back = stars.export(moving).unwrap();
        assert_eq!(back.facts, moved.facts, "a moved history is a fixed point");
        assert_eq!(back.unscoped, 0);
        sky.adopt(moving, &back.facts).unwrap();
        let home = sky.presented();
        assert!(event_presented(&home, moving, shared));
        assert!(event_presented(&home, moving, unscoped));
        assert!(habit_due_presented(&home, moving, habit, since));
        assert!(!event_presented(&home, moving, arrived));
        assert!(event_presented(&home, other, other_only));
    }

    /// CC's case: the new root already holds some of the persona's own
    /// receipts. Adopting neither drops nor duplicates them: the receipt it
    /// holds with all its times is left alone, one missing a time gets only
    /// that time, and its own receipt the archive doesn't name is untouched.
    #[test]
    fn adopting_into_a_root_that_already_holds_some_of_the_persona_s_receipts() {
        let mut sky = Host::new(88);
        let mut stars = Host::new(89);
        let moving = *fucid();
        let (both, later, old, own) = (*fucid(), *fucid(), *fucid(), *fucid());
        let (first, second) = (at(10.0), at(20.0));
        sky.record(orient_model::receipt_fragment(moving, [both, old], first));
        sky.record(orient_model::receipt_fragment(moving, [later], first));
        sky.record(orient_model::receipt_fragment(moving, [later], second));
        stars.record(orient_model::receipt_fragment(moving, [both, later], first));
        stars.record(orient_model::receipt_fragment(moving, [own], second));
        let before = stars.source_facts();

        let moved = sky.export(moving).unwrap();
        assert_eq!(
            stars.adopt(moving, &moved.facts).unwrap(),
            ReceiptAdoption {
                events: 3,
                due: 0,
                added: 2,
                already: 1
            }
        );
        let after = stars.source_facts();
        assert!(
            before.difference(&after).is_empty(),
            "nothing it held is dropped"
        );
        let expected = before.clone()
            + orient_model::receipt_fragment(moving, [old], first)
                .facts()
                .clone()
            + orient_model::receipt_fragment(moving, [later], second)
                .facts()
                .clone();
        assert_eq!(after, expected, "only what it did not hold is added");
        let there = stars.presented();
        for event in [both, later, old, own] {
            assert!(event_presented(&there, moving, event));
        }
    }

    #[test]
    fn export_refuses_while_this_host_holds_an_offered_delivery_or_an_owner() {
        let mut sky = Host::new(83);
        let moving = *fucid();
        let event = *fucid();
        sky.record(orient_model::receipt_fragment(moving, [event], at(1.0)));
        let owners = tempfile::tempdir().unwrap();
        let ledger = DeliveryLedger::open(owners.path(), &sky.path, moving).unwrap();
        let binding = Binding {
            id: *fucid(),
            workspace: *fucid(),
            persona: moving,
            run: None,
            conversation: "conversation".to_owned(),
        };
        let delivery = *fucid();
        ledger
            .offer(&DeliveryEntry {
                delivery,
                binding: binding.clone(),
                claim: PresentationClaim {
                    observer: moving,
                    collection: sky.receipts.source.handle(),
                    events: vec![*fucid()],
                    habits: Vec::new(),
                },
                report: "News".to_owned(),
                claimed_at: 0,
                state: DeliveryState::Offered,
                withdrawal: None,
            })
            .unwrap();
        let error = sky.export_owned(moving, owners.path(), true).unwrap_err();
        assert!(
            error.downcast_ref::<HeldDeliveries>().is_some(),
            "{error:#}"
        );
        ledger.release(&binding, delivery).unwrap();
        assert_eq!(
            sky.export_owned(moving, owners.path(), true)
                .unwrap()
                .events,
            1
        );

        // A mistyped or omitted owner directory holds no lock and no ledger:
        // refused, never taken as "nothing held".
        let typo = owners.path().join("orinet");
        let error = sky.export_owned(moving, &typo, true).unwrap_err();
        assert!(format!("{error:#}").contains("does not exist"), "{error:#}");
        assert!(!typo.exists(), "a refused export creates no directory");
        // A real directory without this persona's ledger: refused unless the
        // operator says no owner here ever delivered for it.
        let empty = tempfile::tempdir().unwrap();
        let error = sky.export_owned(moving, empty.path(), true).unwrap_err();
        assert!(
            format!("{error:#}").contains("no delivery ledger"),
            "{error:#}"
        );
        assert_eq!(
            sky.export_owned(moving, empty.path(), false)
                .unwrap()
                .events,
            1
        );

        let owner = OwnerLock::acquire(owners.path(), &sky.path, moving).unwrap();
        for ledger_required in [true, false] {
            let error = sky
                .export_owned(moving, owners.path(), ledger_required)
                .unwrap_err();
            assert!(error.downcast_ref::<OwnerBusy>().is_some(), "{error:#}");
        }
        drop(owner);
        assert_eq!(
            sky.export_owned(moving, owners.path(), true)
                .unwrap()
                .events,
            1
        );
    }

    /// A receipt whose bytes are not here cannot be read, so it is not
    /// exported: the moved zooid may see that event again, and nothing unseen
    /// is ever marked.
    #[test]
    fn a_receipt_the_export_cannot_read_is_left_out_not_invented() {
        let mut sky = Host::new(86);
        let mut stars = Host::new(87);
        let (moving, read, absent) = (*fucid(), *fucid(), *fucid());
        sky.record(orient_model::receipt_fragment(moving, [read], at(1.0)));
        let payload = orient_model::receipt_fragment(moving, [absent], at(2.0));
        let data: triblespace::core::blob::Blob<SimpleArchive> =
            triblespace::core::blob::IntoBlob::to_blob(payload.facts().clone());
        triblespace::core::collection::CollectionStore::insert(
            &mut sky.store,
            triblespace::core::collection::CollectionRecord::Commit(
                triblespace::core::collection::CollectionCommit::sign(
                    &sky.signer,
                    sky.receipts.source.handle(),
                    triblespace::core::inline::encodings::hash::Handle::<SimpleArchive>::to_hash(
                        data.get_handle(),
                    ),
                    triblespace::core::collection::empty_metadata_handle(),
                ),
            ),
        )
        .unwrap();
        let moved = sky.export(moving).unwrap();
        assert_eq!(moved.events, 1);
        stars.adopt(moving, &moved.facts).unwrap();
        let there = stars.presented();
        assert!(event_presented(&there, moving, read));
        assert!(!event_presented(&there, moving, absent));
    }

    /// An ambiguous source receipt (two events, or a habit with two instants)
    /// is left out and counted, never multiplied into claims.
    #[test]
    fn export_leaves_out_ambiguous_receipts() {
        let mut sky = Host::new(90);
        let moving = *fucid();
        let (plain, first, second, habit) = (*fucid(), *fucid(), *fucid(), *fucid());
        sky.record(orient_model::receipt_fragment(moving, [plain], at(1.0)));
        let (two_events, two_instants) = (*fucid(), *fucid());
        let (one, two) = (due_at(1), due_at(2));
        sky.record(entity! { ExclusiveId::force_ref(&two_events) @
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &moving,
            presentation::event*: [&first, &second],
        });
        sky.record(entity! { ExclusiveId::force_ref(&two_instants) @
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &moving,
            presentation::habit: &habit,
            presentation::due_at*: [&one, &two],
        });
        let (shared_receipt, other) = (*fucid(), *fucid());
        sky.record(entity! { ExclusiveId::force_ref(&shared_receipt) @
            metadata::tag: &KIND_PRESENTED,
            presentation::persona*: [&moving, &other],
            presentation::event: &first,
        });
        let moved = sky.export(moving).unwrap();
        assert_eq!((moved.events, moved.due, moved.ambiguous), (1, 0, 3));
        assert_eq!(sky.export(other).unwrap().ambiguous, 1);
        assert_eq!(
            moved.facts,
            orient_model::receipt_fragment(moving, [plain], at(1.0))
                .facts()
                .clone()
        );
    }

    #[test]
    fn adopt_refuses_anything_but_this_persona_s_intrinsic_receipts() {
        let mut sky = Host::new(84);
        let mut stars = Host::new(85);
        let (moving, other, event, habit) = (*fucid(), *fucid(), *fucid(), *fucid());
        let good = orient_model::receipt_fragment(moving, [event], at(1.0));

        sky.record(orient_model::receipt_fragment(other, [event], at(1.0)));
        let wrong = sky.export(other).unwrap();
        assert_eq!(wrong.events, 1);
        assert!(stars
            .refuses(moving, &wrong.facts)
            .contains("names another persona"));

        // A valid archive that is not a receipt export at all.
        let unrelated_tag = *fucid();
        let unrelated = TribleSet::from(entity! { metadata::tag: &unrelated_tag });
        assert!(stars.refuses(moving, &unrelated).contains("not a receipt"));
        // An empty export (the persona was never shown anything) records
        // nothing and commits nothing.
        let before = stars.store.snapshot().unwrap();
        assert_eq!(
            stars.adopt(moving, &TribleSet::new()).unwrap(),
            ReceiptAdoption {
                events: 0,
                due: 0,
                added: 0,
                already: 0
            }
        );
        assert!(stars
            .store
            .snapshot()
            .unwrap()
            .changes_since(&before)
            .is_empty());
        // One good receipt beside a bad one: nothing of it is adopted.
        let extra =
            good.facts().clone() + TribleSet::from(entity! { metadata::tag: &unrelated_tag });
        stars.refuses(moving, &extra);

        // A subject naming an extra persona, or two shapes, or two events.
        let id = good.root().unwrap();
        let extra_persona = good.facts().clone()
            + TribleSet::from(entity! { ExclusiveId::force_ref(&id) @
                presentation::persona: &other,
            });
        assert!(stars
            .refuses(moving, &extra_persona)
            .contains("names another persona"));
        let instant = due_at(1);
        let mixed = good.facts().clone()
            + TribleSet::from(entity! { ExclusiveId::force_ref(&id) @
                presentation::habit: &habit,
                presentation::due_at: &instant,
            });
        assert!(stars.refuses(moving, &mixed).contains("ambiguous"));
        let second_event = *fucid();
        let two_events = good.facts().clone()
            + TribleSet::from(entity! { ExclusiveId::force_ref(&id) @
                presentation::event: &second_event,
            });
        assert!(stars.refuses(moving, &two_events).contains("ambiguous"));
        // An invented subject id for a well-formed receipt.
        let stranger = *fucid();
        let invented = TribleSet::from(entity! { ExclusiveId::force_ref(&stranger) @
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &moving,
            presentation::event: &event,
        });
        assert!(stars.refuses(moving, &invented).contains("intrinsic"));

        assert!(!event_presented(&stars.presented(), moving, event));
        assert_eq!(stars.adopt(moving, good.facts()).unwrap().added, 1);
    }
}
