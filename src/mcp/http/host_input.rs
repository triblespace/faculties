//! Pre-admission for blocking regular-file inputs and non-blocking pending
//! waits (such as Tier-2 immune review). Off-owner helpers never touch the
//! serialized worker state; the worker alone re-verifies sessions/grants and
//! runs each continuation.
use super::{error, rpc_response, Principal, ScopedFaculty, Work, Worker};
use crate::mcp::{
    collect_native, error_response, input::InputBudget, Bytes, Call, Faculty, HostInput,
    PendingWork,
};
use anyhow::Result;
use axum::{http::StatusCode, response::Response};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit};
use triblespace::core::id::Id;

/// Maximum concurrent off-owner pending waits (each also holds an HTTP
/// admission permit).
const MAX_PENDING_CALLS: usize = 16;

pub(super) enum Inbox {
    Request(Work),
    OpenNotifications {
        session: String,
        principal: Principal,
        reply: oneshot::Sender<Response>,
    },
    Ready(u64, Result<Bytes>, ReadSlot),
    PendingReady(u64, Result<()>),
    Stopping,
}

pub(super) enum Dispatch<'a> {
    Reply(Response),
    Input(String, Principal, Call, HostInput<'a>),
    Pending(String, Principal, Call, PendingWork<'a>),
    Cancel(String, String),
}

pub(super) fn route<'a>(session: String, call: Call, faculty: &'a dyn Faculty) -> Dispatch<'a> {
    // Keep adapter validation and ordinary unwinds inside the RPC boundary.
    let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        faculty.prepare_host_input(&call.name, call.arguments.clone())
    }))
    .unwrap_or_else(|_| Err(anyhow::anyhow!("faculty input preparation panicked")));
    match plan {
        Ok(Some(input)) => return Dispatch::Input(session, Principal::Node, call, input),
        Ok(None) => {}
        Err(e) => {
            return Dispatch::Reply(reply(Call::reply(
                call.limits,
                &call.id,
                call.budget,
                collect_native(call.budget, &AtomicBool::new(false), |_| Err(e)),
            )));
        }
    }
    let pending = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        faculty.prepare_pending(&call.name, call.arguments.clone())
    }))
    .unwrap_or_else(|_| Err(anyhow::anyhow!("faculty pending preparation panicked")));
    match pending {
        Ok(Some(work)) => Dispatch::Pending(session, Principal::Node, call, work),
        Ok(None) => Dispatch::Reply(reply(call.run(faculty, &AtomicBool::new(false)))),
        Err(e) => Dispatch::Reply(reply(Call::reply(
            call.limits,
            &call.id,
            call.budget,
            collect_native(call.budget, &AtomicBool::new(false), |_| Err(e)),
        ))),
    }
}

pub(super) fn route_scoped<'a>(
    session: String,
    grant: Id,
    call: Call,
    scoped: &'a dyn ScopedFaculty,
) -> Dispatch<'a> {
    let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scoped.prepare_host_input(grant, &call.name, call.arguments.clone())
    }))
    .unwrap_or_else(|_| Err(anyhow::anyhow!("scoped faculty input preparation panicked")));
    match plan {
        Ok(Some(input)) => return Dispatch::Input(session, Principal::Scoped(grant), call, input),
        Ok(None) => {}
        Err(e) => {
            return Dispatch::Reply(reply(Call::reply(
                call.limits,
                &call.id,
                call.budget,
                collect_native(call.budget, &AtomicBool::new(false), |_| Err(e)),
            )));
        }
    }
    let pending = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scoped.prepare_pending(grant, &call.name, call.arguments.clone())
    }))
    .unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "scoped faculty pending preparation panicked"
        ))
    });
    match pending {
        Ok(Some(work)) => Dispatch::Pending(session, Principal::Scoped(grant), call, work),
        Ok(None) => Dispatch::Reply(reply(call.run_with(
            |name, args, out| scoped.call(grant, name, args, out),
            &AtomicBool::new(false),
        ))),
        Err(e) => Dispatch::Reply(reply(Call::reply(
            call.limits,
            &call.id,
            call.budget,
            collect_native(call.budget, &AtomicBool::new(false), |_| Err(e)),
        ))),
    }
}

fn reply(result: Result<String>) -> Response {
    match result {
        Ok(frame) => rpc_response(Some(frame)),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not encode bounded tool response",
        ),
    }
}

