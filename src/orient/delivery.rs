//! One report's callback outcome and opt-in, pre-submission retry contract.
//!
//! No queue or persistent retry state: the caller retains its existing report
//! until acceptance or cancellation. Observers must not re-enter the owning
//! Faculty store (its storage guard is held), block, or decide delivery policy.

use anyhow::{Context, Result};
use std::fmt;
use std::time::{Duration, Instant};

/// Private native Out handoff, consumed once by complete_report. The complete
/// report is already owned by PendingNext; waiting here yields the shared
/// runtime instead of blocking its I/O/timer driver inside the synchronous Out
/// callback. This is acceptance of that report, never a retry or re-emission.
pub(super) struct PreparedAcceptance {
    accepted: tokio::sync::oneshot::Receiver<()>,
    control: triblespace::core::repo::async_store::AcquiringReadControl,
}

impl PreparedAcceptance {
    pub(super) fn new(
        accepted: tokio::sync::oneshot::Receiver<()>,
        control: triblespace::core::repo::async_store::AcquiringReadControl,
    ) -> Self {
        Self { accepted, control }
    }

    async fn wait(self) -> Result<()> {
        self.control.check()?;
        tokio::select! {
            accepted = self.accepted => {
                accepted.context("Orient complete report was not accepted for publication")?;
                self.control.check()?;
                Ok(())
            }
            _ = self.control.cancelled() => {
                self.control.check()?;
                unreachable!("sticky cancellation wakes only when cancelled")
            }
        }
    }
}
impl fmt::Debug for PreparedAcceptance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PreparedAcceptance")
    }
}
impl fmt::Display for PreparedAcceptance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("complete Orient report awaits caller acceptance")
    }
}
impl std::error::Error for PreparedAcceptance {}

pub const KNOWN_NOT_SUBMITTED_EXIT: u8 = 75;

/// A trusted callback explicitly promises it submitted no accepting request.
#[derive(Debug)]
pub struct KnownNotSubmitted;

impl fmt::Display for KnownNotSubmitted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("callback reports known not submitted (exit 75)")
    }
}
impl std::error::Error for KnownNotSubmitted {}

/// One known-unsent deferral, observed by the owning operation before sleep.
/// The reason is a fixed contract label, never callback stderr or report data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryNotice {
    pub attempt: u64,
    pub reason: &'static str,
    pub delay: Duration,
}

/// A retry does not mean a new observation. Accepted means complete output
/// was accepted, not handled; a later receipt error stays fatal, without retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryNotice {
    Retry(RetryNotice),
    Accepted,
}

/// Explicit run-for expiry without an in-flight accepting attempt.
#[derive(Debug)]
pub(crate) struct DeliveryDeadline;
impl fmt::Display for DeliveryDeadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Orient run-for expired with a report still not submitted")
    }
}
impl std::error::Error for DeliveryDeadline {}

#[derive(Debug)]
struct DeferredNotSubmitted {
    notice: RetryNotice,
    wake_at: Instant,
    deadline: Option<Instant>,
}
impl fmt::Display for DeferredNotSubmitted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("known-not-submitted callback deferred within the same report")
    }
}
impl std::error::Error for DeferredNotSubmitted {}

/// Ephemeral control for the sole callback sink, reset after each accepted
/// report. The 5/20/60 state saturates; it retains no report or event catalogue.
pub(crate) struct RetryPolicy {
    enabled: bool,
    backoff_step: u8,
    attempt: u64,
    deadline: Option<Instant>,
}

impl RetryPolicy {
    pub(crate) fn new(enabled: bool, deadline: Option<Instant>) -> Self {
        Self {
            enabled,
            backoff_step: 0,
            attempt: 0,
            deadline,
        }
    }

