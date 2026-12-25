//! A host's durable record of Orient reports offered across a boundary whose
//! acceptance arrives later, as a separate confirmation (a provider
//! conversation behind an MCP stream).
//!
//! This is local continuation state, not part of the presentation ledger: it
//! is never replicated and records no Presented. Only settlement writes
//! ordinary receipts, through [`super::Orient::present`], into the receipt
//! collection the claim was prepared for. One directory per (pile, persona)
//! on this host, beside the owner lock, holds one file per delivery:
//!
//! - `offered`: written and synced before any byte of the report leaves this
//!   process. While the offering owner waits it is in flight; once that owner
//!   is gone it is uncertain, because whether the report was presented is not
//!   known here.
//! - `settled`: the bound conversation confirmed its complete write; the
//!   claim's receipts were recorded first.
//! - `handled`: every message was acknowledged by the observer independently
//!   of transport evidence. Whether the provider presented it remains unknown.
//! - `released`: an operator reconciled it as not presented; its events may
//!   be selected again.
//! - `withdrawn`: the trusted transport proved it was never handed to the
//!   recipient (a durable record that it was only prepared, fenced against
//!   every producer before it was read), and the owner withdrew it under its
//!   owner lock, keeping that evidence. Its events may be selected again. Not
//!   a release: no operator decided it, and no operator release rewrites it.
//!
//! While any delivery for (pile, persona) is `offered`, no owner on this host
//! delivers for that persona ([`HeldDeliveries`]): the selector knows only
//! Presented, so another owner would offer the same events again.

use super::delivery::OwnerLock;
use super::PresentationClaim;
use anyhow::{bail, Context, Result};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use triblespace::prelude::*;

/// What the delivery is bound to, as the host's authority resolved it. The
/// id is the stable delivery identity of this (workspace, persona, run,
/// conversation); it is not a credential and not an MCP session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub id: Id,
    pub workspace: Id,
    pub persona: Id,
    /// The Spawn run this conversation belongs to. `None` for a conversation
    /// with no run, such as a hosted window: an exact part of the binding,
    /// never a wildcard, so a binding without a run matches only bindings
    /// without one. Nothing else (a launcher or grant instance id) stands in.
    pub run: Option<Id>,
    pub conversation: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryState {
    Offered,
    Handled,
    Settled,
    Released,
    Withdrawn,
}

impl DeliveryState {
    fn label(self) -> &'static str {
        match self {
            Self::Handled => "handled",
            Self::Offered => "offered",
            Self::Settled => "settled",
            Self::Released => "released",
            Self::Withdrawn => "withdrawn",
        }
    }
    fn parse(label: &str) -> Result<Self> {
        Ok(match label {
            "handled" => Self::Handled,
            "offered" => Self::Offered,
            "settled" => Self::Settled,
            "released" => Self::Released,
            "withdrawn" => Self::Withdrawn,
            other => bail!("unknown Orient delivery state {other:?}"),
        })
    }
}

/// One delivery: the exact complete report, the claim whose receipts its
/// settlement records, and the binding it was offered to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryEntry {
    pub delivery: Id,
    pub binding: Binding,
    pub claim: PresentationClaim,
    pub report: String,
    /// TAI seconds when it was written as offered.
    pub claimed_at: i64,
    pub state: DeliveryState,
    /// The transport's evidence that it was never handed off, once
    /// [`DeliveryLedger::withdraw`] withdrew it; `None` before.
    pub withdrawal: Option<String>,
}

/// How a confirmation ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Settlement {
    Settled,
    AlreadySettled,
}

/// The delivery is not one this binding may see: unknown, or another's.
/// Deliberately the same answer for both.
#[derive(Debug)]
pub struct UnknownDelivery;
impl fmt::Display for UnknownDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no such Orient delivery for this binding")
    }
}
impl std::error::Error for UnknownDelivery {}

/// An operator released it as not presented; it can no longer be confirmed.
#[derive(Debug)]
pub struct ReleasedDelivery;
impl fmt::Display for ReleasedDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this Orient delivery was released as not presented")
    }
}
impl std::error::Error for ReleasedDelivery {}

/// Its transport proved it was never handed off and it was withdrawn; it can
/// no longer be confirmed.
#[derive(Debug)]
pub struct WithdrawnDelivery;
impl fmt::Display for WithdrawnDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this Orient delivery was withdrawn as never handed off")
    }
}
impl std::error::Error for WithdrawnDelivery {}