// An OS consent dialog may outlive an HTTP endpoint. Installing another
// endpoint in the same process must not allocate another blocked OS thread.
static READING: AtomicBool = AtomicBool::new(false);
pub(super) struct ReadSlot;
impl ReadSlot {
    fn take() -> Option<Self> {
        READING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}
impl Drop for ReadSlot {
    fn drop(&mut self) {
        READING.store(false, Ordering::Release);
    }
}

type Reply = oneshot::Sender<(Response, OwnedSemaphorePermit)>;
struct Waiting<'a> {
    serial: u64,
    session: String,
    principal: Principal,
    call: Call,
    finish: Box<dyn FnOnce(Bytes, &mut crate::out::Out<'_>) -> Result<()> + 'a>,
    reply: Reply,
    admission: OwnedSemaphorePermit,
}

struct PendingCall<'a> {
    session: String,
    principal: Principal,
    call: Call,
    cancelled: Arc<AtomicBool>,
    finish: Box<dyn FnOnce(&mut crate::out::Out<'_>) -> Result<()> + 'a>,
    reply: Reply,
    admission: OwnedSemaphorePermit,
}

pub(super) struct Inputs<'a> {
    inbox: mpsc::WeakSender<Inbox>,
    waiting: Option<Waiting<'a>>,
    pending: HashMap<u64, PendingCall<'a>>,
    serial: u64,
    stopping: bool,
}

impl<'a> Inputs<'a> {
    pub(super) fn new(inbox: mpsc::WeakSender<Inbox>) -> Self {
        Self {
            inbox,
            waiting: None,
            pending: HashMap::new(),
            serial: 0,
            stopping: false,
        }
    }

    fn is_pending_request(&self, session: &str, request_id: &str) -> bool {
        self.waiting
            .as_ref()
            .is_some_and(|w| w.session == session && w.call.id == request_id)
            || self
                .pending
                .values()
                .any(|p| p.session == session && p.call.id == request_id)
    }

    fn has_pending_session(&self, session: &str) -> bool {
        self.waiting.as_ref().is_some_and(|w| w.session == session)
            || self.pending.values().any(|p| p.session == session)
    }

    fn cancel(&mut self) {
        if let Some(wait) = self.waiting.take() {
            let frame = error_response(
                wait.call.limits,
                &wait.call.id,
                -32800,
                "host input cancelled before native operation admission",
            );
            let _ = wait.reply.send((reply(frame), wait.admission));
        }
    }

    fn cancel_pending_entry(entry: PendingCall<'a>) {
        entry.cancelled.store(true, Ordering::Release);
        let frame = error_response(
            entry.call.limits,
            &entry.call.id,
            -32800,
            "pending operation cancelled before native operation admission",
        );
        let _ = entry.reply.send((reply(frame), entry.admission));
    }

    fn cancel_all_pending(&mut self) {
        for (_, entry) in self.pending.drain() {
            Self::cancel_pending_entry(entry);
        }
    }

    fn cancel_missing_sessions(&mut self, worker: &Worker<'a>) {
        if self
            .waiting
            .as_ref()
            .is_some_and(|w| !worker.sessions.contains_key(&w.session))
        {
            self.cancel();
        }
        let stale: Vec<u64> = self
            .pending
            .iter()
            .filter_map(|(&serial, entry)| {
                (!worker.sessions.contains_key(&entry.session)).then_some(serial)
            })
            .collect();
        for serial in stale {
            if let Some(entry) = self.pending.remove(&serial) {
                Self::cancel_pending_entry(entry);
            }
        }
    }