    pub(crate) fn attempt_timeout(&self, configured: Duration) -> Result<Duration> {
        match self.deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(DeliveryDeadline.into());
                }
                Ok(configured.min(remaining))
            }
            None => Ok(configured),
        }
    }

    pub(crate) fn observed(&mut self, result: Result<()>) -> Result<()> {
        self.attempt = self.attempt.saturating_add(1);
        let known_unsent = matches!(&result, Err(error) if error.is::<KnownNotSubmitted>());
        let expired = self
            .deadline
            .is_some_and(|deadline| deadline <= Instant::now());
        let retry_after = if self.enabled && !expired && known_unsent {
            let delay = match self.backoff_step {
                0 => 5,
                1 => 20,
                _ => 60,
            };
            self.backoff_step = self.backoff_step.saturating_add(1).min(2);
            Some(Duration::from_secs(delay))
        } else {
            self.backoff_step = 0;
            None
        };
        if self.enabled && expired && known_unsent {
            return Err(DeliveryDeadline.into());
        }
        if let Some(delay) = retry_after {
            let now = Instant::now();
            if self.deadline.is_some_and(|deadline| deadline <= now) {
                return Err(DeliveryDeadline.into());
            }
            return Err(DeferredNotSubmitted {
                notice: RetryNotice {
                    attempt: self.attempt,
                    reason: "callback_exit_75_known_not_submitted",
                    delay,
                },
                wake_at: now + delay,
                deadline: self.deadline,
            }
            .into());
        }
        self.attempt = 0;
        result
    }
}

/// Await backoff inside the existing daemon runtime, not in the synchronous
/// callback process loop. This yields to the daemon's SIGINT/SIGTERM selector.
/// The same report bytes are re-emitted; no receipt can be published on Err.
pub(crate) async fn complete_report(
    output: &mut crate::out::Out<'_>,
    report: &str,
    description: &str,
    on_delivery: &mut dyn FnMut(DeliveryNotice),
) -> Result<()> {
    loop {
        let error = match output.text(report) {
            Ok(()) => {
                on_delivery(DeliveryNotice::Accepted);
                return Ok(());
            }
            Err(error) => error,
        };
        if error.is::<PreparedAcceptance>() {
            error
                .downcast::<PreparedAcceptance>()
                .expect("checked handoff type")
                .wait()
                .await?;
            on_delivery(DeliveryNotice::Accepted);
            return Ok(());
        }
        // A native wait may yield just before its final send. Preserve the
        // exact interruption for Next's pre-publication cancellation check.
        // Never peel a context that might describe an independent failure.
        let cause: &(dyn std::error::Error + 'static) = error.as_ref();
        if cause.is::<triblespace::core::repo::async_store::AcquiringReadInterrupted>() {
            return Err(error);
        }
        let Some(deferred) = error.downcast_ref::<DeferredNotSubmitted>() else {
            return Err(error).with_context(|| format!("deliver complete {description}"));
        };
        on_delivery(DeliveryNotice::Retry(deferred.notice));
        let wake_at = deferred
            .deadline
            .map_or(deferred.wake_at, |end| end.min(deferred.wake_at));
        tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)).await;
        if deferred
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(DeliveryDeadline.into());
        }
    }
}

/// A callback process that exited unsuccessfully after its complete input
/// was written, other than the 75 contract: its exact status, so a trusted
/// adapter's own codes (an operator pause, say) can be told apart without
/// reading error text. Faculties gives no code a meaning beyond 75; the
/// report is uncertain and is never resent within the same owner run.
#[derive(Debug)]
pub struct CallbackFailed {
    pub status: std::process::ExitStatus,
}

impl CallbackFailed {
    /// The exit code, or `None` when a signal ended the callback.
    pub fn code(&self) -> Option<i32> {
        self.status.code()
    }
}

impl fmt::Display for CallbackFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Orient delivery callback failed ({})", self.status)
    }
}
impl std::error::Error for CallbackFailed {}

/// The owner was cancelled while a callback ran. The callback's process group
/// was killed; whether it submitted anything is unknown, so the report keeps
/// no receipt and is presented again to the next owner.
#[derive(Debug)]
pub struct CallbackCancelled;

impl fmt::Display for CallbackCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Orient owner cancelled while its delivery callback ran")
    }
}
impl std::error::Error for CallbackCancelled {}

/// One delivery executable, invoked directly without a shell, as
/// `orient daemon --callback` runs it.
#[derive(Clone, Debug)]
pub struct Callback {
    pub executable: std::path::PathBuf,
    pub args: Vec<std::ffi::OsString>,
    /// Maximum time for each callback, including writing its input.
    pub timeout: Duration,
    /// Trust exit 75 as known-not-submitted and retry the same report bytes.
    pub retry_known_not_submitted: bool,
}

