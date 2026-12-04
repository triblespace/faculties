//! Orient news delivered over MCP Streamable HTTP to one bound conversation
//! (wire v1, Erlkönig goal d60905e7). Opt-in per endpoint and per session.
//!
//! Authority is injected: the host resolves a delivery credential, sent in
//! its own header beside any node bearer, to the [`Binding`] it was issued for,
//! and opens that binding's workspace. Faculties issues nothing and never
//! trusts ids a client names. The credential is re-resolved at stream open,
//! before every offer and at every confirmation, so revocation fences a live
//! stream at its next step.
//!
//! The selector and the receipts are Orient's: the stream runs
//! [`crate::orient::delivery::run_claimed_owner`], which writes each complete
//! report into the host's delivery ledger before its first byte and waits for
//! the confirmation. A confirmation settles exactly that delivery through the
//! ledger, recording its receipts through the claim's original route.
//!
//! Wire: `initialize` asking `capabilities.experimental["erlkonig/delivery"]`
//! with a resolvable credential gets the same capability echoed. `GET` on the
//! session opens one SSE stream per binding. Each delivery is one event with
//! `id: <delivery>` and a `notifications/erlkonig/news` notification
//! `{delivery, report, events}`. While anything is held for the persona on
//! this host, the stream instead opens with `notifications/erlkonig/held`
//! `{deliveries (this binding's own), blocked}` and delivers no news.
//! `erlkonig/delivery/confirm {delivery}` answers `{settled: true, already}`.
//! There is no release over MCP: reconciliation is the host operator's.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use anyhow::{bail, Context, Result};
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::sync::{mpsc, oneshot};
use triblespace::prelude::Id;
use zeroize::Zeroizing;

pub use crate::orient::ledger::Binding;
use crate::orient::ledger::{DeliveryLedger, Settlement, UnknownDelivery};

/// The request header carrying the delivery credential. Sensitive: never
/// logged, never echoed, never part of a URL.
pub const CREDENTIAL_HEADER: &str = "erlkonig-delivery-credential";
pub const CAPABILITY: &str = "erlkonig/delivery";
pub const NEWS_METHOD: &str = "notifications/erlkonig/news";
pub const HELD_METHOD: &str = "notifications/erlkonig/held";
pub const CONFIRM_METHOD: &str = "erlkonig/delivery/confirm";
/// JSON-RPC error: the receipt route the claim was prepared for is withdrawn.
pub const ROUTE_WITHDRAWN: i64 = -32010;

/// Why a credential gives no binding. Carries no credential material.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryRefused {
    Unknown,
    Revoked,
}

/// The host's authority, injected. `resolve` answers what a presented
/// credential is bound to now; `open` opens exactly that binding's workspace.
pub trait DeliveryAuthority: Send + Sync + 'static {
    fn resolve(&self, credential: &str) -> std::result::Result<Binding, DeliveryRefused>;
    fn open(&self, binding: &Binding) -> Result<crate::orient::Orient>;
    /// The node-held scope a resolved binding acts in: its owner directory
    /// (owner lock and delivery ledger) and its trusted habit root. Keyed
    /// off the binding the credential resolved to; a client never names
    /// it. `None`, the default, is the endpoint's own ([`Delivery::new`],
    /// [`Delivery::with_options`]), so an authority without per-binding
    /// scopes behaves as before.
    fn scope(&self, binding: &Binding) -> Option<DeliveryScope> {
        let _ = binding;
        None
    }
}

/// Where one binding's delivery acts: see [`DeliveryAuthority::scope`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryScope {
    /// The Orient owner directory: the owner lock and the delivery ledger
    /// for (pile, persona) live here, shared with any CLI owner that names
    /// the same directory.
    pub owner_dir: PathBuf,
    /// [`DeliveryOptions::habit_root`] for this binding.
    pub habit_root: Option<triblespace::core::collection::records::CollectionHandle>,
}

/// One endpoint's delivery state: the authority, where ledgers live, which
/// session negotiated which binding, the live stream per binding and the
/// offers waiting for their confirmation.
#[derive(Clone)]
pub struct Delivery {
    inner: Arc<Inner>,
}

