//! Pre-admission for blocking regular-file inputs. A read owns only the path,
//! a slot, and a weak return address. The owner alone can run the continuation.
use super::{error, rpc_response, Principal, ScopedFaculty, Work, Worker};
use crate::mcp::{collect_native, error_response, input::InputBudget, Bytes, Call, Faculty, HostInput};
use triblespace::core::id::Id;
use anyhow::Result;
use axum::{http::StatusCode, response::Response};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit};

pub(super) enum Inbox {
    Request(Work),
    Ready(u64, Result<Bytes>, ReadSlot),
    Stopping,
}

pub(super) enum Dispatch<'a> {
    Reply(Response),
    Input(String, Principal, Call, HostInput<'a>),
    Cancel(String, String),
}

pub(super) fn route<'a>(session: String, call: Call, faculty: &'a dyn Faculty) -> Dispatch<'a> {
    // Keep adapter validation and ordinary unwinds inside the RPC boundary.
    let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
        faculty.prepare_host_input(&call.name, call.arguments.clone())
    )).unwrap_or_else(|_| Err(anyhow::anyhow!("faculty input preparation panicked")));
    match plan {
        Ok(Some(input)) => Dispatch::Input(session, Principal::Node, call, input),
        Ok(None) => Dispatch::Reply(reply(call.run(faculty, &AtomicBool::new(false)))),
        Err(e) => Dispatch::Reply(reply(Call::reply(call.limits, &call.id, call.budget,
            collect_native(call.budget, &AtomicBool::new(false), |_| Err(e))))),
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
        Ok(Some(input)) => Dispatch::Input(session, Principal::Scoped(grant), call, input),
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
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "could not encode bounded tool response"),
    }
}

// An OS consent dialog may outlive an HTTP endpoint. Installing another
// endpoint in the same process must not allocate another blocked OS thread.
static READING: AtomicBool = AtomicBool::new(false);
pub(super) struct ReadSlot;
impl ReadSlot {
    fn take() -> Option<Self> {
        READING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).ok().map(|_| Self)
    }
}
impl Drop for ReadSlot {
    fn drop(&mut self) { READING.store(false, Ordering::Release); }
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

pub(super) struct Inputs<'a> {
    inbox: mpsc::WeakSender<Inbox>,
    waiting: Option<Waiting<'a>>,
    serial: u64,
    stopping: bool,
}

impl<'a> Inputs<'a> {
    pub(super) fn new(inbox: mpsc::WeakSender<Inbox>) -> Self {
        Self { inbox, waiting: None, serial: 0, stopping: false }
    }

    fn cancel(&mut self) {
        if let Some(wait) = self.waiting.take() {
            let frame = error_response(wait.call.limits, &wait.call.id, -32800,
                "host input cancelled before native operation admission");
            let _ = wait.reply.send((reply(frame), wait.admission));
        }
    }

    pub(super) fn handle(&mut self, worker: &mut Worker<'a>, event: Inbox) {
        worker.expire();
        if self.waiting.as_ref().is_some_and(|w| !worker.sessions.contains_key(&w.session)) {
            self.cancel();
        }
        match event {
            Inbox::Stopping => { self.stopping = true; self.cancel(); }
            Inbox::Ready(serial, bytes, _slot) => {
                if self.waiting.as_ref().is_some_and(|w| w.serial == serial) {
                    let wait = self.waiting.take().unwrap();
                    if !worker.verify_session(&wait.session, wait.principal) {
                        let response = error(
                            StatusCode::UNAUTHORIZED,
                            "MCP grant withdrawn before native operation admission",
                        );
                        let _ = wait.reply.send((response, wait.admission));
                        return;
                    }
                    let result = collect_native(wait.call.budget, &AtomicBool::new(false), |out|
                        (wait.finish)(bytes?, out));
                    let response = reply(Call::reply(wait.call.limits, &wait.call.id, wait.call.budget, result));
                    let _ = wait.reply.send((response, wait.admission));
                }
            }
            Inbox::Request(work) => {
                let pending = self.waiting.as_ref().map(|w| (w.session.as_str(), w.call.id.as_str()));
                let outcome = worker.dispatch(
                    work.command,
                    work.session,
                    work.principal,
                    work.negotiated,
                    pending,
                );
                let response = match outcome {
                    Dispatch::Reply(response) => response,
                    Dispatch::Cancel(session, request) => {
                        if self.waiting.as_ref().is_some_and(|w| w.session == session && w.call.id == request) {
                            self.cancel();
                        }
                        rpc_response(None)
                    }
                    Dispatch::Input(session, principal, call, input) => {
                        if self.stopping {
                            error(StatusCode::SERVICE_UNAVAILABLE, "endpoint stopping before host input")
                        } else if let Some(slot) = ReadSlot::take() {
                            self.serial = self.serial.checked_add(1).expect("host input sequence exhausted");
                            let serial = self.serial;
                            let inbox = self.inbox.clone();
                            let HostInput { path, finish } = input;
                            let started = std::thread::Builder::new().name("mcp-host-input".into()).spawn(move || {
                                let result = std::panic::catch_unwind(|| InputBudget::per_call().host_file(&path))
                                    .unwrap_or_else(|_| Err(anyhow::anyhow!("host input reader panicked")));
                                if let Some(tx) = inbox.upgrade() {
                                    let _ = tx.blocking_send(Inbox::Ready(serial, result, slot));
                                }
                            });
                            if started.is_ok() {
                                self.waiting = Some(Waiting { serial, session, principal, call, finish,
                                    reply: work.reply, admission: work.admission });
                                return;
                            }
                            error(StatusCode::SERVICE_UNAVAILABLE, "host input reader could not start")
                        } else {
                            error(StatusCode::SERVICE_UNAVAILABLE, "host input reader busy; operation was not admitted")
                        }
                    }
                };
                // Session deletion, including an explicit close after an
                // external client has abandoned the HTTP call, revokes its wait.
                if self.waiting.as_ref().is_some_and(|w| !worker.sessions.contains_key(&w.session)) {
                    self.cancel();
                }
                let _ = work.reply.send((response, work.admission));
            }
        }
    }
}