#[derive(Clone, Debug)]
pub struct OwnerOptions {
    /// Poll interval of the append-only pile growth gate.
    pub poll_interval: Duration,
    /// Stop observing after this long; `None` runs until stopped.
    pub run_for: Option<Duration>,
    /// Open the Habit source and run its condition scripts. The CLI daemon
    /// does. A passive owner passes `false`: no command selected by pile data
    /// runs, and no habit news is presented.
    pub evaluate_habits: bool,
    /// With `evaluate_habits`, evaluate only the Habit collection with
    /// exactly this handle ([`super::WaitOptions::habit_root`]). A claimed
    /// owner evaluates habits only with a root its host trusts.
    pub habit_root: Option<triblespace::core::collection::records::CollectionHandle>,
}

/// How an owner run is stopped. Either way a stop never falls between a
/// callback's acceptance and its receipt commit: both happen in one step.
#[derive(Clone, Debug)]
pub enum OwnerStop {
    /// SIGINT or SIGTERM to this process, as `orient daemon` has always
    /// stopped. A running callback finishes or times out first.
    Signals,
    /// A programmatic stop for an owner running on a thread of a larger
    /// process. It also wakes a known-not-submitted backoff at once and kills
    /// a running callback's process group ([`CallbackCancelled`]).
    Cancel(OwnerCancel),
}

/// A shared, idempotent stop for one or more owner runs.
#[derive(Clone, Debug)]
pub struct OwnerCancel {
    sender: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    controls: std::sync::Arc<
        std::sync::Mutex<(
            u64,
            Vec<(
                u64,
                triblespace::core::repo::async_store::AcquiringReadControl,
            )>,
        )>,
    >,
}

/// Detaches an [`AcquiringReadControl`] from its [`OwnerCancel`] on drop.
pub(crate) struct OwnerControlGuard {
    controls: std::sync::Arc<
        std::sync::Mutex<(
            u64,
            Vec<(
                u64,
                triblespace::core::repo::async_store::AcquiringReadControl,
            )>,
        )>,
    >,
    id: Option<u64>,
}

impl Drop for OwnerControlGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let mut guard = self
                .controls
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            guard.1.retain(|(entry, _)| *entry != id);
        }
    }
}

impl Default for OwnerCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnerCancel {
    pub fn new() -> Self {
        Self {
            sender: std::sync::Arc::new(tokio::sync::watch::channel(false).0),
            flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            controls: std::sync::Arc::new(std::sync::Mutex::new((0, Vec::new()))),
        }
    }

    pub fn cancel(&self) {
        let linked = {
            let guard = self
                .controls
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
            guard
                .1
                .iter()
                .map(|(_, control)| control.clone())
                .collect::<Vec<_>>()
        };
        self.sender.send_replace(true);
        for control in linked {
            control.cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Propagate this cancellation to a borrowed read control immediately,
    /// including while a short store borrow is waiting on a busy mutex.
    pub(crate) fn attach_control(
        &self,
        control: &triblespace::core::repo::async_store::AcquiringReadControl,
    ) -> OwnerControlGuard {
        let mut guard = self
            .controls
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.is_cancelled() {
            control.cancel();
            return OwnerControlGuard {
                controls: self.controls.clone(),
                id: None,
            };
        }
        guard.0 = guard.0.wrapping_add(1);
        let id = guard.0;
        guard.1.push((id, control.clone()));
        OwnerControlGuard {
            controls: self.controls.clone(),
            id: Some(id),
        }
    }

    pub(crate) fn flag(&self) -> &std::sync::atomic::AtomicBool {
        &self.flag
    }

    pub(crate) async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        // The sender lives as long as this value, so the wait cannot fail.
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}

/// How an owner run ended without error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnerExit {
    /// Stopped by its [`OwnerStop`].
    Stopped,
    /// `run_for` elapsed (a report still not submitted keeps no receipt).
    Deadline,
}

/// Another live owner holds this (pile, persona) on this host.
#[derive(Debug)]
pub struct OwnerBusy {
    pub path: std::path::PathBuf,
    /// The pid the holder wrote, for display only.
    pub recorded_pid: Option<u32>,
}

impl fmt::Display for OwnerBusy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "another Orient owner already delivers for this persona and pile: {} is locked",
            self.path.display()
        )?;
        if let Some(pid) = self.recorded_pid {
            write!(f, " (it wrote pid {pid})")?;
        }
        Ok(())
    }
}
impl std::error::Error for OwnerBusy {}

