//! Live server-to-client `notifications/tools/list_changed` pub/sub over MCP
//! Streamable HTTP `GET` SSE streams (MCP 2025-06-18).
//!
//! Opt-in per endpoint via [`super::http::Config::with_tool_list_changes`].
//! Holds no tool catalog or shadow state: each open stream carries a
//! 1-element coalescing wake channel so bursts collapse into one notification,
//! slow clients never accumulate unbounded buffers, and revocation/shutdown
//! closes streams immediately.

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::Stream;
use tokio::sync::mpsc;
use triblespace::core::id::Id;

pub const TOOLS_LIST_CHANGED_METHOD: &str = "notifications/tools/list_changed";

const SSE_TOOLS_LIST_CHANGED_FRAME: &[u8] =
    b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NotificationTarget {
    /// Node-wide session: observes tool changes across every workspace.
    Node,
    /// Hosted grant-scoped session: observes only changes for its pinned
    /// opaque scope (e.g. workspace ID), never leaking across grants/scopes.
    Scoped { grant: Id, scope: Option<Id> },
}

/// Shared notification hub for live `notifications/tools/list_changed` SSE
/// streams. Cloning shares the same hub.
#[derive(Clone, Default)]
pub struct ToolListChanges {
    inner: Arc<Mutex<Hub>>,
}

#[derive(Default)]
struct Hub {
    closing: bool,
    next_token: u64,
    streams: HashMap<String, StreamEntry>,
}

struct StreamEntry {
    target: NotificationTarget,
    tx: mpsc::Sender<()>,
    token: u64,
}

impl ToolListChanges {
    pub fn new() -> Self {
        Self::default()
    }

    fn hub(&self) -> std::sync::MutexGuard<'_, Hub> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Notify every node-wide stream and every scoped stream bound to `scope`.
    /// Scoped streams bound to any other scope (or no scope) stay silent.
    pub fn notify_scope(&self, scope: Id) {
        let hub = self.hub();
        if hub.closing {
            return;
        }
        for entry in hub.streams.values() {
            let matches = match entry.target {
                NotificationTarget::Node => true,
                NotificationTarget::Scoped {
                    scope: Some(bound), ..
                } => bound == scope,
                NotificationTarget::Scoped { scope: None, .. } => false,
            };
            if matches {
                let _ = entry.tx.try_send(());
            }
        }
    }

    /// Notify only node-wide streams (for example, after a workspace-list or
    /// node-level configuration change that does not belong to one scoped grant).
    pub fn notify_node(&self) {
        let hub = self.hub();
        if hub.closing {
            return;
        }
        for entry in hub.streams.values() {
            if matches!(entry.target, NotificationTarget::Node) {
                let _ = entry.tx.try_send(());
            }
        }
    }

    /// Close every live notification stream owned by scoped `grant`.
    pub fn revoke_scoped(&self, grant: Id) {
        let mut hub = self.hub();
        hub.streams.retain(|_, entry| {
            !matches!(entry.target, NotificationTarget::Scoped { grant: g, .. } if g == grant)
        });
    }

    /// Close any live notification stream for `session`.
    pub fn end_session(&self, session: &str) {
        self.hub().streams.remove(session);
    }

    /// Stop accepting new streams and close all open streams immediately so
    /// graceful HTTP shutdown drains without waiting on idle clients.
    pub fn shutdown(&self) {
        let mut hub = self.hub();
        hub.closing = true;
        hub.streams.clear();
    }

    /// Count of currently registered live notification streams.
    pub fn active_streams(&self) -> usize {
        self.hub().streams.len()
    }

    pub(super) fn is_streaming(&self, session: &str) -> bool {
        self.hub().streams.contains_key(session)
    }

    pub(super) fn open_stream(&self, session: String, target: NotificationTarget) -> Response {
        let (tx, rx) = mpsc::channel::<()>(1);
        let token = {
            let mut hub = self.hub();
            if hub.closing {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"error":"MCP HTTP endpoint is stopping"}"#,
                )
                    .into_response();
            }
            hub.next_token = hub.next_token.wrapping_add(1);
            let token = hub.next_token;
            // Replacing an existing entry drops the previous sender, cleanly
            // closing any superseded stream for the same session ID.
            hub.streams
                .insert(session.clone(), StreamEntry { target, tx, token });
            token
        };
        let guard = StreamGuard {
            changes: self.clone(),
            session,
            token,
        };
        let mut response = Body::from_stream(ToolsSseBody { rx, _guard: guard }).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        response
    }
}

struct StreamGuard {
    changes: ToolListChanges,
    session: String,
    token: u64,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let mut hub = self.changes.hub();
        if hub
            .streams
            .get(&self.session)
            .is_some_and(|entry| entry.token == self.token)
        {
            hub.streams.remove(&self.session);
        }
    }
}

struct ToolsSseBody {
    rx: mpsc::Receiver<()>,
    _guard: StreamGuard,
}

impl Stream for ToolsSseBody {
    type Item = std::result::Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(())) => {
                Poll::Ready(Some(Ok(Bytes::from_static(SSE_TOOLS_LIST_CHANGED_FRAME))))
            }
            Poll::Ready(None) => Poll::Ready(None),
        }
    }
}