struct Inner {
    authority: Arc<dyn DeliveryAuthority>,
    ledger_dir: PathBuf,
    poll_interval: std::time::Duration,
    habit_root: Option<triblespace::core::collection::records::CollectionHandle>,
    state: Mutex<Hub>,
}

/// A host's choices for its delivery endpoint. The default is the passive
/// owner.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeliveryOptions {
    /// Offer due habits through each bound stream's claim, evaluating only
    /// the Habit collection with exactly this handle (the host policy's
    /// trusted habit root, verified by the host for the binding's workspace
    /// and recipient). `None`, the default, keeps every owner passive. A host
    /// decision, never a client's: evaluating a habit runs its condition
    /// (`sh -c`, even for `every` and `daily at`) in the host process. When
    /// the binding's workspace routes Habit elsewhere, no habit is evaluated.
    pub habit_root: Option<triblespace::core::collection::records::CollectionHandle>,
}

#[derive(Default)]
struct Hub {
    /// The endpoint is stopping: no new stream opens.
    closing: bool,
    sessions: HashMap<String, Binding>,
    /// Binding id to the session holding its stream and its owner's stop.
    streams: HashMap<Id, LiveStream>,
    /// Delivery id to the waiting owner's acceptance.
    waiters: HashMap<Id, (Id, oneshot::Sender<()>)>,
    /// Every stream's owner thread, by binding, until joined.
    owners: Vec<(Id, std::thread::JoinHandle<()>)>,
    /// Owners that ended by panicking, by binding, with the panic's message.
    /// Kept for the endpoint's life: shown by [`Delivery::health`] and
    /// returned by [`Delivery::join`], never dropped by reaping.
    panicked: Vec<(Id, String)>,
}

struct LiveStream {
    session: String,
    cancel: crate::orient::delivery::OwnerCancel,
    held: bool,
    /// What the stream was opened with, kept to ask the authority again.
    binding: Binding,
    credential: Zeroizing<String>,
    scope: DeliveryScope,
}

/// One live or held stream, or an owner that panicked, for the host's
/// delivery health.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamHealth {
    pub binding: Id,
    pub held: bool,
    pub in_flight: usize,
    /// The owner for this binding panicked (its message): an operator
    /// alert. Its stream has ended; the entry stays for the endpoint's life.
    pub panicked: Option<String>,
}

/// One unresolved offer in a ledger, named for an operator's alert.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeldDelivery {
    pub delivery: Id,
    pub binding: Id,
    pub events: usize,
    /// Seconds since it was offered.
    pub age_secs: i64,
    /// An owner here is waiting for it right now (in flight), rather than
    /// it being uncertain with nobody left to confirm it.
    pub in_flight: bool,
}

impl Delivery {
    pub fn new(authority: Arc<dyn DeliveryAuthority>, ledger_dir: PathBuf) -> Self {
        Self::with_options(authority, ledger_dir, DeliveryOptions::default())
    }