/// The per-persona owner lock: an exclusive `flock` on
/// `<dir>/orient-<persona>-<pile>.owner`, held by the open file for the owner's
/// whole run and released by the kernel however the process ends. The pile
/// part is 16 hex digits of BLAKE3 over the canonical pile path, so a symlink
/// and its target are one domain, and a scratch pile never collides with a
/// live one. The signer is deliberately not part of it: two owners of one
/// persona must not both deliver, whichever key each signs receipts with.
/// The file is never unlinked (unlinking a locked path lets two processes
/// lock two inodes of "the same" lock). Liveness is exactly "the lock is
/// held"; the pid written into it is for people and never decides anything.
#[derive(Debug)]
pub struct OwnerLock {
    _held: std::fs::File,
    path: std::path::PathBuf,
}

impl OwnerLock {
    pub fn path(
        dir: &std::path::Path,
        pile: &std::path::Path,
        persona: triblespace::prelude::Id,
    ) -> Result<std::path::PathBuf> {
        let canonical = std::fs::canonicalize(pile)
            .with_context(|| format!("canonicalize Orient pile {}", pile.display()))?;
        let digest = blake3::hash(canonical.as_os_str().as_encoded_bytes());
        Ok(dir.join(format!(
            "orient-{persona:x}-{}.owner",
            hex::encode(&digest.as_bytes()[..8])
        )))
    }

    /// Take the lock without waiting; [`OwnerBusy`] when another holds it.
    pub fn acquire(
        dir: &std::path::Path,
        pile: &std::path::Path,
        persona: triblespace::prelude::Id,
    ) -> Result<Self> {
        let path = Self::path(dir, pile, persona)?;
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let recorded_pid = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| text.trim().parse().ok());
                return Err(OwnerBusy { path, recorded_pid }.into());
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock {}", path.display()))
            }
        }
        {
            use std::io::{Seek, Write};
            let mut writer = &file;
            file.set_len(0)
                .and_then(|()| writer.seek(std::io::SeekFrom::Start(0)).map(drop))
                .and_then(|()| writeln!(writer, "{}", std::process::id()))
                .with_context(|| format!("write {}", path.display()))?;
        }
        Ok(Self { _held: file, path })
    }

    pub fn file(&self) -> &std::path::Path {
        &self.path
    }
}

/// `$XDG_STATE_HOME/orient`, else `~/.local/state/orient`: the state
/// directory Orient's operator markers already use.
pub fn default_owner_dir() -> Result<std::path::PathBuf> {
    if let Some(state) = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        return Ok(std::path::PathBuf::from(state).join("orient"));
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .context("neither XDG_STATE_HOME nor HOME is set for the Orient owner lock")?;
    Ok(std::path::PathBuf::from(home).join(".local/state/orient"))
}