    pub(super) fn handle(&mut self, worker: &mut Worker<'a>, event: Inbox) {
        worker.expire(|id| self.has_pending_session(id));
        self.cancel_missing_sessions(worker);
        match event {
            Inbox::Stopping => {
                self.stopping = true;
                self.cancel();
                self.cancel_all_pending();
            }
            Inbox::OpenNotifications {
                session,
                principal,
                reply,
            } => {
                let response = worker.open_notifications(&session, principal);
                let _ = reply.send(response);
            }
            Inbox::Ready(serial, bytes, _slot) => {
                if self.waiting.as_ref().is_some_and(|w| w.serial == serial) {
                    let wait = self.waiting.take().unwrap();
                    if let Err(response) =
                        worker.verify_session(&wait.session, wait.principal, "host_input_ready")
                    {
                        let _ = wait.reply.send((response, wait.admission));
                        return;
                    }
                    let result = collect_native(wait.call.budget, &AtomicBool::new(false), |out| {
                        (wait.finish)(bytes?, out)
                    });
                    worker.touch_session(&wait.session);
                    let response = reply(Call::reply(
                        wait.call.limits,
                        &wait.call.id,
                        wait.call.budget,
                        result,
                    ));
                    let _ = wait.reply.send((response, wait.admission));
                }
            }
            Inbox::PendingReady(serial, wait_result) => {
                let Some(entry) = self.pending.remove(&serial) else {
                    return;
                };
                if let Err(response) =
                    worker.verify_session(&entry.session, entry.principal, "pending_ready")
                {
                    let _ = entry.reply.send((response, entry.admission));
                    return;
                }
                let result = collect_native(entry.call.budget, &AtomicBool::new(false), |out| {
                    wait_result?;
                    (entry.finish)(out)
                });
                worker.touch_session(&entry.session);
                let response = reply(Call::reply(
                    entry.call.limits,
                    &entry.call.id,
                    entry.call.budget,
                    result,
                ));
                let _ = entry.reply.send((response, entry.admission));
            }
            Inbox::Request(work) => {
                let outcome = worker.dispatch(
                    work.command,
                    work.session,
                    work.principal,
                    work.negotiated,
                    |session, request_id| self.is_pending_request(session, request_id),
                );
                let response = match outcome {
                    Dispatch::Reply(response) => response,
                    Dispatch::Cancel(session, request) => {
                        if self
                            .waiting
                            .as_ref()
                            .is_some_and(|w| w.session == session && w.call.id == request)
                        {
                            self.cancel();
                        }
                        let matching: Vec<u64> = self
                            .pending
                            .iter()
                            .filter_map(|(&serial, entry)| {
                                (entry.session == session && entry.call.id == request)
                                    .then_some(serial)
                            })
                            .collect();
                        for serial in matching {
                            if let Some(entry) = self.pending.remove(&serial) {
                                Self::cancel_pending_entry(entry);
                            }
                        }
                        rpc_response(None)
                    }
                    Dispatch::Input(session, principal, call, input) => {
                        if self.stopping {
                            error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "endpoint stopping before host input",
                            )
                        } else if let Some(slot) = ReadSlot::take() {
                            self.serial = self
                                .serial
                                .checked_add(1)
                                .expect("host input sequence exhausted");
                            let serial = self.serial;
                            let inbox = self.inbox.clone();
                            let HostInput { path, finish } = input;
                            let started = std::thread::Builder::new()
                                .name("mcp-host-input".into())
                                .spawn(move || {
                                    let result = std::panic::catch_unwind(|| {
                                        InputBudget::per_call().host_file(&path)
                                    })
                                    .unwrap_or_else(|_| {
                                        Err(anyhow::anyhow!("host input reader panicked"))
                                    });
                                    if let Some(tx) = inbox.upgrade() {
                                        let _ =
                                            tx.blocking_send(Inbox::Ready(serial, result, slot));
                                    }
                                });
                            if started.is_ok() {
                                self.waiting = Some(Waiting {
                                    serial,
                                    session,
                                    principal,
                                    call,
                                    finish,
                                    reply: work.reply,
                                    admission: work.admission,
                                });
                                return;
                            }
                            error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "host input reader could not start",
                            )
                        } else {
                            error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "host input reader busy; operation was not admitted",
                            )
                        }
                    }
                    Dispatch::Pending(session, principal, call, pending) => {
                        if self.stopping {
                            error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "endpoint stopping before pending operation",
                            )
                        } else if self.pending.len() >= MAX_PENDING_CALLS {
                            error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "too many pending operations; operation was not admitted",
                            )
                        } else {
                            self.serial = self
                                .serial
                                .checked_add(1)
                                .expect("host input sequence exhausted");
                            let serial = self.serial;
                            let inbox = self.inbox.clone();
                            let cancelled = Arc::new(AtomicBool::new(false));
                            let cancelled_for_thread = cancelled.clone();
                            let PendingWork { wait, finish } = pending;
                            let started = std::thread::Builder::new()
                                .name("mcp-pending-work".into())
                                .spawn(move || {
                                    let result = std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(|| {
                                            wait(&cancelled_for_thread)
                                        }),
                                    )
                                    .unwrap_or_else(|_| {
                                        Err(anyhow::anyhow!("pending operation waiter panicked"))
                                    });
                                    if let Some(tx) = inbox.upgrade() {
                                        let _ =
                                            tx.blocking_send(Inbox::PendingReady(serial, result));
                                    }
                                });
                            if started.is_ok() {
                                self.pending.insert(
                                    serial,
                                    PendingCall {
                                        session,
                                        principal,
                                        call,
                                        cancelled,
                                        finish,
                                        reply: work.reply,
                                        admission: work.admission,
                                    },
                                );
                                return;
                            }
                            error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "pending operation waiter could not start",
                            )
                        }
                    }
                };
                // Session deletion, including an explicit close after an
                // external client has abandoned the HTTP call, revokes its wait.
                self.cancel_missing_sessions(worker);
                let _ = work.reply.send((response, work.admission));
            }
        }
    }
}