    pub fn with_options(
        authority: Arc<dyn DeliveryAuthority>,
        ledger_dir: PathBuf,
        options: DeliveryOptions,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                authority,
                ledger_dir,
                poll_interval: std::time::Duration::from_millis(250),
                habit_root: options.habit_root,
                state: Mutex::new(Hub::default()),
            }),
        }
    }

    /// The scope `binding` acts in: the authority's, else the endpoint's.
    fn scope(&self, binding: &Binding) -> DeliveryScope {
        self.inner
            .authority
            .scope(binding)
            .unwrap_or_else(|| DeliveryScope {
                owner_dir: self.inner.ledger_dir.clone(),
                habit_root: self.inner.habit_root,
            })
    }

    fn hub(&self) -> std::sync::MutexGuard<'_, Hub> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Stop every stream so the endpoint's graceful drain can finish: their
    /// owners are cancelled (an unconfirmed offer stays offered, uncertain,
    /// held) and their bodies end on the cancel itself, whether or not the
    /// owner has stopped, so a stuck owner cannot hold the drain open. No
    /// stream opens afterwards.
    pub fn shutdown(&self) {
        let mut hub = self.hub();
        hub.closing = true;
        for stream in hub.streams.values() {
            stream.cancel.cancel();
        }
        hub.waiters.clear();
    }

    /// Wait until every stream's owner thread has ended (call
    /// [`Self::shutdown`] first), at most `timeout`. Their Orient stores and
    /// owner locks are closed when this returns `Ok`. A thread still running
    /// at the deadline is an error naming its binding, never a clean stop;
    /// so is any owner that panicked while this endpoint ran.
    pub fn join(&self, timeout: std::time::Duration) -> Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        let stuck = loop {
            let owners = std::mem::take(&mut self.hub().owners);
            let (finished, running): (Vec<_>, Vec<_>) = owners
                .into_iter()
                .partition(|(_, owner)| owner.is_finished());
            self.reap(finished);
            if running.is_empty() {
                break None;
            }
            let names: Vec<String> = running.iter().map(|(b, _)| format!("{b:x}")).collect();
            self.hub().owners.extend(running);
            if std::time::Instant::now() >= deadline {
                break Some(format!(
                    "delivery owners did not stop within {timeout:?} (bindings {}); their stores may still be open",
                    names.join(", ")
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let panicked: Vec<String> = self
            .hub()
            .panicked
            .iter()
            .map(|(binding, message)| format!("binding {binding:x}: {message}"))
            .collect();
        let panicked = (!panicked.is_empty()).then(|| {
            format!(
                "delivery owners panicked ({}); their streams ended",
                panicked.join("; ")
            )
        });
        match (stuck, panicked) {
            (None, None) => Ok(()),
            (Some(one), None) | (None, Some(one)) => bail!("{one}"),
            (Some(stuck), Some(panicked)) => bail!("{stuck}; {panicked}"),
        }
    }

    /// Join ended owner threads. An owner whose thread still ended in a
    /// panic (outside the owner's own catch) is recorded, never dropped.
    fn reap(&self, finished: Vec<(Id, std::thread::JoinHandle<()>)>) {
        for (binding, owner) in finished {
            if let Err(payload) = owner.join() {
                self.owner_panicked(binding, payload.as_ref());
            }
        }
    }

    /// An owner ended by panicking: say so where it ends, naming the
    /// binding, and keep it in the delivery health.
    fn owner_panicked(&self, binding: Id, payload: &(dyn std::any::Any + Send)) {
        let message = payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic with a non-text payload".to_owned());
        eprintln!(
            "ALERT orient delivery owner for binding {binding:x} panicked: {message}; its stream ended and the panic stays in the delivery health"
        );
        self.hub().panicked.push((binding, message));
    }

    /// End every live or held stream whose credential no longer resolves to
    /// exactly the binding it was opened with, without stopping the
    /// endpoint or any other stream, and wait at most `timeout` for their
    /// owners to stop. When this returns `Ok`, their owner locks are
    /// released, so a newcomer for the persona binds cleanly. Offers they
    /// made stay in the ledger exactly as they are: offered, uncertain,
    /// held. Returns the ended bindings.
    ///
    /// The host calls this after it changes what a credential resolves to
    /// (a pause, a successor, a rotation). Faculties does not poll: the
    /// authority's answer changes only when the host changes it, so the
    /// host knows the moment, and an idle stream already re-resolves before
    /// its next offer and at every confirmation.
    pub fn revalidate(&self, timeout: std::time::Duration) -> Result<Vec<Id>> {
        let deadline = std::time::Instant::now() + timeout;
        let live: Vec<(Id, String, Binding, Zeroizing<String>, DeliveryScope)> = self
            .hub()
            .streams
            .iter()
            .map(|(id, stream)| {
                (
                    *id,
                    stream.session.clone(),
                    stream.binding.clone(),
                    stream.credential.clone(),
                    stream.scope.clone(),
                )
            })
            .collect();
        // Ask the authority outside the hub lock: it may take its own. A
        // binding whose node-held scope changed is ended as well: its owner
        // holds the old directory's lock and evaluates under the old root.
        let stale: Vec<(Id, String)> = live
            .into_iter()
            .filter(|(_, _, binding, credential, scope)| {
                !matches!(self.inner.authority.resolve(credential),
                    Ok(now) if now == *binding && self.scope(&now) == *scope)
            })
            .map(|(id, session, _, _, _)| (id, session))
            .collect();
        let mut ended = Vec::new();
        {
            let mut hub = self.hub();
            for (id, session) in stale {
                // Only the stream that was checked: a newer one for the same
                // binding was opened with a credential that resolved then.
                if hub
                    .streams
                    .get(&id)
                    .is_some_and(|stream| stream.session == session)
                {
                    if let Some(stream) = hub.streams.remove(&id) {
                        stream.cancel.cancel();
                    }
                    // Its waiting owner stops; the offer stays offered.
                    hub.waiters.retain(|_, (owner, _)| *owner != id);
                    ended.push(id);
                }
            }
        }
        ended.sort();
        // Their owners release the lock as they end.
        loop {
            let running: Vec<String> = self
                .hub()
                .owners
                .iter()
                .filter(|(binding, owner)| ended.contains(binding) && !owner.is_finished())
                .map(|(binding, _)| format!("{binding:x}"))
                .collect();
            if running.is_empty() {
                return Ok(ended);
            }
            if std::time::Instant::now() >= deadline {
                bail!(
                    "revoked delivery owners did not stop within {timeout:?} (bindings {}); their owner locks may still be held",
                    running.join(", ")
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Live and held streams on this endpoint.
    pub fn health(&self) -> Vec<StreamHealth> {
        let hub = self.hub();
        let mut out: Vec<_> = hub
            .streams
            .iter()
            .map(|(binding, stream)| StreamHealth {
                binding: *binding,
                held: stream.held,
                in_flight: hub.waiters.values().filter(|(b, _)| b == binding).count(),
                panicked: None,
            })
            .chain(hub.panicked.iter().map(|(binding, message)| StreamHealth {
                binding: *binding,
                held: false,
                in_flight: 0,
                panicked: Some(message.clone()),
            }))
            .collect();
        out.sort_by_key(|health| health.binding);
        out
    }

    /// Every unresolved offer in this persona's ledger on `pile`, by binding
    /// and age. Non-empty means delivery to this persona is stopped here: an
    /// operator alert, never a quiet status.
    /// Offers in the endpoint's own owner directory; a binding with its
    /// own scope is listed by [`Self::held_for`].
    pub fn held(&self, pile: &std::path::Path, persona: Id) -> Result<Vec<HeldDelivery>> {
        self.held_in(&self.inner.ledger_dir, pile, persona)
    }

    /// Every unresolved offer for `binding`'s persona on `pile`, in the
    /// owner directory that binding's scope names.
    pub fn held_for(&self, binding: &Binding, pile: &std::path::Path) -> Result<Vec<HeldDelivery>> {
        self.held_in(&self.scope(binding).owner_dir, pile, binding.persona)
    }

    fn held_in(
        &self,
        owner_dir: &std::path::Path,
        pile: &std::path::Path,
        persona: Id,
    ) -> Result<Vec<HeldDelivery>> {
        let dir = DeliveryLedger::path(owner_dir, pile, persona)?;
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let ledger = DeliveryLedger::open(owner_dir, pile, persona)?;
        let now = crate::clock::now()?.to_tai_seconds().floor() as i64;
        let hub = self.hub();
        Ok(ledger
            .unresolved()?
            .into_iter()
            .map(|entry| HeldDelivery {
                delivery: entry.delivery,
                binding: entry.binding.id,
                events: entry.claim.events.len(),
                age_secs: now - entry.claimed_at,
                in_flight: hub.waiters.contains_key(&entry.delivery),
            })
            .collect())
    }

    /// Resolve the request's credential. `None` without the header.
    fn resolve(
        &self,
        headers: &HeaderMap,
    ) -> Option<std::result::Result<Binding, DeliveryRefused>> {
        let mut values = headers.get_all(CREDENTIAL_HEADER).iter();
        let value = values.next()?;
        if values.next().is_some() {
            return Some(Err(DeliveryRefused::Unknown));
        }
        let credential = Zeroizing::new(value.to_str().ok()?.to_owned());
        Some(self.inner.authority.resolve(&credential))
    }

    /// The binding an `initialize` may negotiate, read on the I/O side so the
    /// worker never sees the credential.
    pub(super) fn negotiable(&self, headers: &HeaderMap) -> Option<Binding> {
        self.resolve(headers)?.ok()
    }

    /// Record a negotiated session. Called by the worker after it allocated
    /// the session id.
    pub(super) fn bind_session(&self, session: &str, binding: Binding) {
        self.hub().sessions.insert(session.to_owned(), binding);
    }

    /// A session ended (DELETE or expiry). Its stream, if any, stops.
    pub(super) fn end_session(&self, session: &str) {
        let mut hub = self.hub();
        hub.sessions.remove(session);
        let ended: Vec<Id> = hub
            .streams
            .iter()
            .filter(|(_, stream)| stream.session == session)
            .map(|(binding, _)| *binding)
            .collect();
        for binding in ended {
            if let Some(stream) = hub.streams.remove(&binding) {
                stream.cancel.cancel();
            }
            hub.waiters.retain(|_, (owner, _)| *owner != binding);
        }
    }

    /// Whether this session negotiated delivery.
    pub(super) fn negotiated(&self, session: &str) -> bool {
        self.hub().sessions.contains_key(session)
    }

    /// A streaming session is live, whatever its idle clock says.
    pub(super) fn streaming(&self, session: &str) -> bool {
        self.hub()
            .streams
            .values()
            .any(|stream| stream.session == session)
    }

    /// The session's binding, if the credential presented now still resolves
    /// to exactly it. Otherwise the HTTP refusal to answer with.
    fn authorized(
        &self,
        headers: &HeaderMap,
        session: Option<&str>,
    ) -> std::result::Result<Binding, Response> {
        let Some(session) = session else {
            return Err(plain(StatusCode::BAD_REQUEST, "Mcp-Session-Id is required"));
        };
        let negotiated = self.hub().sessions.get(session).cloned();
        let Some(negotiated) = negotiated else {
            return Err(plain(
                StatusCode::METHOD_NOT_ALLOWED,
                "This session did not negotiate delivery",
            ));
        };
        match self.resolve(headers) {
            Some(Ok(binding)) if binding == negotiated => Ok(binding),
            _ => Err(plain(
                StatusCode::FORBIDDEN,
                "Delivery credential does not authorize this session",
            )),
        }
    }

    /// `GET`: open this binding's one stream.
    pub(super) fn open_stream(
        &self,
        headers: &HeaderMap,
        session: Option<&str>,
        frame_limit: usize,
    ) -> Response {
        let binding = match self.authorized(headers, session) {
            Ok(binding) => binding,
            Err(response) => return response,
        };
        let session = session.expect("authorized").to_owned();
        let credential = match headers.get(CREDENTIAL_HEADER).and_then(|v| v.to_str().ok()) {
            Some(value) => Zeroizing::new(value.to_owned()),
            None => return plain(StatusCode::FORBIDDEN, "Delivery credential required"),
        };
        let cancel = crate::orient::delivery::OwnerCancel::new();
        let scope = self.scope(&binding);
        {
            let mut hub = self.hub();
            if hub.closing {
                return plain(StatusCode::SERVICE_UNAVAILABLE, "The endpoint is stopping");
            }
            if hub.streams.contains_key(&binding.id) {
                return plain(
                    StatusCode::CONFLICT,
                    "This binding already has a live delivery stream",
                );
            }
            hub.streams.insert(
                binding.id,
                LiveStream {
                    session: session.clone(),
                    cancel: cancel.clone(),
                    held: false,
                    binding: binding.clone(),
                    credential: credential.clone(),
                    scope,
                },
            );
        }
        let (tx, rx) = mpsc::channel::<Bytes>(4);
        let guard = StreamGuard {
            delivery: self.clone(),
            binding: binding.id,
            session,
            cancel: cancel.clone(),
        };
        // The body ends on the stop itself, not only when the owner drops its
        // sender: a stuck owner cannot hold the stream, or the drain, open.
        let stop: Pin<Box<dyn Future<Output = ()> + Send>> = {
            let cancel = cancel.clone();
            Box::pin(async move { cancel.cancelled().await })
        };
        let delivery = self.clone();
        let binding_id = binding.id;
        let spawned = std::thread::Builder::new()
            .name("orient-delivery".to_owned())
            .spawn(move || {
                // The owner catches its own unwind so the panic is recorded
                // where it ends, whether or not anyone reaps this thread.
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    delivery.run_stream(&binding, credential, tx, cancel, frame_limit)
                }));
                match ran {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => eprintln!(
                        "orient delivery stream for binding {:x} ended: {error:#}",
                        binding.id
                    ),
                    Err(payload) => delivery.owner_panicked(binding.id, payload.as_ref()),
                }
            });
        match spawned {
            Ok(owner) => {
                let mut hub = self.hub();
                // Ended streams are joined lazily; only live ones accumulate.
                let (done, live): (Vec<_>, Vec<_>) = std::mem::take(&mut hub.owners)
                    .into_iter()
                    .partition(|(_, owner)| owner.is_finished());
                hub.owners = live;
                hub.owners.push((binding_id, owner));
                drop(hub);
                self.reap(done);
            }
            Err(_) => {
                drop(guard);
                return plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Could not start the delivery stream",
                );
            }
        }
        let mut response = Body::from_stream(SseBody {
            stop: Some(stop),
            rx,
            _guard: guard,
        })
        .into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        response
    }

    fn run_stream(
        &self,
        binding: &Binding,
        credential: Zeroizing<String>,
        tx: mpsc::Sender<Bytes>,
        cancel: crate::orient::delivery::OwnerCancel,
        frame_limit: usize,
    ) -> Result<()> {
        let orient = self.inner.authority.open(binding)?;
        let pile = orient.pile_path().to_owned();
        let scope = self.scope(binding);
        let ledger = DeliveryLedger::open(&scope.owner_dir, &pile, binding.persona)?;
        let unresolved = ledger.unresolved()?;
        if !unresolved.is_empty() {
            let own: Vec<serde_json::Value> = unresolved
                .iter()
                .filter(|entry| entry.binding == *binding)
                .map(|entry| {
                    serde_json::json!({
                        "delivery": format!("{:x}", entry.delivery),
                        "events": entry.claim.events.iter().map(|e| format!("{e:x}")).collect::<Vec<_>>(),
                        "claimed_at": rfc3339(entry.claimed_at),
                    })
                })
                .collect();
            let blocked = own.len() < unresolved.len();
            if let Some(stream) = self.hub().streams.get_mut(&binding.id) {
                stream.held = true;
            }
            eprintln!(
                "ALERT orient delivery held: {} unresolved offer(s) stop delivery for persona {:x} on this host; operator reconciliation required ({})",
                unresolved.len(),
                binding.persona,
                ledger.dir().display()
            );
            let held = serde_json::json!({
                "jsonrpc": "2.0",
                "method": HELD_METHOD,
                "params": { "deliveries": own, "blocked": blocked },
            });
            tx.try_send(Bytes::from(format!("data: {held}\n\n")))
                .map_err(|_| anyhow::anyhow!("delivery stream closed before the held notice"))?;
            // Held: no news. Keep the stream until the client or a stop ends it.
            wait_while_held(&cancel, &tx);
            return Ok(());
        }
        let mut transport = StreamTransport {
            delivery: self.clone(),
            binding: binding.clone(),
            credential,
            tx,
            frame_limit,
        };
        crate::orient::delivery::run_claimed_owner(
            &orient,
            binding,
            &ledger,
            &mut transport,
            &crate::orient::delivery::OwnerOptions {
                poll_interval: self.inner.poll_interval,
                run_for: None,
                evaluate_habits: scope.habit_root.is_some(),
                habit_root: scope.habit_root,
            },
            &scope.owner_dir,
            crate::orient::delivery::OwnerStop::Cancel(cancel),
        )
        .map(drop)
    }

    /// `erlkonig/delivery/confirm`: settle exactly this delivery for this
    /// session's binding. Blocking: call from a blocking context.
    pub(super) fn confirm(
        &self,
        headers: &HeaderMap,
        session: Option<&str>,
        request_id: &serde_json::Value,
        params: &serde_json::Value,
    ) -> Response {
        let binding = match self.authorized(headers, session) {
            Ok(binding) => binding,
            Err(response) => return response,
        };
        let rpc_error = |code: i64, message: &str| {
            json_response(serde_json::json!({
                "jsonrpc": "2.0", "id": request_id,
                "error": { "code": code, "message": message },
            }))
        };
        let Some(delivery) = params
            .get("delivery")
            .and_then(|value| value.as_str())
            .filter(|value| value.len() == 32)
            .and_then(Id::from_hex)
        else {
            return rpc_error(-32602, "params.delivery must be a 32-hex delivery id");
        };
        let outcome = (|| -> Result<Settlement> {
            let orient = self.inner.authority.open(&binding)?;
            let ledger = DeliveryLedger::open(
                &self.scope(&binding).owner_dir,
                orient.pile_path(),
                binding.persona,
            )?;
            ledger.settle(&binding, delivery, |claim| orient.present(claim))
        })();
        match outcome {
            Ok(settlement) => {
                let waiter = self.hub().waiters.remove(&delivery);
                if let Some((_, accepted)) = waiter {
                    let _ = accepted.send(());
                }
                json_response(serde_json::json!({
                    "jsonrpc": "2.0", "id": request_id,
                    "result": { "settled": true, "already": settlement == Settlement::AlreadySettled },
                }))
            }
            Err(error) if error.is::<UnknownDelivery>() => {
                rpc_error(-32602, "no such delivery for this binding")
            }
            Err(error) if error.is::<crate::orient::ReceiptRouteWithdrawn>() => {
                rpc_error(ROUTE_WITHDRAWN, "receipt route withdrawn; delivery held")
            }
            Err(error) if error.is::<crate::orient::ledger::ReleasedDelivery>() => {
                rpc_error(-32602, "no such delivery for this binding")
            }
            Err(error) => {
                eprintln!("orient delivery confirm failed: {error:#}");
                rpc_error(
                    -32603,
                    "confirmation could not be recorded; the delivery stays held",
                )
            }
        }
    }
}

/// Wait while a held stream stays open: until the owner stop, or the client
/// goes away (the receiver is dropped).
fn wait_while_held(cancel: &crate::orient::delivery::OwnerCancel, tx: &mpsc::Sender<Bytes>) {
    while !cancel.is_cancelled() && !tx.is_closed() {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

struct StreamTransport {
    delivery: Delivery,
    binding: Binding,
    credential: Zeroizing<String>,
    tx: mpsc::Sender<Bytes>,
    frame_limit: usize,
}

impl StreamTransport {
    /// The notification's serialized JSON: what the wire v1 frame bound
    /// (`Limits::response_bytes`) counts. The SSE `id:`/`data:` framing
    /// around it is not counted.
    fn data(report: &crate::orient::delivery::ClaimedReport) -> String {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": NEWS_METHOD,
            "params": {
                "delivery": format!("{:x}", report.delivery),
                "report": report.report,
                "events": report.events.iter().map(|e| format!("{e:x}")).collect::<Vec<_>>(),
            },
        })
        .to_string()
    }

    fn frame(report: &crate::orient::delivery::ClaimedReport) -> Bytes {
        Bytes::from(format!(
            "id: {:x}\ndata: {}\n\n",
            report.delivery,
            Self::data(report)
        ))
    }
}

impl crate::orient::delivery::ClaimedTransport for StreamTransport {
    fn admit(&mut self, report: &crate::orient::delivery::ClaimedReport) -> Result<()> {
        match self.delivery.inner.authority.resolve(&self.credential) {
            Ok(binding) if binding == self.binding => {}
            _ => bail!("delivery credential no longer authorizes this binding; nothing offered"),
        }
        if Self::data(report).len() > self.frame_limit {
            bail!("Orient report exceeds the delivery frame limit; nothing offered");
        }
        if self.tx.is_closed() || self.tx.capacity() == 0 {
            bail!("delivery stream is closed or stalled; nothing offered");
        }
        Ok(())
    }

    fn send(
        &mut self,
        report: crate::orient::delivery::ClaimedReport,
    ) -> Result<oneshot::Receiver<()>> {
        let (accepted, settled) = oneshot::channel();
        self.delivery
            .hub()
            .waiters
            .insert(report.delivery, (self.binding.id, accepted));
        self.tx
            .try_send(Self::frame(&report))
            .context("delivery stream closed after the offer was written; it is uncertain")?;
        Ok(settled)
    }
}

/// Ends the stream's registration when its body is dropped (the client left
/// or the connection broke), stopping the owner and abandoning its waiters:
/// an offer whose confirmation never came stays offered, uncertain, held.
struct StreamGuard {
    delivery: Delivery,
    binding: Id,
    session: String,
    cancel: crate::orient::delivery::OwnerCancel,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        let mut hub = self.delivery.hub();
        if hub
            .streams
            .get(&self.binding)
            .is_some_and(|stream| stream.session == self.session)
        {
            hub.streams.remove(&self.binding);
        }
        let binding = self.binding;
        hub.waiters.retain(|_, (owner, _)| *owner != binding);
    }
}

struct SseBody {
    /// The owner's stop; `None` once it fired. Polled before any frame, so a
    /// stopped stream ends however its owner is doing.
    stop: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    rx: mpsc::Receiver<Bytes>,
    _guard: StreamGuard,
}

impl futures_util::Stream for SseBody {
    type Item = std::result::Result<Bytes, std::convert::Infallible>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(stop) = this.stop.as_mut() else {
            return Poll::Ready(None);
        };
        if stop.as_mut().poll(cx).is_ready() {
            this.stop = None;
            return Poll::Ready(None);
        }
        this.rx.poll_recv(cx).map(|item| item.map(Ok))
    }
}