/// Own one persona's notifications on this pile: resolve the persona, take its
/// owner lock, then deliver each complete news report to `callback`'s stdin
/// until stopped or `run_for` elapses. This is `orient daemon --callback`,
/// for a caller that runs it on its own thread; it blocks that thread.
///
/// The contract is Orient's: callback success records presentation, not
/// handling. Exit 75 with retry enabled re-delivers the same report bytes
/// after a 5/20/60 s backoff; any other failure ([`CallbackFailed`], a
/// timeout, [`CallbackCancelled`]) is uncertain, keeps no receipt, ends the
/// run with that error, and is never resent within it. A hex persona needs no
/// Relations; a label must resolve in the resident Relations before anything
/// is observed. Two owners of one (pile, persona) get [`OwnerBusy`].
pub fn run_callback_owner(
    orient: &super::Orient,
    persona: &str,
    callback: &Callback,
    options: &OwnerOptions,
    owner_dir: &std::path::Path,
    stop: OwnerStop,
) -> Result<OwnerExit> {
    let deadline = options
        .run_for
        .map(|duration| {
            Instant::now()
                .checked_add(duration)
                .context("Orient run-for deadline is out of range")
        })
        .transpose()?;
    let persona_id = orient.resolve_persona(persona)?;
    let _lock = OwnerLock::acquire(owner_dir, orient.pile_path(), persona_id)?;
    // A delivery another owner here offered and nobody settled or released
    // is not Presented, so this owner would select and deliver it again.
    super::ledger::DeliveryLedger::refuse_if_held(owner_dir, orient.pile_path(), persona_id)?;
    let mut retry = RetryPolicy::new(callback.retry_known_not_submitted, deadline);
    let cancel = match &stop {
        OwnerStop::Cancel(cancel) => Some(cancel.clone()),
        OwnerStop::Signals => None,
    };
    // Only this sink decorates reports. One ephemeral immutable buffer
    // survives known-unsent attempts; ordinary CLI/wake output is unchanged.
    let mut pending_report: Option<String> = None;
    let mut deliver = |part| match part {
        crate::out::Part::Text { text } => {
            let timeout = retry.attempt_timeout(callback.timeout)?;
            if pending_report.is_none() {
                pending_report = Some(super::cli::prepare_daemon_report(
                    &text,
                    crate::clock::now()?,
                )?);
            }
            let result = retry.observed(super::cli::callback::deliver(
                &callback.executable,
                &callback.args,
                timeout,
                pending_report.as_deref().unwrap(),
                cancel.as_ref().map(OwnerCancel::flag),
            ));
            if result.is_ok() {
                pending_report = None;
            }
            result
        }
        crate::out::Part::Note { text } => {
            // A note about the output (such as maintenance that failed) is
            // not a report and must not become another queued user message.
            use std::io::Write;
            let note = crate::out::labelled_note(&text);
            writeln!(std::io::stderr().lock(), "{note}")?;
            Ok(())
        }
        crate::out::Part::Image { .. }
        | crate::out::Part::Audio { .. }
        | crate::out::Part::Blob { .. } => {
            anyhow::bail!("Orient daemon callback requires a complete text report")
        }
    };
    orient.daemon_until(
        persona,
        &super::WaitOptions {
            timeout: options.run_for,
            poll_interval: options.poll_interval.max(Duration::from_millis(1)),
            form: super::NewsForm::Report,
            evaluate_habits: options.evaluate_habits,
            habit_root: options.habit_root,
        },
        deadline,
        &stop,
        &mut crate::out::Out::new(&mut deliver),
        None,
    )
}

/// The consuming CLI paths (`orient wait`, `poll`) honour this host's
/// delivery ledger in the owner directory (`TRIBLESPACE_ORIENT_OWNER_DIR`,
/// else the default), as the callback owner
/// does: while a claimed delivery for (pile, persona) is unresolved here they
/// refuse rather than present its events again. A host with no ledger at all
/// pays one directory listing and resolves nothing.
pub fn refuse_if_held_here(orient: &super::Orient, persona: &str) -> Result<()> {
    // The same directory `orient daemon` resolves for its owner lock.
    let owner_dir =
        match std::env::var_os("TRIBLESPACE_ORIENT_OWNER_DIR").filter(|dir| !dir.is_empty()) {
            Some(dir) => std::path::PathBuf::from(dir),
            None => default_owner_dir()?,
        };
    refuse_if_held_in(orient, persona, &owner_dir)
}

/// [`refuse_if_held_here`] against an explicit owner directory.
pub fn refuse_if_held_in(
    orient: &super::Orient,
    persona: &str,
    owner_dir: &std::path::Path,
) -> Result<()> {
    let any_ledger = match std::fs::read_dir(&owner_dir) {
        Ok(items) => items
            .filter_map(|item| item.ok())
            .any(|item| item.file_name().to_string_lossy().ends_with(".deliveries")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).with_context(|| format!("list {}", owner_dir.display())),
    };
    if !any_ledger {
        return Ok(());
    }
    let persona = orient.resolve_persona(persona)?;
    super::ledger::DeliveryLedger::refuse_if_held(owner_dir, orient.pile_path(), persona)
}