/// Offered deliveries on this host hold the persona: no owner here delivers
/// for it until they are settled or released.
#[derive(Debug)]
pub struct HeldDeliveries {
    pub ledger: PathBuf,
    /// The unresolved delivery ids, so a refusal names what holds it.
    pub deliveries: Vec<Id>,
}
impl fmt::Display for HeldDeliveries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Orient deliveries offered from this host are unresolved, so no owner here delivers for this persona until an operator settles or releases them: "
        )?;
        for (index, delivery) in self.deliveries.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{delivery:x}")?;
        }
        write!(f, " (ledger {})", self.ledger.display())
    }
}
impl std::error::Error for HeldDeliveries {}

pub struct DeliveryLedger {
    dir: PathBuf,
}

impl DeliveryLedger {
    /// `<owner_dir>/orient-<persona>-<pile>.deliveries`, named exactly as the
    /// owner lock is, so a symlinked pile and its target share one ledger.
    pub fn path(owner_dir: &Path, pile: &Path, persona: Id) -> Result<PathBuf> {
        let lock = OwnerLock::path(owner_dir, pile, persona)?;
        Ok(lock.with_extension("deliveries"))
    }

    pub fn open(owner_dir: &Path, pile: &Path, persona: Id) -> Result<Self> {
        let dir = Self::path(owner_dir, pile, persona)?;
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Refuse while anything is offered. A missing ledger holds nothing.
    pub fn refuse_if_held(owner_dir: &Path, pile: &Path, persona: Id) -> Result<()> {
        let dir = Self::path(owner_dir, pile, persona)?;
        if !dir.exists() {
            return Ok(());
        }
        let ledger = Self { dir };
        let deliveries: Vec<Id> = ledger
            .unresolved()?
            .into_iter()
            .map(|entry| entry.delivery)
            .collect();
        if !deliveries.is_empty() {
            return Err(HeldDeliveries {
                ledger: ledger.dir,
                deliveries,
            }
            .into());
        }
        Ok(())
    }

    /// Serialize state transitions of this ledger across threads and
    /// processes of this host. Readers need no lock: every write is a rename.
    fn lock(&self) -> Result<std::fs::File> {
        let path = self.dir.join("ledger.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        Ok(file)
    }

    fn file(&self, delivery: Id) -> PathBuf {
        self.dir.join(format!("{delivery:x}.json"))
    }

    /// Write `entry`, synced, before returning. Used for the first offer and
    /// for every later transition, always as one rename.
    fn write(&self, entry: &DeliveryEntry) -> Result<()> {
        let path = self.file(entry.delivery);
        let tmp = self.dir.join(format!("{:x}.tmp", entry.delivery));
        let bytes = serde_json::to_vec(&encode(entry)).context("encode Orient delivery")?;
        {
            let mut file =
                std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .with_context(|| format!("write {}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &path).with_context(|| format!("rename to {}", path.display()))?;
        std::fs::File::open(&self.dir)
            .and_then(|dir| dir.sync_all())
            .with_context(|| format!("sync {}", self.dir.display()))?;
        Ok(())
    }

    /// Record a new offer. Refuses an id that already exists.
    pub fn offer(&self, entry: &DeliveryEntry) -> Result<()> {
        if entry.state != DeliveryState::Offered {
            bail!("a new Orient delivery is written as offered");
        }
        let _lock = self.lock()?;
        if self.file(entry.delivery).exists() {
            bail!("Orient delivery {:x} already exists", entry.delivery);
        }
        self.write(entry)
    }

    pub fn get(&self, delivery: Id) -> Result<Option<DeliveryEntry>> {
        let path = self.file(delivery);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
        decode(&value)
            .with_context(|| format!("decode {}", path.display()))
            .map(Some)
    }

    /// Every entry, in delivery-id order.
    pub fn entries(&self) -> Result<Vec<DeliveryEntry>> {
        let mut ids = Vec::new();
        for item in
            std::fs::read_dir(&self.dir).with_context(|| format!("list {}", self.dir.display()))?
        {
            let name = item?.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(id) = name.strip_suffix(".json").and_then(Id::from_hex) {
                ids.push(id);
            }
        }
        ids.sort();
        let mut entries = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(entry) = self.get(id)? {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    pub fn unresolved(&self) -> Result<Vec<DeliveryEntry>> {
        Ok(self
            .entries()?
            .into_iter()
            .filter(|entry| entry.state == DeliveryState::Offered)
            .collect())
    }

    /// Settle `delivery` for `binding`: `record` (the receipts, through the
    /// claim's original route) runs first, then the state becomes settled.
    /// Exactly once on this host: a repeat answers [`Settlement::AlreadySettled`]
    /// and records nothing. A crash between the two leaves it offered; the
    /// repeat records again, which adds no receipt (receipts are intrinsic).
    pub fn settle(
        &self,
        binding: &Binding,
        delivery: Id,
        record: impl FnOnce(&PresentationClaim) -> Result<()>,
    ) -> Result<Settlement> {
        let _lock = self.lock()?;
        let mut entry = self.owned(binding, delivery)?;
        match entry.state {
            DeliveryState::Handled => bail!("independently handled delivery cannot be settled"),
            DeliveryState::Settled => return Ok(Settlement::AlreadySettled),
            DeliveryState::Released => return Err(ReleasedDelivery.into()),
            DeliveryState::Withdrawn => return Err(WithdrawnDelivery.into()),
            DeliveryState::Offered => {}
        }
        record(&entry.claim)?;
        entry.state = DeliveryState::Settled;
        self.write(&entry)?;
        Ok(Settlement::Settled)
    }

    /// An operator's reconciliation: `delivery` was not presented, so its
    /// events may be selected again. Settled deliveries cannot be released.
    /// Binding-checked like settlement; never reachable by a bridge.
    pub fn release(&self, binding: &Binding, delivery: Id) -> Result<()> {
        let _lock = self.lock()?;
        let mut entry = self.owned(binding, delivery)?;
        match entry.state {
            DeliveryState::Handled => bail!("independently handled delivery cannot be released"),
            DeliveryState::Released => Ok(()),
            DeliveryState::Settled => bail!("a settled Orient delivery cannot be released"),
            DeliveryState::Withdrawn => bail!("a withdrawn Orient delivery stays withdrawn"),
            DeliveryState::Offered => {
                entry.state = DeliveryState::Released;
                self.write(&entry)
            }
        }
    }

    /// The owner's withdrawal of `delivery`: its trusted transport proved it
    /// was never handed to the recipient, and `evidence` says how (kept on the
    /// entry). Its events may be selected again. Only the holder of this
    /// ledger's own owner lock withdraws, through the entry's own binding;
    /// a repeat is a no-op, and a settled or released delivery refuses.
    /// Never an operator release, and not reachable by a bridge.
    pub fn withdraw(
        &self,
        owner: &OwnerLock,
        binding: &Binding,
        delivery: Id,
        evidence: &str,
    ) -> Result<()> {
        if owner.file().with_extension("deliveries") != self.dir {
            bail!("only this ledger's owner withdraws its deliveries");
        }
        if evidence.trim().is_empty() {
            bail!("a withdrawal names the transport's evidence");
        }
        let _lock = self.lock()?;
        let mut entry = self.owned(binding, delivery)?;
        match entry.state {
            DeliveryState::Handled => bail!("independently handled delivery cannot be withdrawn"),
            DeliveryState::Withdrawn => Ok(()),
            DeliveryState::Settled => bail!("a settled Orient delivery cannot be withdrawn"),
            DeliveryState::Released => bail!("a released Orient delivery cannot be withdrawn"),
            DeliveryState::Offered => {
                entry.state = DeliveryState::Withdrawn;
                entry.withdrawal = Some(evidence.to_owned());
                self.write(&entry)
            }
        }
    }

    /// Reconcile a fenced predecessor without asserting a presentation or
    /// a non-delivery. Finish the matching handoff first. A crash before
    /// the ledger write leaves the same offer held for an idempotent retry.
    pub fn finish_read_messages(
        &self,
        owner: &OwnerLock,
        original: &DeliveryEntry,
        orient: &super::Orient,
        finish_handoff: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if owner.file().with_extension("deliveries") != self.dir
            || Self::path(
                self.dir.parent().context("missing owner directory")?,
                orient.pile_path(),
                original.binding.persona,
            )? != self.dir
            || original.claim.observer != original.binding.persona
            || original.binding.run.is_none()
            || original.state != DeliveryState::Offered
        {
            bail!("read recovery requires the original run and its owner");
        }
        if !orient.messages_read(&original.claim)? {
            bail!("incomplete Message acknowledgement evidence; delivery remains held");
        }
        let _lock = self.lock()?;
        let mut entry = self.owned(&original.binding, original.delivery)?;
        if entry != *original {
            bail!("delivery changed during read recovery");
        }
        finish_handoff()?;
        entry.state = DeliveryState::Handled;
        self.write(&entry)
    }

    /// Explicit operator reconciliation for an `Offered` delivery whose
    /// original run is fenced with no custody and whose sidecar never left
    /// `Prepared`. Acquires the ledger lock, verifies the exact original
    /// `binding` (including its `run`), withdraws the sidecar first, and
    /// records `Withdrawn` with `evidence`. An interruption after the sidecar
    /// write leaves `(Withdrawn, Offered)` and retries cleanly to
    /// `(Withdrawn, Withdrawn)`.
    pub fn reconcile_fenced_prepared(
        &self,
        owner: &OwnerLock,
        binding: &Binding,
        delivery: Id,
        evidence: &str,
        withdraw_handoff: impl FnOnce(&DeliveryEntry) -> Result<()>,
    ) -> Result<()> {
        if owner.file().with_extension("deliveries") != self.dir {
            bail!("only this ledger's owner reconciles its deliveries");
        }
        if binding.run.is_none() {
            bail!("prepared reconciliation requires the original run");
        }
        if evidence.trim().is_empty() {
            bail!("a withdrawal names the reconciliation evidence");
        }
        let _lock = self.lock()?;
        let mut entry = self.owned(binding, delivery)?;
        if entry.claim.observer != binding.persona {
            bail!("delivery observer does not match binding persona");
        }
        match entry.state {
            DeliveryState::Handled => bail!("independently handled delivery cannot be withdrawn"),
            DeliveryState::Settled => bail!("a settled Orient delivery cannot be withdrawn"),
            DeliveryState::Released => bail!("a released Orient delivery cannot be withdrawn"),
            DeliveryState::Withdrawn => {
                withdraw_handoff(&entry)?;
                Ok(())
            }
            DeliveryState::Offered => {
                withdraw_handoff(&entry)?;
                entry.state = DeliveryState::Withdrawn;
                entry.withdrawal = Some(evidence.to_owned());
                self.write(&entry)
            }
        }
    }

    fn owned(&self, binding: &Binding, delivery: Id) -> Result<DeliveryEntry> {
        match self.get(delivery)? {
            Some(entry) if entry.binding == *binding => Ok(entry),
            _ => Err(UnknownDelivery.into()),
        }
    }
}

fn hex(id: Id) -> String {
    format!("{id:x}")
}

fn encode(entry: &DeliveryEntry) -> serde_json::Value {
    let mut value = serde_json::json!({
        "delivery": hex(entry.delivery),
        "state": entry.state.label(),
        "binding": {
            "id": hex(entry.binding.id),
            "workspace": hex(entry.binding.workspace),
            "persona": hex(entry.binding.persona),
            // Absent is an explicit null, never an omitted key.
            "run": entry.binding.run.map(hex),
            "conversation": entry.binding.conversation,
        },
        "observer": hex(entry.claim.observer),
        "collection": ::hex::encode(entry.claim.collection.raw),
        "events": entry.claim.events.iter().copied().map(hex).collect::<Vec<_>>(),
        // Each due occurrence the report presents: the exact pair its
        // receipt joins on. Never on the wire, only in this private record.
        "habits": entry
            .claim
            .habits
            .iter()
            .map(|(habit, due_at)| serde_json::json!({ "habit": hex(*habit), "due_at": due_at }))
            .collect::<Vec<_>>(),
        "report": entry.report,
        "claimed_at": entry.claimed_at,
    });
    if entry.claim.messages_only {
        value["messages_only"] = serde_json::Value::Bool(true);
    }
    // Absent until withdrawn, so every other file is written as before.
    if let Some(evidence) = &entry.withdrawal {
        value["withdrawal"] = serde_json::Value::String(evidence.clone());
    }
    value
}

fn decode(value: &serde_json::Value) -> Result<DeliveryEntry> {
    let text = |value: &serde_json::Value, key: &str| -> Result<String> {
        value
            .get(key)
            .and_then(|field| field.as_str())
            .map(str::to_owned)
            .with_context(|| format!("missing {key}"))
    };
    let id = |value: &serde_json::Value, key: &str| -> Result<Id> {
        Id::from_hex(&text(value, key)?).with_context(|| format!("{key} is not an id"))
    };
    let binding = value.get("binding").context("missing binding")?;
    let mut collection = [0_u8; 32];
    ::hex::decode_to_slice(text(value, "collection")?, &mut collection)
        .context("collection is not 32 hex bytes")?;
    let events = value
        .get("events")
        .and_then(|events| events.as_array())
        .context("missing events")?
        .iter()
        .map(|event| {
            event
                .as_str()
                .and_then(Id::from_hex)
                .context("event is not an id")
        })
        .collect::<Result<Vec<_>>>()?;
    // A file written before habits reached the claim has no key: it
    // presents no habit.
    let habits = match value.get("habits") {
        None => Vec::new(),
        Some(habits) => habits
            .as_array()
            .context("habits is not a list")?
            .iter()
            .map(|occurrence| {
                Ok((
                    id(occurrence, "habit")?,
                    occurrence
                        .get("due_at")
                        .and_then(|at| at.as_i64())
                        .context("missing due_at")?,
                ))
            })
            .collect::<Result<Vec<_>>>()?,
    };
    Ok(DeliveryEntry {
        delivery: id(value, "delivery")?,
        binding: Binding {
            id: id(binding, "id")?,
            workspace: id(binding, "workspace")?,
            persona: id(binding, "persona")?,
            run: match binding.get("run") {
                Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(run)) => {
                    Some(Id::from_hex(run).context("run is not an id")?)
                }
                Some(_) => bail!("run is neither an id nor null"),
                None => bail!("missing run"),
            },
            conversation: text(binding, "conversation")?,
        },
        claim: PresentationClaim {
            // Older ledgers have no event-kind witness and remain held.
            messages_only: value.get("messages_only").and_then(|v| v.as_bool()) == Some(true),
            observer: id(value, "observer")?,
            collection: triblespace::core::collection::records::CollectionHandle::new(collection),
            events,
            habits,
        },
        report: text(value, "report")?,
        claimed_at: value
            .get("claimed_at")
            .and_then(|at| at.as_i64())
            .context("missing claimed_at")?,
        state: DeliveryState::parse(&text(value, "state")?)?,
        withdrawal: match value.get("withdrawal") {
            None => None,
            Some(serde_json::Value::String(evidence)) => Some(evidence.clone()),
            Some(_) => bail!("withdrawal is not text"),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(id: Id, persona: Id) -> Binding {
        Binding {
            id,
            workspace: *ufoid(),
            persona,
            run: Some(*ufoid()),
            conversation: "conversation-a".to_owned(),
        }
    }

    fn entry(binding: &Binding) -> DeliveryEntry {
        DeliveryEntry {
            delivery: *ufoid(),
            binding: binding.clone(),
            claim: PresentationClaim {
                messages_only: false,
                observer: binding.persona,
                collection: triblespace::core::collection::records::CollectionHandle::new([3; 32]),
                events: vec![*ufoid(), *ufoid()],
                habits: Vec::new(),
            },
            report: "News: two\nlines π\n".to_owned(),
            claimed_at: 42,
            state: DeliveryState::Offered,
            withdrawal: None,
        }
    }

    fn ledger(dir: &Path, persona: Id) -> DeliveryLedger {
        let pile = dir.join("x.pile");
        std::fs::write(&pile, b"").unwrap();
        DeliveryLedger::open(&dir.join("state"), &pile, persona).unwrap()
    }

    #[test]
    fn an_offer_round_trips_exactly_and_holds_the_persona() {
        let dir = tempfile::tempdir().unwrap();
        let persona = *ufoid();
        let ledger = ledger(dir.path(), persona);
        let pile = dir.path().join("x.pile");
        let state = dir.path().join("state");
        DeliveryLedger::refuse_if_held(&state, &pile, persona).unwrap();
        let a = binding(*ufoid(), persona);
        let offered = entry(&a);
        ledger.offer(&offered).unwrap();
        assert_eq!(ledger.get(offered.delivery).unwrap(), Some(offered.clone()));
        assert!(ledger.offer(&offered).is_err(), "an id is offered once");
        let held = DeliveryLedger::refuse_if_held(&state, &pile, persona).unwrap_err();
        assert!(held.is::<HeldDeliveries>(), "{held:#}");
        // Another persona's ledger is not held by it.
        DeliveryLedger::refuse_if_held(&state, &pile, *ufoid()).unwrap();
    }

    #[test]
    fn settlement_records_once_and_only_for_its_own_binding() {
        let dir = tempfile::tempdir().unwrap();
        let persona = *ufoid();
        let ledger = ledger(dir.path(), persona);
        let a = binding(*ufoid(), persona);
        let successor = Binding {
            id: *ufoid(),
            run: Some(*ufoid()),
            ..a.clone()
        };
        let offered = entry(&a);
        ledger.offer(&offered).unwrap();

        let mut recorded = Vec::new();
        let error = ledger
            .settle(&successor, offered.delivery, |claim| {
                recorded.push(claim.clone());
                Ok(())
            })
            .unwrap_err();
        assert!(error.is::<UnknownDelivery>(), "{error:#}");
        assert!(ledger
            .release(&successor, offered.delivery)
            .unwrap_err()
            .is::<UnknownDelivery>());
        assert!(recorded.is_empty());

        // A failed record leaves it offered; the repeat settles.
        assert!(ledger
            .settle(&a, offered.delivery, |_| bail!("route withdrawn"))
            .is_err());
        assert_eq!(ledger.unresolved().unwrap().len(), 1);
        let first = ledger
            .settle(&a, offered.delivery, |claim| {
                recorded.push(claim.clone());
                Ok(())
            })
            .unwrap();
        let second = ledger
            .settle(&a, offered.delivery, |claim| {
                recorded.push(claim.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            (first, second),
            (Settlement::Settled, Settlement::AlreadySettled)
        );
        assert_eq!(
            recorded,
            vec![offered.claim.clone()],
            "recorded exactly once"
        );
        assert!(ledger.unresolved().unwrap().is_empty());
        assert!(
            ledger.release(&a, offered.delivery).is_err(),
            "settled stays settled"
        );
    }

    #[test]
    fn release_ends_the_hold_and_forbids_a_later_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let persona = *ufoid();
        let ledger = ledger(dir.path(), persona);
        let a = binding(*ufoid(), persona);
        let offered = entry(&a);
        ledger.offer(&offered).unwrap();
        ledger.release(&a, offered.delivery).unwrap();
        ledger.release(&a, offered.delivery).unwrap();
        assert!(ledger.unresolved().unwrap().is_empty());
        let error = ledger
            .settle(&a, offered.delivery, |_| panic!("released records nothing"))
            .unwrap_err();
        assert!(error.is::<ReleasedDelivery>(), "{error:#}");
    }

    /// A withdrawal is the owner's, through the entry's own binding, with
    /// the transport's evidence kept; it ends the hold like a release but is
    /// never one, and nothing settles or releases it afterwards.
    #[test]
    fn withdrawal_needs_the_owner_and_stays_distinct_from_release() {
        let dir = tempfile::tempdir().unwrap();
        let persona = *ufoid();
        let ledger = ledger(dir.path(), persona);
        let pile = dir.path().join("x.pile");
        let state = dir.path().join("state");
        let a = binding(*ufoid(), persona);
        let successor = Binding {
            id: *ufoid(),
            run: Some(*ufoid()),
            ..a.clone()
        };
        let offered = entry(&a);
        ledger.offer(&offered).unwrap();
        let settled = entry(&a);
        ledger.offer(&settled).unwrap();
        ledger.settle(&a, settled.delivery, |_| Ok(())).unwrap();

        // Another persona's owner lock is no authority over this ledger.
        let stranger = OwnerLock::acquire(&state, &pile, *ufoid()).unwrap();
        assert!(ledger
            .withdraw(&stranger, &a, offered.delivery, "prepared")
            .is_err());
        let owner = OwnerLock::acquire(&state, &pile, persona).unwrap();
        assert!(ledger
            .withdraw(&owner, &successor, offered.delivery, "prepared")
            .unwrap_err()
            .is::<UnknownDelivery>());
        assert!(
            ledger.withdraw(&owner, &a, offered.delivery, "").is_err(),
            "a withdrawal names its evidence"
        );
        assert!(
            ledger
                .withdraw(&owner, &a, settled.delivery, "prepared")
                .is_err(),
            "settled stays settled"
        );
        assert_eq!(ledger.unresolved().unwrap(), vec![offered.clone()]);

        ledger
            .withdraw(
                &owner,
                &a,
                offered.delivery,
                "spawn prepared, never handed off",
            )
            .unwrap();
        ledger
            .withdraw(
                &owner,
                &a,
                offered.delivery,
                "spawn prepared, never handed off",
            )
            .unwrap();
        assert!(ledger.unresolved().unwrap().is_empty());
        DeliveryLedger::refuse_if_held(&state, &pile, persona).unwrap();
        let stored = ledger.get(offered.delivery).unwrap().unwrap();
        assert_eq!(stored.state, DeliveryState::Withdrawn);
        assert_eq!(
            stored.withdrawal.as_deref(),
            Some("spawn prepared, never handed off")
        );
        let error = ledger
            .settle(&a, offered.delivery, |_| {
                panic!("withdrawn records nothing")
            })
            .unwrap_err();
        assert!(error.is::<WithdrawnDelivery>(), "{error:#}");
        assert!(
            ledger.release(&a, offered.delivery).is_err(),
            "an operator release does not rewrite a withdrawal"
        );
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(ledger.file(offered.delivery)).unwrap()).unwrap();
        assert_eq!(file["state"], "withdrawn");
    }

    /// A window's binding has no run: it is written as `"run": null`, reads
    /// back as `None`, and is a different binding from the same conversation
    /// with a run, either way round.
    #[test]
    fn a_runless_binding_is_exact_and_never_matches_a_run_bound_one() {
        let dir = tempfile::tempdir().unwrap();
        let persona = *ufoid();
        let ledger = ledger(dir.path(), persona);
        let windowed = Binding {
            run: None,
            ..binding(*ufoid(), persona)
        };
        let spawned = Binding {
            run: Some(*ufoid()),
            ..windowed.clone()
        };
        let window_offer = entry(&windowed);
        let spawn_offer = entry(&spawned);
        ledger.offer(&window_offer).unwrap();
        ledger.offer(&spawn_offer).unwrap();
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(ledger.file(window_offer.delivery)).unwrap())
                .unwrap();
        assert!(stored["binding"]["run"].is_null(), "{stored}");
        assert_eq!(
            ledger.get(window_offer.delivery).unwrap(),
            Some(window_offer.clone())
        );
        assert_eq!(
            ledger.get(spawn_offer.delivery).unwrap(),
            Some(spawn_offer.clone())
        );

        for (offer, stranger) in [(&window_offer, &spawned), (&spawn_offer, &windowed)] {
            let error = ledger
                .settle(stranger, offer.delivery, |_| panic!("not its delivery"))
                .unwrap_err();
            assert!(error.is::<UnknownDelivery>(), "{error:#}");
            assert!(ledger
                .release(stranger, offer.delivery)
                .unwrap_err()
                .is::<UnknownDelivery>());
        }
        for (offer, own) in [(&window_offer, &windowed), (&spawn_offer, &spawned)] {
            assert_eq!(
                ledger.settle(own, offer.delivery, |_| Ok(())).unwrap(),
                Settlement::Settled
            );
        }
    }

    /// A habit-only offer keeps each due occurrence's exact (habit, due_at)
    /// pair, two occurrences of one habit as two, and reads them back; the
    /// old files with no "habits" key (the next test) present none.
    #[test]
    fn a_habit_only_offer_keeps_each_occurrence_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let persona = *ufoid();
        let ledger = ledger(dir.path(), persona);
        let a = binding(*ufoid(), persona);
        let habit = *ufoid();
        let mut offered = entry(&a);
        offered.claim.events.clear();
        offered.claim.habits = vec![(habit, 1_000), (habit, 1_002)];
        ledger.offer(&offered).unwrap();
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(ledger.file(offered.delivery)).unwrap()).unwrap();
        assert_eq!(stored["events"], serde_json::json!([]));
        assert_eq!(
            stored["habits"],
            serde_json::json!([
                { "habit": hex(habit), "due_at": 1_000 },
                { "habit": hex(habit), "due_at": 1_002 },
            ])
        );
        assert_eq!(ledger.get(offered.delivery).unwrap(), Some(offered));
    }

    /// A ledger file written before runs could be absent, with the run as
    /// hex, still reads; one with no "run" key at all is refused.
    #[test]
    fn an_existing_ledger_file_with_a_run_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let persona = *ufoid();
        let ledger = ledger(dir.path(), persona);
        let a = binding(*ufoid(), persona);
        let offered = entry(&a);
        let run = a.run.unwrap();
        let old = serde_json::json!({
            "delivery": hex(offered.delivery),
            "state": "offered",
            "binding": {
                "id": hex(a.id),
                "workspace": hex(a.workspace),
                "persona": hex(a.persona),
                "run": format!("{run:x}"),
                "conversation": a.conversation,
            },
            "observer": hex(offered.claim.observer),
            "collection": ::hex::encode(offered.claim.collection.raw),
            "events": offered.claim.events.iter().copied().map(hex).collect::<Vec<_>>(),
            "report": offered.report,
            "claimed_at": offered.claimed_at,
        });
        std::fs::write(
            ledger.file(offered.delivery),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        assert_eq!(ledger.get(offered.delivery).unwrap(), Some(offered.clone()));

        let mut missing = old.clone();
        missing["binding"].as_object_mut().unwrap().remove("run");
        std::fs::write(
            ledger.file(offered.delivery),
            serde_json::to_vec(&missing).unwrap(),
        )
        .unwrap();
        let error = ledger.get(offered.delivery).unwrap_err();
        assert!(format!("{error:#}").contains("missing run"), "{error:#}");
    }

    #[test]
    fn reconcile_fenced_prepared_retries_across_interruption_and_refuses_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("self.pile");
        std::fs::write(&pile, b"").unwrap();
        let persona = *ufoid();
        let owner = OwnerLock::acquire(dir.path(), &pile, persona).unwrap();
        let ledger = DeliveryLedger::open(dir.path(), &pile, persona).unwrap();
        let a = binding(*ufoid(), persona);
        let offered = entry(&a);
        ledger.offer(&offered).unwrap();

        let handoff = crate::spawn::handoff::Handoff::new(dir.path(), "ledger-reconcile");
        let run = a.run.unwrap();
        handoff.open(run, 0).unwrap();
        handoff
            .deliver(crate::spawn::handoff::Offer {
                delivery: offered.delivery,
                binding: a.id,
                run,
                conversation: a.conversation.clone(),
                from: 0,
                report: offered.report.clone(),
                state: crate::spawn::handoff::OfferState::Prepared,
            })
            .unwrap();
        handoff.close(run).unwrap();

        // Wrong binding refuses before touching sidecar.
        let mut wrong_ws = a.clone();
        wrong_ws.workspace = *ufoid();
        assert!(ledger
            .reconcile_fenced_prepared(&owner, &wrong_ws, offered.delivery, "ev", |_| {
                panic!("must not call withdraw_handoff on wrong binding")
            })
            .is_err());
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            crate::spawn::handoff::OfferState::Prepared
        );

        // Simulate crash right after sidecar withdraws: sidecar = Withdrawn, ledger = Offered.
        let crash = ledger.reconcile_fenced_prepared(&owner, &a, offered.delivery, "ev", |e| {
            handoff.withdraw_fenced_prepared(
                e.binding.id,
                e.delivery,
                e.binding.run.unwrap(),
                &e.binding.conversation,
                &e.report,
            )?;
            anyhow::bail!("simulated crash before ledger write")
        });
        assert!(crash.is_err());
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            crate::spawn::handoff::OfferState::Withdrawn
        );
        assert_eq!(
            ledger.get(offered.delivery).unwrap().unwrap().state,
            DeliveryState::Offered
        );

        // Retry reconciles (Withdrawn, Offered) -> (Withdrawn, Withdrawn).
        let evidence = "explicit original-binding reconciliation";
        ledger
            .reconcile_fenced_prepared(&owner, &a, offered.delivery, evidence, |e| {
                handoff.withdraw_fenced_prepared(
                    e.binding.id,
                    e.delivery,
                    e.binding.run.unwrap(),
                    &e.binding.conversation,
                    &e.report,
                )
            })
            .unwrap();

        // Cold reopen confirms unresolved empty and evidence persisted.
        let reopened = DeliveryLedger::open(dir.path(), &pile, persona).unwrap();
        assert!(reopened.unresolved().unwrap().is_empty());
        let final_entry = reopened.get(offered.delivery).unwrap().unwrap();
        assert_eq!(final_entry.state, DeliveryState::Withdrawn);
        assert_eq!(final_entry.withdrawal.as_deref(), Some(evidence));

        // Idempotent repeat succeeds.
        reopened
            .reconcile_fenced_prepared(&owner, &a, offered.delivery, evidence, |e| {
                handoff.withdraw_fenced_prepared(
                    e.binding.id,
                    e.delivery,
                    e.binding.run.unwrap(),
                    &e.binding.conversation,
                    &e.report,
                )
            })
            .unwrap();

        // Settled delivery refuses without touching sidecar.
        let b = binding(*ufoid(), persona);
        let settled = entry(&b);
        reopened.offer(&settled).unwrap();
        reopened.settle(&b, settled.delivery, |_| Ok(())).unwrap();
        assert!(reopened
            .reconcile_fenced_prepared(&owner, &b, settled.delivery, evidence, |_| {
                panic!("must not call withdraw_handoff on settled delivery")
            })
            .is_err());
    }
}