/// The JSON-RPC method and id of a POST body, if it is a single request.
pub(super) fn request_method(
    body: &[u8],
) -> Option<(String, serde_json::Value, serde_json::Value)> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let method = value.get("method")?.as_str()?.to_owned();
    let id = value.get("id")?.clone();
    let params = value
        .get("params")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Some((method, id, params))
}

/// Whether an `initialize` asks for delivery.
pub(super) fn requests_delivery(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer(&format!(
                    "/params/capabilities/experimental/{}",
                    CAPABILITY.replace('/', "~1")
                ))
                .map(|capability| capability.is_object())
        })
        .unwrap_or(false)
}

/// Add the echoed capability to an `initialize` result.
pub(super) fn echo_capability(response: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(response).ok()?;
    let capabilities = value.pointer_mut("/result/capabilities")?.as_object_mut()?;
    capabilities.insert(
        "experimental".to_owned(),
        serde_json::json!({ CAPABILITY: {} }),
    );
    Some(value.to_string())
}

fn rfc3339(tai_seconds: i64) -> String {
    let epoch = hifitime::Epoch::from_tai_seconds(tai_seconds as f64);
    let unix = epoch.to_unix_seconds().floor() as i64;
    chrono::DateTime::<chrono::Utc>::from_timestamp(unix, 0)
        .map(|at| at.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn json_response(value: serde_json::Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn plain(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "error": message }).to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nobody;
    impl DeliveryAuthority for Nobody {
        fn resolve(&self, _: &str) -> std::result::Result<Binding, DeliveryRefused> {
            Err(DeliveryRefused::Unknown)
        }
        fn open(&self, _: &Binding) -> Result<crate::orient::Orient> {
            bail!("no workspace")
        }
    }

    #[test]
    fn a_join_that_times_out_is_an_error_naming_the_binding_and_keeps_the_owner() {
        let delivery = Delivery::new(Arc::new(Nobody), std::env::temp_dir());
        let binding = *triblespace::prelude::ufoid();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let owner = std::thread::spawn(move || {
            let _ = held.recv();
        });
        delivery.hub().owners.push((binding, owner));
        let error = delivery
            .join(std::time::Duration::from_millis(100))
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains(&format!("{binding:x}")) && text.contains("did not stop"),
            "{text}"
        );
        // Still owned, so a later join can settle it.
        release.send(()).unwrap();
        delivery.join(std::time::Duration::from_secs(10)).unwrap();
        assert!(delivery.hub().owners.is_empty());
    }
}