/// `orient wait --stream`: a continuous consumer of one persona's news is an
/// owner like any other. It takes the same [`OwnerLock`] the callback and
/// claimed owners take, before it observes anything, and holds it for the
/// whole stream; it is refused with [`OwnerBusy`] while another owner of
/// (pile, persona) runs on this host, and while a claimed delivery for them
/// is unresolved in this host's ledger ([`HeldDeliveries`]). One-shot `wait`
/// and consuming `poll` stay lockless; a bound launcher must not run them for
/// its persona.
///
/// [`HeldDeliveries`]: super::ledger::HeldDeliveries
pub fn run_stream_owner(
    orient: &super::Orient,
    persona: &str,
    options: &super::WaitOptions,
    owner_dir: &std::path::Path,
    out: &mut crate::out::Out<'_>,
) -> Result<()> {
    let persona_id = orient.resolve_persona(persona)?;
    let _lock = OwnerLock::acquire(owner_dir, orient.pile_path(), persona_id)?;
    super::ledger::DeliveryLedger::refuse_if_held(owner_dir, orient.pile_path(), persona_id)?;
    orient.daemon(persona, options, out)
}

/// One complete report offered to a bound conversation: its minted delivery
/// id, the exact text and the exact selected events (none for a habit-only
/// report: a due habit has no event id, and none is minted for it).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaimedReport {
    pub delivery: triblespace::prelude::Id,
    pub report: String,
    pub events: Vec<triblespace::prelude::Id>,
}

/// The transport side of a claimed owner.
pub trait ClaimedTransport {
    /// Refuse a report before anything is claimed (its frame is too large,
    /// the binding was revoked). Nothing has been written or sent.
    fn admit(&mut self, report: &ClaimedReport) -> Result<()>;
    /// Send an admitted report, already durably offered. The receiver fires
    /// once a confirmation has settled it; dropping its sender (the stream
    /// ended) leaves the delivery uncertain and ends the owner run.
    fn send(&mut self, report: ClaimedReport) -> Result<tokio::sync::oneshot::Receiver<()>>;
}

/// Own `binding.persona`'s notifications on this pile for one bound
/// conversation, as [`run_callback_owner`] does for a callback: the same
/// owner lock, observation and selection. Each complete report is offered in
/// `ledger` before any byte reaches `transport`, and the owner waits until a
/// confirmation settles it ([`super::ledger::DeliveryLedger::settle`], which
/// records the receipts) before it selects again. With `evaluate_habits`
/// and a `habit_root` (a host opt-in: evaluation runs each habit's shell
/// condition in this process, so only from the one Habit collection the host
/// trusts) due habits are offered through the same claim: their exact
/// (habit, due_at) occurrences ride in the ledger entry, never on the wire,
/// and only the settlement records them. A habit-only report names no
/// events. Refuses with [`super::ledger::HeldDeliveries`] while anything is
/// offered and unresolved for this persona here.
pub fn run_claimed_owner(
    orient: &super::Orient,
    binding: &super::ledger::Binding,
    ledger: &super::ledger::DeliveryLedger,
    transport: &mut dyn ClaimedTransport,
    options: &OwnerOptions,
    owner_dir: &std::path::Path,
    stop: OwnerStop,
) -> Result<OwnerExit> {
    let mut owner = OwnerLock::acquire(owner_dir, orient.pile_path(), binding.persona)?;
    run_claimed_owner_locked(
        orient, binding, ledger, transport, options, &mut owner, stop,
    )
}

/// Run the same delivery loop under the caller’s exclusive lock. A host
/// reconciling an earlier claim or withdrawing a refused handoff can keep
/// ownership across all three operations. The mutable borrow excludes a
/// second loop sharing the same guard.
pub fn run_claimed_owner_locked(
    orient: &super::Orient,
    binding: &super::ledger::Binding,
    ledger: &super::ledger::DeliveryLedger,
    transport: &mut dyn ClaimedTransport,
    options: &OwnerOptions,
    owner: &mut OwnerLock,
    stop: OwnerStop,
) -> Result<OwnerExit> {
    use super::ledger::{DeliveryEntry, DeliveryLedger, DeliveryState};
    use std::cell::RefCell;
    if options.evaluate_habits && options.habit_root.is_none() {
        anyhow::bail!(
            "a claimed Orient owner evaluates habits only from a trusted habit root (habit_root)"
        );
    }
    let deadline = options
        .run_for
        .map(|duration| {
            Instant::now()
                .checked_add(duration)
                .context("Orient run-for deadline is out of range")
        })
        .transpose()?;
    let persona = binding.persona;
    let owner_dir = owner
        .file()
        .parent()
        .context("missing Orient owner directory")?;
    if owner.file() != OwnerLock::path(owner_dir, orient.pile_path(), persona)? {
        anyhow::bail!("the owner lock is not this persona's on this pile");
    }
    if ledger.dir() != DeliveryLedger::path(owner_dir, orient.pile_path(), persona)? {
        anyhow::bail!("the delivery ledger is not this persona's on this pile");
    }
    DeliveryLedger::refuse_if_held(owner_dir, orient.pile_path(), persona)?;
    let claimed: RefCell<Option<super::PresentationClaim>> = RefCell::new(None);
    let mut on_claim = |claim: &super::PresentationClaim| {
        if claim.observer != persona {
            anyhow::bail!("a claim for another persona reached this binding's owner");
        }
        *claimed.borrow_mut() = Some(claim.clone());
        Ok(())
    };
    let mut deliver = |part| match part {
        crate::out::Part::Text { text } => {
            let claim = claimed
                .borrow_mut()
                .take()
                .context("a claimed owner received a report without its claim")?;
            let report = ClaimedReport {
                delivery: *triblespace::prelude::genid(),
                report: super::cli::prepare_daemon_report(&text, crate::clock::now()?)?,
                events: claim.events.clone(),
            };
            transport.admit(&report)?;
            ledger.offer(&DeliveryEntry {
                delivery: report.delivery,
                binding: binding.clone(),
                claim,
                report: report.report.clone(),
                claimed_at: crate::clock::now()?.to_tai_seconds().floor() as i64,
                state: DeliveryState::Offered,
                withdrawal: None,
            })?;
            let settled = transport.send(report)?;
            Err(PreparedAcceptance::new(
                settled,
                triblespace::core::repo::async_store::AcquiringReadControl::new(None),
            )
            .into())
        }
        crate::out::Part::Note { text } => {
            use std::io::Write;
            writeln!(
                std::io::stderr().lock(),
                "{}",
                crate::out::labelled_note(&text)
            )?;
            Ok(())
        }
        crate::out::Part::Image { .. }
        | crate::out::Part::Audio { .. }
        | crate::out::Part::Blob { .. } => {
            anyhow::bail!("a claimed Orient owner delivers complete text reports only")
        }
    };
    orient.daemon_until(
        &format!("{persona:x}"),
        &super::WaitOptions {
            timeout: options.run_for,
            poll_interval: options.poll_interval.max(Duration::from_millis(1)),
            form: super::NewsForm::Report,
            evaluate_habits: options.evaluate_habits,
            habit_root: options.habit_root,
        },
        deadline,
        &stop,
        &mut crate::out::Out::new(&mut deliver),
        Some(&mut on_claim),
    )
}

/// Only the explicit contract survives as 75. Generic errors, signals,
/// timeouts and uncertain acceptance remain ordinary fatal failures.
pub fn exit_code(error: &anyhow::Error) -> u8 {
    if error.is::<KnownNotSubmitted>() {
        KNOWN_NOT_SUBMITTED_EXIT
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(attempt: u64) -> RetryNotice {
        RetryNotice {
            attempt,
            reason: "fixture known unsent",
            delay: Duration::ZERO,
        }
    }

    #[test]
    fn retry_is_opt_in_and_context_preserves_the_typed_exit() {
        let error = RetryPolicy::new(false, None)
            .observed(Err(KnownNotSubmitted.into()))
            .unwrap_err()
            .context("outer daemon report context");
        assert_eq!(exit_code(&error), 75);
        assert!(error.downcast_ref::<DeferredNotSubmitted>().is_none());
        assert_eq!(exit_code(&anyhow::anyhow!("generic timeout")), 1);
    }

    #[test]
    fn backoff_caps_and_success_resets_per_report_attempts() {
        let mut policy = RetryPolicy::new(true, None);
        for (index, seconds) in [5, 20, 60, 60, 60].into_iter().enumerate() {
            let error = policy.observed(Err(KnownNotSubmitted.into())).unwrap_err();
            let deferred = error.downcast_ref::<DeferredNotSubmitted>().unwrap();
            assert_eq!(deferred.notice.attempt, index as u64 + 1);
            assert_eq!(deferred.notice.delay, Duration::from_secs(seconds));
        }
        policy.observed(Ok(())).unwrap();
        let error = policy.observed(Err(KnownNotSubmitted.into())).unwrap_err();
        let deferred = error.downcast_ref::<DeferredNotSubmitted>().unwrap();
        assert_eq!(deferred.notice.attempt, 1);
        assert_eq!(deferred.notice.delay, Duration::from_secs(5));
    }

    #[test]
    fn generic_failure_never_becomes_a_deferred_retry() {
        let error = RetryPolicy::new(true, None)
            .observed(Err(anyhow::anyhow!("unknown dispatch")))
            .unwrap_err();
        assert!(error.downcast_ref::<DeferredNotSubmitted>().is_none());
    }

    #[test]
    fn deadline_clamps_callback_and_refuses_before_a_new_attempt() {
        let policy = RetryPolicy::new(true, Some(Instant::now()));
        assert!(policy
            .attempt_timeout(Duration::from_secs(30))
            .unwrap_err()
            .is::<DeliveryDeadline>());
        let policy = RetryPolicy::new(true, Some(Instant::now() + Duration::from_secs(1)));
        assert!(policy.attempt_timeout(Duration::from_secs(30)).unwrap() <= Duration::from_secs(1));
    }

    #[test]
    fn retained_report_and_each_retry_notice_precede_acceptance() {
        crate::storage::runtime().unwrap().block_on(async {
            let mut attempts = Vec::new();
            let mut retries = Vec::new();
            let mut emit = |part| {
                let crate::out::Part::Text { text } = part else {
                    panic!("text only")
                };
                attempts.push(text);
                if attempts.len() < 3 {
                    Err(DeferredNotSubmitted {
                        notice: notice(attempts.len() as u64),
                        wake_at: Instant::now(),
                        deadline: None,
                    }
                    .into())
                } else {
                    Ok(())
                }
            };
            complete_report(
                &mut crate::out::Out::new(&mut emit),
                "fixed π\n\n",
                "fixture",
                &mut |notice| retries.push(notice),
            )
            .await
            .unwrap();
            assert_eq!(attempts, vec!["fixed π\n\n"; 3]);
            assert_eq!(
                retries,
                vec![
                    DeliveryNotice::Retry(notice(1)),
                    DeliveryNotice::Retry(notice(2)),
                    DeliveryNotice::Accepted
                ]
            );
        });
    }

    #[test]
    fn deadline_during_backoff_never_acknowledges_or_reattempts() {
        crate::storage::runtime().unwrap().block_on(async {
            let mut attempts = 0;
            let mut retries = Vec::new();
            let mut emit = |_| {
                attempts += 1;
                Err(DeferredNotSubmitted {
                    notice: notice(attempts),
                    wake_at: Instant::now() + Duration::from_secs(60),
                    deadline: Some(Instant::now() + Duration::from_millis(5)),
                }
                .into())
            };
            let error = complete_report(
                &mut crate::out::Out::new(&mut emit),
                "fixed",
                "fixture",
                &mut |notice| retries.push(notice),
            )
            .await
            .unwrap_err();
            assert!(error.is::<DeliveryDeadline>());
            assert_eq!(attempts, 1);
            assert_eq!(retries, vec![DeliveryNotice::Retry(notice(1))]);
        });
    }

    #[test]
    fn backoff_yields_to_the_daemon_stop_selector() {
        crate::storage::runtime().unwrap().block_on(async {
            let mut attempts = 0;
            let mut emit = |_| {
                attempts += 1;
                Err(DeferredNotSubmitted {
                    notice: notice(attempts),
                    wake_at: Instant::now() + Duration::from_secs(60),
                    deadline: None,
                }.into())
            };
            let mut output = crate::out::Out::new(&mut emit);
            let mut on_delivery = |_| {};
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(5)) => {},
                _ = complete_report(&mut output, "fixed", "fixture", &mut on_delivery) => panic!("must remain deferred"),
            }
            drop(output);
            drop(emit);
            assert_eq!(attempts, 1);
        });
    }
}
