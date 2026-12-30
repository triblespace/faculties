//! Streamable HTTP (MCP 2025-06-18) for one launcher-owned faculty context.
//!
//! POST returns the same bounded native JSON-RPC output as stdio; accepted
//! notifications return 202. GET returns 405 (no standalone SSE stream), and
//! DELETE closes a transport session. There is no event replay or automatic
//! retry. Losing an HTTP connection does not cancel an admitted operation.
//!
//! Native adapters can be blocking and need not be Send/Sync. They execute
//! sequentially on the calling thread, outside the dedicated HTTP I/O runtime.
//! A bounded channel connects the two; admission includes body reads, queued
//! work and running work, including work whose client has disconnected.
//!
//! This is an authenticated internal hop, not another OAuth server. A hosting
//! edge (such as Playground) must authenticate the user and select that user's
//! fixed worker/pile/key before forwarding. Do not switch process environment
//! or trust a caller-supplied tenant/path. Even loopback needs authentication:
//! some jail deployments share the parent's network stack. TLS and public
//! OAuth discovery belong to the existing hosting edge.
//!
//! The one exception is [`Config::app_loopback`], used only by a machine-local
//! desktop owner. It carries no credential: any local process able to connect
//! to its loopback port, including other users' processes, may use it. It
//! refuses browser-shaped requests instead: any Origin header (including
//! `null`), any Host or absolute-form authority other than this listener's
//! own address or `localhost` at its actual port, and every non-JSON POST.
//! It installs no CORS and answers no preflight. Bearer endpoints are unchanged.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, IoSlice, Read};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::serve::Listener;
use axum::{routing::any, Router};
use rand_core::RngCore;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;

use super::{decoded, envelope, Faculty, Limits, Server, PROTOCOL_VERSION};
use triblespace::core::id::Id;
mod host_input;
use host_input::{Dispatch, Inbox, Inputs};

/// Server-side authenticator for scoped (non-node) bearer credentials.
///
/// Scoped principals are isolated from the node bearer, never enter delivery
/// negotiation/stream/confirmation shortcuts, and may only access sessions
/// bound to their own grant identity.
pub trait ScopedAuth: Send + Sync {
    fn authenticate(&self, bearer: &str) -> Option<Id>;
}

/// Classified verification failure for a scoped hosted MCP grant.
///
/// Carries only a static sanitized category label so server logs and transport
/// responses never leak bearer credentials, paths, or raw internal error text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopedGrantError {
    /// Definite denial: grant withdrawn, signing identity changed, or pinned
    /// workspace changed/removed. Fails closed, evicts all sessions bound to
    /// the grant, and returns HTTP 401.
    Denied(&'static str),
    /// Temporary verification unavailability (for example incomplete placement
    /// or a transient configuration read failure). Keeps access closed and
    /// returns HTTP 503 without evicting active sessions.
    Unavailable(&'static str),
}

impl ScopedGrantError {
    pub const fn category(self) -> &'static str {
        match self {
            Self::Denied(category) | Self::Unavailable(category) => category,
        }
    }
}

impl std::fmt::Display for ScopedGrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(category) => write!(f, "hosted MCP grant denied ({category})"),
            Self::Unavailable(category) => {
                write!(
                    f,
                    "hosted MCP verification temporarily unavailable ({category})"
                )
            }
        }
    }
}

impl std::error::Error for ScopedGrantError {}

/// Server-side faculty surface for a scoped principal.
///
/// Re-validated on the worker thread after queueing on every operation
/// (`initialize`, notifications, `tools/list`, `tools/call`, `ping`, `DELETE`,
/// and before completing a queued host-input read).
pub trait ScopedFaculty {
    /// Tool catalog advertised to scoped sessions (`tools/list` and tool lookup).
    /// Must never include node-wide configuration or workspace-selection tools.
    fn catalog(&self) -> &dyn Faculty;

    /// Verify the grant is still active and its exact underlying binding and
    /// signing identity still hold. `Denied` fails closed with HTTP 401 and
    /// evicts every session bound to the grant; `Unavailable` keeps access
    /// closed with HTTP 503 without evicting active sessions.
    fn check(&self, grant: Id) -> std::result::Result<(), ScopedGrantError>;

    /// Optional grant-scoped dynamic tools resolved live per `tools/list` and
    /// `tools/call` for this exact grant without leaking across grants.
    fn dynamic_tools(&self, grant: Id) -> Result<Vec<super::DynamicTool>> {
        let _ = grant;
        Ok(Vec::new())
    }

    /// Optional per-grant static tool filter resolved once per request
    /// (`tools/list` or `tools/call`). Returning `false` for a tool name omits
    /// it from `tools/list` and rejects `tools/call` with `-32602`.
    fn tool_filter(
        &self,
        grant: Id,
    ) -> std::result::Result<Option<Box<dyn Fn(&str) -> bool + '_>>, ScopedGrantError> {
        let _ = grant;
        Ok(None)
    }

    /// Optional opaque notification scope (for example, the pinned workspace ID)
    /// used to route `notifications/tools/list_changed` strictly to sessions
    /// bound to that scope without leaking changes across grants.
    fn notification_scope(&self, grant: Id) -> Option<Id> {
        let _ = grant;
        None
    }

    /// Optional host-input preparation for a validated scoped `tools/call`.
    fn prepare_host_input(
        &self,
        grant: Id,
        name: &str,
        arguments: super::Bytes,
    ) -> Result<Option<super::HostInput<'_>>> {
        let _ = (grant, name, arguments);
        Ok(None)
    }

    /// Optional non-blocking pre-admission wait for a validated scoped `tools/call`.
    fn prepare_pending(
        &self,
        grant: Id,
        name: &str,
        arguments: super::Bytes,
    ) -> Result<Option<super::PendingWork<'_>>> {
        let _ = (grant, name, arguments);
        Ok(None)
    }

    /// Execute a validated scoped `tools/call`.
    fn call(
        &self,
        grant: Id,
        name: &str,
        arguments: super::Bytes,
        out: &mut crate::out::Out<'_>,
    ) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Principal {
    Node,
    Scoped(Id),
}

const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";

/// Only a constant-time-comparable digest is retained; never printed or
/// included in discovery. Use an independently generated random token for
/// each worker, not a colleague's public OAuth access token or signing key.
#[derive(Clone)]
pub struct BearerToken(blake3::Hash);

impl BearerToken {
    pub fn new(token: &str) -> Result<Self> {
        if !(32..=1024).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
        {
            bail!("MCP HTTP token must contain 32..=1024 ASCII bearer-token characters");
        }
        Ok(Self(blake3::hash(token.as_bytes())))
    }

    /// Bounded read; permits one ordinary final LF/CRLF. The plaintext buffer
    /// is zeroized on every return path. File permissions are launcher-owned.
    pub fn from_file(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path).context("open MCP HTTP token file")?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(1027)
            .read_to_end(&mut bytes)
            .context("read MCP HTTP token file")?;
        let text = std::str::from_utf8(&bytes).context("MCP HTTP token file must be UTF-8")?;
        let text = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        Self::new(text)
    }

    fn accepts(&self, value: &str) -> bool {
        // blake3::Hash equality uses constant_time_eq_32, also for bad lengths.
        self.0 == blake3::hash(value.as_bytes())
    }
}

/// How a request is admitted before any MCP processing.
#[derive(Clone)]
enum Access {
    Bearer(BearerToken),
    /// See [`Config::app_loopback`]. Never a default.
    AppLoopback,
}

pub struct Config {
    pub bind: SocketAddr,
    access: Access,
    /// Exact serialized origins, e.g. https://mcp.example.com (no final slash).
    /// Absent Origin is allowed for server-to-server clients. Every present
    /// Origin must be allowed; no CORS or wildcard access is installed.
    pub allowed_origins: Vec<String>,
    pub limits: Limits,
    /// Accepted TCP streams per endpoint, including idle/pre-header clients.
    /// Full capacity stops accepting; it does not reject or cancel native work.
    pub max_connections: usize,
    pub max_sessions: usize,
    pub session_idle_timeout: Duration,
    pub max_requests: usize,
    pub body_timeout: Duration,
    /// Opt-in Orient news delivery to bound conversations
    /// ([`super::delivery`]). `None` keeps the endpoint tools-only.
    delivery: Option<super::delivery::Delivery>,
    /// Opt-in live `notifications/tools/list_changed` pub/sub over `GET` SSE
    /// streams ([`super::notifications::ToolListChanges`]). Off by default.
    tool_list_changes: Option<super::notifications::ToolListChanges>,
    /// Optional server-side authenticator for scoped (non-node) bearers.
    scoped_auth: Option<Arc<dyn ScopedAuth>>,
}

impl Config {
    pub fn new(bind: SocketAddr, token: BearerToken) -> Self {
        Self::with_access(bind, Access::Bearer(token))
    }

    /// Erlkonig's machine-local owner, with no credential (see the module
    /// documentation). `bind` must be a loopback IP; `allowed_origins` must
    /// stay empty, because this mode refuses every Origin. Binding fails
    /// otherwise, including after either field is changed.
    pub fn app_loopback(bind: SocketAddr) -> Self {
        Self::with_access(bind, Access::AppLoopback)
    }

    /// Offer Orient news delivery (wire v1) to sessions that negotiate it
    /// with a credential `delivery`'s authority resolves. Off by default.
    pub fn with_delivery(mut self, delivery: super::delivery::Delivery) -> Self {
        self.delivery = Some(delivery);
        self
    }

    /// Advertise `capabilities.tools.listChanged = true` and serve
    /// `notifications/tools/list_changed` over authenticated `GET` SSE streams.
    /// Off by default.
    pub fn with_tool_list_changes(
        mut self,
        changes: super::notifications::ToolListChanges,
    ) -> Self {
        self.tool_list_changes = Some(changes);
        self
    }

    /// Accept scoped bearer credentials resolved by `auth` into restricted
    /// server-side sessions (requires bearer authentication on the endpoint).
    pub fn with_scoped_auth(mut self, auth: Arc<dyn ScopedAuth>) -> Self {
        self.scoped_auth = Some(auth);
        self
    }

    fn with_access(bind: SocketAddr, access: Access) -> Self {
        Self {
            delivery: None,
            tool_list_changes: None,
            scoped_auth: None,
            bind,
            access,
            allowed_origins: Vec::new(),
            limits: Limits::default(),
            max_connections: 64,
            max_sessions: 64,
            session_idle_timeout: Duration::from_secs(30 * 60),
            max_requests: 16,
            body_timeout: Duration::from_secs(30),
        }
    }

    fn validate(&self) -> Result<()> {
        if self.max_connections == 0
            || self.max_connections > Semaphore::MAX_PERMITS
            || self.max_sessions == 0
            || self.max_requests == 0
            || self.max_requests > Semaphore::MAX_PERMITS
            || self.session_idle_timeout.is_zero()
            || self.body_timeout.is_zero()
        {
            bail!("MCP HTTP connection/session/admission limits and timeouts must be positive and supported");
        }
        if matches!(self.access, Access::AppLoopback)
            && (!self.bind.ip().is_loopback()
                || !self.allowed_origins.is_empty()
                || self.scoped_auth.is_some())
        {
            bail!("app loopback MCP HTTP requires a loopback IP bind, no allowed origins, and no scoped auth");
        }
        Server::with_limits(&[], self.limits)?;
        for origin in &self.allowed_origins {
            let parsed = reqwest::Url::parse(origin).context("parse allowed MCP HTTP origin")?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.origin().ascii_serialization() != *origin
            {
                bail!("MCP HTTP origins must be exact HTTP(S) origins without paths or wildcards");
            }
        }
        Ok(())
    }
}

/// Reserve before calling the underlying accept: clients waiting in the
/// kernel backlog must not become unbounded accepted process descriptors.
/// Axum can cancel this future on shutdown, releasing any reserved permit.
struct ConnectionListener<L> {
    inner: L,
    admission: Arc<Semaphore>,
    metrics: ConnectionMetrics,
}

/// One endpoint's accepted stream lifetimes, not requests, sessions, reserved
/// permits, kernel backlog, or all process sockets. Cloning only shares the
/// gauge. Reads allocate nothing and acquire no locks; they are not atomic
/// with an OS descriptor census. No addresses or descriptor numbers are kept.
#[derive(Clone)]
pub struct ConnectionMetrics(Arc<AtomicUsize>);

impl ConnectionMetrics {
    fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    pub fn accepted_streams(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    fn enter(&self) -> LiveConnection {
        // Admission bounds this by Semaphore::MAX_PERMITS, well below usize.
        self.0.fetch_add(1, Ordering::Relaxed);
        LiveConnection(self.clone())
    }
}

struct LiveConnection(ConnectionMetrics);

impl Drop for LiveConnection {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl<L: Listener> Listener for ConnectionListener<L> {
    type Io = AdmittedIo<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let admission = self
            .admission
            .clone()
            .acquire_owned()
            .await
            .expect("private connection semaphore is never closed");
        // Retain Axum's ordinary socket-error retry behavior. Cancellation at
        // either await drops the permit; successful accept moves it with I/O.
        let (io, addr) = self.inner.accept().await;
        (
            AdmittedIo {
                io,
                _live: self.metrics.enter(),
                _admission: admission,
            },
            addr,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// The stream, not a request/session/handler, owns connection admission.
/// Field order closes I/O before releasing its slot. Keepalive requests keep
/// the same permit; every connection exit path drops it with the stream.
struct AdmittedIo<T> {
    io: T,
    // Field order closes I/O, decrements the gauge, then releases admission.
    _live: LiveConnection,
    _admission: OwnedSemaphorePermit,
}

impl<T: AsyncRead + Unpin> AsyncRead for AdmittedIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for AdmittedIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// Bind separately from serving so embedders/tests can select an OS-assigned
/// port, inspect its address, and supply their own shutdown signal.
pub struct Endpoint {
    listener: TcpListener,
    config: Config,
    metrics: ConnectionMetrics,
}

impl Endpoint {
    pub fn bind(config: Config) -> Result<Self> {
        config.validate()?;
        let listener = TcpListener::bind(config.bind).context("bind MCP HTTP listener")?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            config,
            metrics: ConnectionMetrics::new(),
        })
    }

    /// Observe this exact endpoint, including after it moves into serve_until.
    /// A retained handle does not keep its listener or streams alive.
    pub fn connection_metrics(&self) -> ConnectionMetrics {
        self.metrics.clone()
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener
            .local_addr()
            .context("read MCP HTTP listening address")
    }

    pub fn serve(self, faculties: &[&dyn Faculty]) -> Result<()> {
        self.serve_until(faculties, shutdown_signal())
    }

    /// Graceful shutdown stops accepting connections and drains admitted work.
    /// Native calls are not forcibly interruptible; effects may already exist.
    /// Invoke outside a Tokio runtime, as for the blocking stdio frontend.
    pub fn serve_until(
        self,
        faculties: &[&dyn Faculty],
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        if self.config.scoped_auth.is_some() {
            bail!("MCP HTTP endpoint with scoped_auth requires serve_until_scoped");
        }
        self.serve_until_inner(faculties, None, shutdown)
    }

    pub fn serve_until_scoped(
        self,
        faculties: &[&dyn Faculty],
        scoped: &dyn ScopedFaculty,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        if self.config.scoped_auth.is_none() {
            bail!("serve_until_scoped requires Config::with_scoped_auth");
        }
        Server::with_limits(&[scoped.catalog()], self.config.limits)?;
        self.serve_until_inner(faculties, Some(scoped), shutdown)
    }

    fn serve_until_inner(
        self,
        faculties: &[&dyn Faculty],
        scoped: Option<&dyn ScopedFaculty>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        Server::with_limits(faculties, self.config.limits)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("create MCP HTTP I/O runtime")?;
        // Delivery and notification streams never end on their own; stop them
        // when shutdown begins, so graceful drain is not held open by idle clients.
        let stopping = self.config.delivery.clone();
        let joining = self.config.delivery.clone();
        let stopping_changes = self.config.tool_list_changes.clone();
        let joining_changes = self.config.tool_list_changes.clone();
        let (tx, mut rx) = mpsc::channel(self.config.max_requests);
        let inbox = tx.downgrade();
        let shutdown_inbox = inbox.clone();
        let shutdown = async move {
            shutdown.await;
            if let Some(delivery) = stopping {
                delivery.shutdown();
            }
            if let Some(changes) = stopping_changes {
                changes.shutdown();
            }
            if let Some(tx) = shutdown_inbox.upgrade() {
                let _ = tx.send(Inbox::Stopping).await;
            }
        };
        let access = match self.config.access {
            Access::Bearer(token) => RequestAccess::Bearer(token),
            Access::AppLoopback => {
                // The actual bound address, so an OS-assigned port is exact.
                let local = self
                    .listener
                    .local_addr()
                    .context("read MCP HTTP listening address")?;
                RequestAccess::AppLoopback {
                    authorities: [local.to_string(), format!("localhost:{}", local.port())],
                }
            }
        };
        let state = Arc::new(HttpState {
            access,
            origins: self.config.allowed_origins,
            body_timeout: self.config.body_timeout,
            response_bytes: self.config.limits.response_bytes,
            admission: Arc::new(Semaphore::new(self.config.max_requests)),
            tx,
            delivery: self.config.delivery.clone(),
            tool_list_changes: self.config.tool_list_changes.clone(),
            scoped_auth: self.config.scoped_auth.clone(),
        });
        let app = Router::new()
            .route("/", any(handle))
            .layer(DefaultBodyLimit::max(self.config.limits.request_bytes))
            .with_state(state);
        let mut worker = Worker {
            faculties: faculties.to_vec(),
            scoped,
            limits: self.config.limits,
            sessions: HashMap::new(),
            max_sessions: self.config.max_sessions,
            idle_timeout: self.config.session_idle_timeout,
            delivery: self.config.delivery,
            tool_list_changes: self.config.tool_list_changes,
        };
        std::thread::scope(|scope| {
            let io = scope.spawn(move || {
                runtime.block_on(async move {
                    let listener = ConnectionListener {
                        inner: tokio::net::TcpListener::from_std(self.listener)?,
                        admission: Arc::new(Semaphore::new(self.config.max_connections)),
                        metrics: self.metrics,
                    };
                    axum::serve(listener, app)
                        .with_graceful_shutdown(shutdown)
                        .await
                        .context("serve MCP HTTP")
                })
            });
            let mut inputs = Inputs::new(inbox);
            while let Some(event) = rx.blocking_recv() {
                inputs.handle(&mut worker, event);
            }
            let served = io
                .join()
                .map_err(|_| anyhow::anyhow!("MCP HTTP I/O thread panicked"))?;
            // Stream owners hold Orient stores and owner locks: the endpoint
            // has stopped only once they have, or it says that they have not.
            if let Some(changes) = joining_changes {
                changes.shutdown();
            }
            if let Some(delivery) = joining {
                delivery.shutdown();
                delivery.join(Duration::from_secs(30))?;
            }
            served
        })
    }
}

pub fn serve(faculties: &[&dyn Faculty], config: Config) -> Result<()> {
    let bearer = matches!(config.access, Access::Bearer(_));
    let endpoint = Endpoint::bind(config)?;
    if bearer {
        eprintln!("faculties MCP HTTP: http://{}/ (authenticated internal hop; public TLS/OAuth belong to the hosting edge)", endpoint.local_addr()?);
    } else {
        eprintln!(
            "faculties MCP HTTP: http://{}/ (machine-local app endpoint without a credential)",
            endpoint.local_addr()?
        );
    }
    endpoint.serve(faculties)
}

async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = interrupt => {}, _ = terminate => {} }
}

enum RequestAccess {
    Bearer(BearerToken),
    /// The listener's own `ip:port` and `localhost:port`.
    AppLoopback {
        authorities: [String; 2],
    },
}

struct HttpState {
    access: RequestAccess,
    origins: Vec<String>,
    body_timeout: Duration,
    response_bytes: usize,
    admission: Arc<Semaphore>,
    tx: mpsc::Sender<Inbox>,
    delivery: Option<super::delivery::Delivery>,
    tool_list_changes: Option<super::notifications::ToolListChanges>,
    scoped_auth: Option<Arc<dyn ScopedAuth>>,
}

enum Command {
    Post(anybytes::Bytes),
    Get,
    Delete,
}

struct Work {
    command: Command,
    session: Option<String>,
    principal: Principal,
    reply: oneshot::Sender<(Response, OwnedSemaphorePermit)>,
    admission: OwnedSemaphorePermit,
    /// For an `initialize` asking for delivery: the binding its credential
    /// resolved to on the I/O side. The worker never sees the credential.
    negotiated: Option<super::delivery::Binding>,
}

async fn handle(State(state): State<Arc<HttpState>>, request: Request) -> Response {
    let mut response = handle_request(state, request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn handle_request(state: Arc<HttpState>, request: Request) -> Response {
    let headers = request.headers();
    let principal = match &state.access {
        RequestAccess::Bearer(token) => {
            match single_header(headers, header::ORIGIN.as_str()) {
                Ok(None) => {}
                Ok(Some(origin)) if state.origins.iter().any(|allowed| allowed == origin) => {}
                _ => return error(StatusCode::FORBIDDEN, "Origin is not allowed"),
            }
            let bearer = single_header(headers, header::AUTHORIZATION.as_str())
                .ok()
                .flatten()
                .and_then(|value| value.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
                .map(|(_, value)| value.trim_start_matches(' '));
            match bearer {
                Some(value) if token.accepts(value) => Principal::Node,
                Some(value) => match state
                    .scoped_auth
                    .as_ref()
                    .and_then(|auth| auth.authenticate(value))
                {
                    Some(grant) => Principal::Scoped(grant),
                    None => {
                        let mut response = error(
                            StatusCode::UNAUTHORIZED,
                            "MCP HTTP bearer authentication required",
                        );
                        response
                            .headers_mut()
                            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                        return response;
                    }
                },
                None => {
                    let mut response = error(
                        StatusCode::UNAUTHORIZED,
                        "MCP HTTP bearer authentication required",
                    );
                    response
                        .headers_mut()
                        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                    return response;
                }
            }
        }
        RequestAccess::AppLoopback { authorities } => {
            if !local_authority(&request, authorities) {
                return error(StatusCode::FORBIDDEN, "Host is not this local endpoint");
            }
            // Browsers attach Origin to every POST and DELETE; no local
            // client of this endpoint sends one. A null or duplicate one too.
            if headers.contains_key(header::ORIGIN) {
                return error(StatusCode::FORBIDDEN, "Origin is not allowed");
            }
            Principal::Node
        }
    };
    match single_header(headers, VERSION_HEADER) {
        Ok(None) | Ok(Some(PROTOCOL_VERSION)) => {}
        _ => return error(StatusCode::BAD_REQUEST, "Unsupported MCP-Protocol-Version"),
    }
    let session = match single_header(headers, SESSION_HEADER) {
        Ok(None) => None,
        Ok(Some(value))
            if !value.is_empty()
                && value.len() <= 128
                && value.bytes().all(|b| (0x21..=0x7e).contains(&b)) =>
        {
            Some(value.to_owned())
        }
        _ => return error(StatusCode::BAD_REQUEST, "Invalid Mcp-Session-Id header"),
    };
    let method = request.method().clone();
    if method != Method::POST && method != Method::GET && method != Method::DELETE {
        return method_not_allowed();
    }
    if method == Method::POST {
        let json = single_header(headers, header::CONTENT_TYPE.as_str())
            .ok()
            .flatten()
            .and_then(|value| value.parse::<mime::Mime>().ok())
            .is_some_and(|value| value.essence_str() == "application/json");
        if !json
            || !matches!(
                single_header(headers, header::CONTENT_ENCODING.as_str()),
                Ok(None) | Ok(Some("identity"))
            )
        {
            return error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "MCP POST requires uncompressed application/json",
            );
        }
        if !accepts(headers, "application/json") || !accepts(headers, "text/event-stream") {
            return error(
                StatusCode::NOT_ACCEPTABLE,
                "MCP POST Accept must include application/json and text/event-stream",
            );
        }
    }
    // A delivery stream is long-lived and one per binding; it holds no
    // request admission. Confirmations are answered here too, never queued
    // behind a running tool call. Scoped principals never enter any delivery
    // shortcut, even if they supply a node session ID.
    if principal == Principal::Node {
        if let Some(delivery) = &state.delivery {
            if method == Method::GET && session.as_deref().is_some_and(|id| delivery.negotiated(id))
            {
                if !accepts(headers, "text/event-stream") {
                    return error(
                        StatusCode::NOT_ACCEPTABLE,
                        "GET Accept must include text/event-stream",
                    );
                }
                return delivery.open_stream(headers, session.as_deref(), state.response_bytes);
            }
        }
    }
    // Live `notifications/tools/list_changed` SSE stream for ordinary Node and
    // Scoped sessions. Validates session and scoped grant on the worker thread
    // under a transient admission permit, then releases that permit before
    // returning the long-lived streaming response.
    if method == Method::GET && state.tool_list_changes.is_some() {
        if !accepts(headers, "text/event-stream") {
            return error(
                StatusCode::NOT_ACCEPTABLE,
                "GET Accept must include text/event-stream",
            );
        }
        let Some(session_id) = session else {
            return error(StatusCode::BAD_REQUEST, "Mcp-Session-Id is required");
        };
        let admission = match state.admission.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "MCP HTTP admission limit reached; request was not dispatched",
                )
            }
        };
        let (reply, response) = oneshot::channel();
        if state
            .tx
            .try_send(Inbox::OpenNotifications {
                session: session_id,
                principal,
                reply,
            })
            .is_err()
        {
            drop(admission);
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MCP HTTP worker is unavailable; request was not dispatched",
            );
        }
        let response = match response.await {
            Ok(response) => response,
            Err(_) => error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MCP HTTP worker stopped; notification stream was not opened",
            ),
        };
        drop(admission);
        return response;
    }
    let delivery_headers = (principal == Principal::Node)
        .then(|| state.delivery.as_ref().map(|_| headers.clone()))
        .flatten();
    let admission = match state.admission.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MCP HTTP admission limit reached; request was not dispatched",
            )
        }
    };
    let mut negotiated = None;
    let command = if method == Method::POST {
        let body = match tokio::time::timeout(state.body_timeout, Bytes::from_request(request, &()))
            .await
        {
            Ok(Ok(body)) => body,
            Ok(Err(rejection)) => return rejection.into_response(),
            Err(_) => {
                return error(
                    StatusCode::REQUEST_TIMEOUT,
                    "MCP HTTP request body timed out",
                )
            }
        };
        if let (Some(delivery), Some(headers)) = (&state.delivery, &delivery_headers) {
            if session.is_some() {
                if let Some((method, id, params)) = super::delivery::request_method(&body) {
                    if method == super::delivery::CONFIRM_METHOD
                        && session.as_deref().is_some_and(|id| delivery.negotiated(id))
                    {
                        let delivery = delivery.clone();
                        let headers = headers.clone();
                        let session = session.clone();
                        let answer = tokio::task::spawn_blocking(move || {
                            delivery.confirm(&headers, session.as_deref(), &id, &params)
                        })
                        .await;
                        drop(admission);
                        return answer.unwrap_or_else(|_| {
                            error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "delivery confirmation failed; the delivery stays held",
                            )
                        });
                    }
                }
            } else if super::delivery::requests_delivery(&body) {
                negotiated = delivery.negotiable(headers);
            }
        }
        Command::Post(body.to_vec().into())
    } else if method == Method::GET {
        Command::Get
    } else {
        Command::Delete
    };
    let (reply, response) = oneshot::channel();
    if state
        .tx
        .try_send(Inbox::Request(Work {
            command,
            session,
            principal,
            reply,
            admission,
            negotiated,
        }))
        .is_err()
    {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP HTTP worker is unavailable; request was not dispatched",
        );
    }
    match response.await {
        Ok((response, admission)) => {
            let (parts, body) = response.into_parts();
            // Worker responses are bounded, resident bodies. Carry admission
            // in the Bytes owner so it lasts through slow socket writes and
            // clones of the outgoing frame, not just until this handler returns.
            let bytes = match to_bytes(body, state.response_bytes).await {
                Ok(bytes) => bytes,
                Err(_) => {
                    return error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "MCP HTTP response exceeded transport limits",
                    )
                }
            };
            let bytes = Bytes::from_owner(AdmittedBody {
                bytes,
                _admission: admission,
            });
            Response::from_parts(parts, Body::from(bytes))
        }
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP HTTP worker stopped; operation outcome may be unknown; it was not retried",
        ),
    }
}

struct AdmittedBody {
    bytes: Bytes,
    _admission: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for AdmittedBody {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Exactly one Host naming this listener, and an absolute-form target, if
/// present, naming the same authority. Hostnames compare case-insensitively.
fn local_authority(request: &Request, authorities: &[String; 2]) -> bool {
    let expected = |value: &str| authorities.iter().any(|a| a.eq_ignore_ascii_case(value));
    let Ok(Some(host)) = single_header(request.headers(), header::HOST.as_str()) else {
        return false;
    };
    if !expected(host) {
        return false;
    }
    let uri = request.uri();
    match uri.authority() {
        None => uri.scheme().is_none(),
        Some(authority) => {
            uri.scheme_str() == Some("http") && authority.as_str().eq_ignore_ascii_case(host)
        }
    }
}

fn single_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> std::result::Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(());
    }
    first
        .map(|value| value.to_str().map_err(|_| ()))
        .transpose()
}

fn accepts(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|value| value.trim().parse::<mime::Mime>().ok())
        .any(|value| {
            value.essence_str() == expected
                && value.get_param("q").is_none_or(|q| {
                    q.as_str()
                        .parse::<f32>()
                        .is_ok_and(|q| q.is_finite() && q > 0.0 && q <= 1.0)
                })
        })
}

struct Session<'a> {
    rpc: Server<'a>,
    principal: Principal,
    touched: Instant,
}

struct Worker<'a> {
    faculties: Vec<&'a dyn Faculty>,
    scoped: Option<&'a dyn ScopedFaculty>,
    limits: Limits,
    sessions: HashMap<String, Session<'a>>,
    max_sessions: usize,
    idle_timeout: Duration,
    delivery: Option<super::delivery::Delivery>,
    tool_list_changes: Option<super::notifications::ToolListChanges>,
}

impl<'a> Worker<'a> {
    fn expire(&mut self, has_pending: impl Fn(&str) -> bool) {
        let now = Instant::now();
        let delivery = self.delivery.clone();
        let changes = self.tool_list_changes.clone();
        let scoped = self.scoped;
        self.sessions.retain(|id, session| {
            // Hosted zooids receive news outside SSE (`zooid feed`) and
            // routinely sit quiet longer than `idle_timeout`; keep their
            // session alive while their run grant stays valid. Freshly
            // revoked in-flight sessions stay until `verify_session` returns
            // HTTP 401 (or `idle_timeout` elapses), though their notification
            // stream is closed immediately below when their grant fails check.
            let live_scoped = match session.principal {
                Principal::Scoped(grant) => {
                    let ok = scoped.is_some_and(|s| s.check(grant).is_ok());
                    if !ok {
                        if let Some(changes) = &changes {
                            changes.revoke_scoped(grant);
                        }
                    }
                    ok
                }
                Principal::Node => false,
            };
            let node_streaming = session.principal == Principal::Node
                && (delivery.as_ref().is_some_and(|d| d.streaming(id))
                    || changes.as_ref().is_some_and(|c| c.is_streaming(id)));
            // A node session with an active off-worker host input or pending
            // operation (such as a multi-gigabyte external import or closure
            // scan) is actively working, not idle; keep it alive until the
            // pending call completes, cancels, or the session is deleted.
            let node_pending = session.principal == Principal::Node && has_pending(id);
            let keep = now.duration_since(session.touched) < self.idle_timeout
                || node_streaming
                || node_pending
                || live_scoped;
            if !keep {
                if let Some(delivery) = &delivery {
                    delivery.end_session(id);
                }
                if let Some(changes) = &changes {
                    changes.end_session(id);
                }
            }
            keep
        });
    }

    fn evict_scoped(&mut self, grant: Id) {
        if let Some(changes) = &self.tool_list_changes {
            changes.revoke_scoped(grant);
        }
        self.sessions
            .retain(|_, session| session.principal != Principal::Scoped(grant));
    }

    fn check_scoped(
        &mut self,
        grant: Id,
        stage: &'static str,
    ) -> std::result::Result<(), Response> {
        let Some(scoped) = self.scoped else {
            eprintln!("hosted MCP grant denied (stage={stage}, category=scoped_unconfigured)");
            return Err(error(
                StatusCode::UNAUTHORIZED,
                "Hosted MCP grant is unavailable",
            ));
        };
        match scoped.check(grant) {
            Ok(()) => Ok(()),
            Err(ScopedGrantError::Denied(category)) => {
                eprintln!("hosted MCP grant denied (stage={stage}, category={category})");
                self.evict_scoped(grant);
                Err(error(
                    StatusCode::UNAUTHORIZED,
                    "Hosted MCP grant is withdrawn or its workspace binding changed",
                ))
            }
            Err(ScopedGrantError::Unavailable(category)) => {
                eprintln!(
                    "hosted MCP verification unavailable (stage={stage}, category={category})"
                );
                Err(error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Hosted MCP verification is temporarily unavailable",
                ))
            }
        }
    }

    pub(super) fn open_notifications(
        &mut self,
        session_id: &str,
        principal: Principal,
    ) -> Response {
        if self.tool_list_changes.is_none() {
            return method_not_allowed();
        }
        if let Principal::Scoped(grant) = principal {
            if let Err(response) = self.check_scoped(grant, "open_notifications") {
                return response;
            }
        }
        match self.sessions.get_mut(session_id) {
            None => {
                return error(
                    StatusCode::NOT_FOUND,
                    "MCP session is unknown or expired; initialize a new session",
                );
            }
            Some(session) if session.principal != principal => {
                return error(
                    StatusCode::FORBIDDEN,
                    "MCP session belongs to a different principal",
                );
            }
            Some(session) => {
                session.touched = Instant::now();
            }
        }
        if principal == Principal::Node
            && self
                .delivery
                .as_ref()
                .is_some_and(|delivery| delivery.negotiated(session_id))
        {
            return method_not_allowed();
        }
        let target = match principal {
            Principal::Node => super::notifications::NotificationTarget::Node,
            Principal::Scoped(grant) => super::notifications::NotificationTarget::Scoped {
                grant,
                scope: self
                    .scoped
                    .and_then(|scoped| scoped.notification_scope(grant)),
            },
        };
        let changes = self.tool_list_changes.as_ref().expect("checked above");
        changes.open_stream(session_id.to_owned(), target)
    }

    pub(super) fn verify_session(
        &mut self,
        session_id: &str,
        principal: Principal,
        stage: &'static str,
    ) -> std::result::Result<(), Response> {
        let Some(session) = self.sessions.get(session_id) else {
            return Err(error(
                StatusCode::UNAUTHORIZED,
                "MCP grant withdrawn before native operation admission",
            ));
        };
        if session.principal != principal {
            return Err(error(
                StatusCode::UNAUTHORIZED,
                "MCP grant withdrawn before native operation admission",
            ));
        }
        if let Principal::Scoped(grant) = principal {
            self.check_scoped(grant, stage)?;
        }
        Ok(())
    }

    pub(super) fn touch_session(&mut self, session_id: &str) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.touched = Instant::now();
        }
    }

    fn dispatch(
        &mut self,
        command: Command,
        session_id: Option<String>,
        principal: Principal,
        negotiated: Option<super::delivery::Binding>,
        is_pending: impl Fn(&str, &str) -> bool,
    ) -> Dispatch<'a> {
        // Recheck scoped grant and exact binding after queueing, before any
        // session lookup, tools/list, tools/call, notification, or DELETE.
        if let Principal::Scoped(grant) = principal {
            if let Err(response) = self.check_scoped(grant, "dispatch") {
                return Dispatch::Reply(response);
            }
        }
        if let Some(id) = &session_id {
            match self.sessions.get(id) {
                None => {
                    return Dispatch::Reply(error(
                        StatusCode::NOT_FOUND,
                        "MCP session is unknown or expired; initialize a new session",
                    ));
                }
                Some(session) if session.principal != principal => {
                    return Dispatch::Reply(error(
                        StatusCode::FORBIDDEN,
                        "MCP session belongs to a different principal",
                    ));
                }
                Some(_) => {}
            }
        }
        let response = match command {
            Command::Get => method_not_allowed(),
            Command::Delete => match session_id {
                Some(id) => {
                    self.sessions.remove(&id);
                    if principal == Principal::Node {
                        if let Some(delivery) = &self.delivery {
                            delivery.end_session(&id);
                        }
                    }
                    if let Some(changes) = &self.tool_list_changes {
                        changes.end_session(&id);
                    }
                    StatusCode::NO_CONTENT.into_response()
                }
                None => error(StatusCode::BAD_REQUEST, "Mcp-Session-Id is required"),
            },
            Command::Post(bytes) => {
                if let Some(id) = session_id {
                    let scoped_filter = match principal {
                        Principal::Node => None,
                        Principal::Scoped(grant) => {
                            let scoped = self.scoped.expect("checked above");
                            match scoped.tool_filter(grant) {
                                Ok(filter) => filter,
                                Err(ScopedGrantError::Denied(category)) => {
                                    eprintln!(
                                        "hosted MCP grant denied (stage=tool_filter, category={category})"
                                    );
                                    self.evict_scoped(grant);
                                    return Dispatch::Reply(error(
                                        StatusCode::UNAUTHORIZED,
                                        "Hosted MCP grant is withdrawn or its workspace binding changed",
                                    ));
                                }
                                Err(ScopedGrantError::Unavailable(category)) => {
                                    eprintln!(
                                        "hosted MCP verification unavailable (stage=tool_filter, category={category})"
                                    );
                                    return Dispatch::Reply(error(
                                        StatusCode::SERVICE_UNAVAILABLE,
                                        "Hosted MCP verification is temporarily unavailable",
                                    ));
                                }
                            }
                        }
                    };
                    let session = self.sessions.get_mut(&id).expect("validated above");
                    let response = match principal {
                        Principal::Node => session.rpc.route(bytes),
                        Principal::Scoped(grant) => {
                            let scoped = self.scoped.expect("checked above");
                            session.rpc.route_with_scope(
                                bytes,
                                Some(&|| scoped.dynamic_tools(grant)),
                                scoped_filter.as_deref(),
                            )
                        }
                    };
                    session.touched = Instant::now();
                    match response {
                        Ok(super::Routed::Reply(response)) => rpc_response(response),
                        Ok(super::Routed::Cancel(request)) => return Dispatch::Cancel(id, request),
                        Ok(super::Routed::Call(call)) => {
                            if is_pending(id.as_str(), call.id.as_str()) {
                                return Dispatch::Reply(error(
                                    StatusCode::CONFLICT,
                                    "request ID already waiting for input",
                                ));
                            }
                            match principal {
                                Principal::Node => {
                                    let faculty = session.rpc.faculties[call.faculty_index];
                                    return host_input::route(id, call, faculty);
                                }
                                Principal::Scoped(grant) => {
                                    let scoped = self.scoped.expect("checked above");
                                    return host_input::route_scoped(id, grant, call, scoped);
                                }
                            }
                        }
                        Err(_) => {
                            self.sessions.remove(&id);
                            if let Some(changes) = &self.tool_list_changes {
                                changes.end_session(&id);
                            }
                            error(
                                StatusCode::BAD_REQUEST,
                                "MCP request exceeded protocol limits; initialize a new session",
                            )
                        }
                    }
                } else {
                    self.initialize(bytes, principal, negotiated)
                }
            }
        };
        Dispatch::Reply(response)
    }

    fn initialize(
        &mut self,
        bytes: anybytes::Bytes,
        principal: Principal,
        negotiated: Option<super::delivery::Binding>,
    ) -> Response {
        let frame = match envelope(bytes.clone(), self.limits.json_depth) {
            Ok(frame) => frame,
            Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid JSON-RPC message"),
        };
        let method = frame.method.and_then(|method| decoded(method).ok());
        if matches!(
            method.as_deref(),
            Some("server/discover") | Some("notifications/roots/list_changed")
        ) {
            let mut rpc = match Server::with_limits(&[], self.limits) {
                Ok(rpc) => rpc,
                Err(_) => {
                    return error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "MCP registry is unavailable",
                    )
                }
            };
            let response = match rpc.dispatch(bytes) {
                Ok(response) => response,
                Err(_) => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "MCP request exceeded protocol limits",
                    )
                }
            };
            return rpc_response(response);
        }
        if method.as_deref() != Some("initialize") {
            return error(
                StatusCode::BAD_REQUEST,
                "Mcp-Session-Id is required after initialization",
            );
        }
        if self.sessions.len() >= self.max_sessions {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MCP session limit reached; close or expire an existing session",
            );
        }
        let enable_list_changed = self.tool_list_changes.is_some()
            && !(principal == Principal::Node && self.delivery.is_some() && negotiated.is_some());
        let mut rpc = match principal {
            Principal::Node => match Server::with_limits(&self.faculties, self.limits) {
                Ok(rpc) => rpc.with_tools_list_changed(enable_list_changed),
                Err(_) => {
                    return error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "MCP registry is unavailable",
                    )
                }
            },
            Principal::Scoped(_) => {
                let Some(scoped) = self.scoped else {
                    return error(StatusCode::UNAUTHORIZED, "Hosted MCP grant is unavailable");
                };
                match Server::with_limits(&[scoped.catalog()], self.limits) {
                    Ok(rpc) => rpc.with_tools_list_changed(enable_list_changed),
                    Err(_) => {
                        return error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "MCP registry is unavailable",
                        )
                    }
                }
            }
        };
        let response = match rpc.dispatch(bytes) {
            Ok(response) => response,
            Err(_) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "MCP initialization exceeded protocol limits",
                )
            }
        };
        let negotiated = (principal == Principal::Node)
            .then_some(negotiated)
            .flatten()
            .filter(|_| self.delivery.is_some() && rpc.state == super::State::AwaitingInitialized);
        let response = match (&negotiated, response) {
            (Some(_), Some(body)) => super::delivery::echo_capability(&body).or(Some(body)),
            (_, response) => response,
        };
        let mut response = rpc_response(response);
        // Invalid params/envelopes and notifications never reserve sessions.
        if rpc.state == super::State::AwaitingInitialized {
            let id = loop {
                let mut entropy = [0_u8; 32];
                if rand_core::OsRng.try_fill_bytes(&mut entropy).is_err() {
                    return error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not allocate MCP session identity",
                    );
                }
                let id = hex::encode(entropy);
                if !self.sessions.contains_key(&id) {
                    break id;
                }
            };
            response.headers_mut().insert(
                SESSION_HEADER,
                HeaderValue::from_str(&id).expect("hex header"),
            );
            if let (Some(delivery), Some(binding)) = (&self.delivery, negotiated) {
                delivery.bind_session(&id, binding);
            }
            self.sessions.insert(
                id,
                Session {
                    rpc,
                    principal,
                    touched: Instant::now(),
                },
            );
        }
        response
    }
}

fn rpc_response(response: Option<String>) -> Response {
    match response {
        Some(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "error": message }).to_string(),
    )
        .into_response()
}

fn method_not_allowed() -> Response {
    let mut response = error(
        StatusCode::METHOD_NOT_ALLOWED,
        "No standalone SSE stream; use POST or DELETE",
    );
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOKEN: &str = "unit-test-only-token-0123456789abcdef";

    struct CountAccepts {
        calls: Arc<AtomicUsize>,
        pending: bool,
    }

    impl Listener for CountAccepts {
        type Io = tokio::io::DuplexStream;
        type Addr = ();

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.pending {
                std::future::pending::<()>().await;
            }
            (tokio::io::duplex(64).0, ())
        }

        fn local_addr(&self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn connection_admission_precedes_accept_and_lives_until_io_drop() {
        let calls = Arc::new(AtomicUsize::new(0));
        let admission = Arc::new(Semaphore::new(2));
        let metrics = ConnectionMetrics::new();
        let mut listener = ConnectionListener {
            inner: CountAccepts {
                calls: calls.clone(),
                pending: false,
            },
            admission: admission.clone(),
            metrics: metrics.clone(),
        };
        let (first, ()) = listener.accept().await;
        let (second, ()) = listener.accept().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(admission.available_permits(), 0);
        assert_eq!(metrics.accepted_streams(), 2);
        assert_eq!(metrics.clone().accepted_streams(), 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
        // In particular, a third stream was not accepted and then parked
        // awaiting a permit: the underlying listener was never called.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(first);
        assert_eq!(metrics.accepted_streams(), 1);
        let (third, ()) = listener.accept().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(admission.available_permits(), 0);
        drop((second, third));
        assert_eq!(admission.available_permits(), 2);
        assert_eq!(metrics.accepted_streams(), 0);
    }

    #[tokio::test]
    async fn cancelling_an_accept_releases_its_reserved_connection_slot() {
        let calls = Arc::new(AtomicUsize::new(0));
        let admission = Arc::new(Semaphore::new(1));
        let metrics = ConnectionMetrics::new();
        let mut listener = ConnectionListener {
            inner: CountAccepts {
                calls: calls.clone(),
                pending: true,
            },
            admission: admission.clone(),
            metrics: metrics.clone(),
        };
        let mut accepting = Box::pin(listener.accept());
        std::future::poll_fn(|cx| {
            assert!(accepting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(admission.available_permits(), 0);
        assert_eq!(
            metrics.accepted_streams(),
            0,
            "reserved pre-accept slot is not a stream"
        );
        drop(accepting);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(admission.available_permits(), 1);
        assert_eq!(metrics.accepted_streams(), 0);
    }

    #[tokio::test]
    async fn connection_gauge_survives_endpoint_drop_and_releases_on_io_error_unwind() {
        let endpoint = Endpoint::bind(Config::new(
            "127.0.0.1:0".parse().unwrap(),
            BearerToken::new(TOKEN).unwrap(),
        ))
        .unwrap();
        let retained = endpoint.connection_metrics();
        drop(endpoint);
        assert_eq!(retained.accepted_streams(), 0);
        let metrics = ConnectionMetrics::new();
        let admission = Arc::new(Semaphore::new(1));
        let mut listener = ConnectionListener {
            inner: CountAccepts {
                calls: Arc::new(AtomicUsize::new(0)),
                pending: false,
            },
            admission: admission.clone(),
            metrics: metrics.clone(),
        };
        let (mut stream, ()) = listener.accept().await;
        // CountAccepts drops the duplex peer; writing must fail, but only
        // dropping the owned I/O (not an error/request) ends its lifetime.
        use tokio::io::AsyncWriteExt;
        assert!(stream.write_all(b"x").await.is_err());
        assert_eq!(metrics.accepted_streams(), 1);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _stream = stream;
                panic!("synthetic connection task unwind");
            }))
            .is_err()
        );
        assert_eq!(metrics.accepted_streams(), 0);
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test]
    async fn connection_io_drops_before_gauge_and_permit() {
        struct CheckDrop(ConnectionMetrics, Arc<Semaphore>);
        impl Drop for CheckDrop {
            fn drop(&mut self) {
                assert_eq!(self.0.accepted_streams(), 1);
                assert_eq!(self.1.available_permits(), 0);
            }
        }
        let metrics = ConnectionMetrics::new();
        let admission = Arc::new(Semaphore::new(1));
        let stream = AdmittedIo {
            io: CheckDrop(metrics.clone(), admission.clone()),
            _live: metrics.enter(),
            _admission: admission.clone().acquire_owned().await.unwrap(),
        };
        drop(stream);
        assert_eq!(metrics.accepted_streams(), 0);
        assert_eq!(admission.available_permits(), 1);
    }

    #[test]
    fn connection_default_is_per_endpoint_sixty_four() {
        let config = Config::new(
            "127.0.0.1:0".parse().unwrap(),
            BearerToken::new(TOKEN).unwrap(),
        );
        assert_eq!(config.max_connections, 64);
    }

    #[test]
    fn bearer_file_is_bounded_and_accepts_only_one_final_line_ending() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("http.token");
        for ending in ["", "\n", "\r\n"] {
            std::fs::write(&path, format!("{TOKEN}{ending}")).unwrap();
            let token = BearerToken::from_file(&path).unwrap();
            assert!(token.accepts(TOKEN));
            assert!(!token.accepts("different-token-0123456789abcdef"));
        }
        for invalid in [
            "short".to_owned(),
            format!("{TOKEN}\n\n"),
            format!(" {TOKEN}"),
            "x".repeat(4096),
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(BearerToken::from_file(&path).is_err());
        }
        std::fs::write(&path, [0xff; 32]).unwrap();
        assert!(BearerToken::from_file(&path).is_err());
    }

    #[test]
    fn output_admission_lives_with_every_clone_of_the_outgoing_bytes() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore.clone().try_acquire_owned().unwrap();
        let bytes = Bytes::from_owner(AdmittedBody {
            bytes: Bytes::from_static(b"native-response"),
            _admission: permit,
        });
        let outgoing = bytes.clone();
        drop(bytes);
        assert_eq!(semaphore.available_permits(), 0);
        assert_eq!(&outgoing[..], b"native-response");
        drop(outgoing);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[test]
    fn invalid_configuration_fails_before_binding() {
        let config = || {
            Config::new(
                "127.0.0.1:0".parse().unwrap(),
                BearerToken::new(TOKEN).unwrap(),
            )
        };
        for origin in [
            "*",
            "null",
            "https://example.test/",
            "https://example.test/path",
            "file:///tmp",
        ] {
            let mut candidate = config();
            candidate.allowed_origins.push(origin.into());
            assert!(Endpoint::bind(candidate).is_err());
        }
        let mut candidate = config();
        candidate.max_connections = 0;
        assert!(Endpoint::bind(candidate).is_err());
        let mut candidate = config();
        candidate.max_connections = usize::MAX;
        assert!(Endpoint::bind(candidate).is_err());
        let mut candidate = config();
        candidate.max_requests = usize::MAX;
        assert!(Endpoint::bind(candidate).is_err());
        let mut candidate = config();
        candidate.max_sessions = 0;
        assert!(Endpoint::bind(candidate).is_err());
        let mut candidate = config();
        candidate.body_timeout = Duration::ZERO;
        assert!(Endpoint::bind(candidate).is_err());
    }

    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

    /// Serve an empty registry until the returned sender is dropped.
    fn spawn(config: Config) -> (SocketAddr, oneshot::Sender<()>, std::thread::JoinHandle<()>) {
        let endpoint = Endpoint::bind(config).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            endpoint
                .serve_until(&[], async move {
                    let _ = stopped.await;
                })
                .unwrap();
        });
        (addr, stop, thread)
    }

    /// One raw HTTP/1.1 exchange; returns the status code and the lowercase head.
    /// Every socket step has a deadline, so a stalled endpoint fails the test.
    fn exchange(addr: SocketAddr, target: &str, headers: &[&str], body: &str) -> (u16, String) {
        use std::io::Write;
        let deadline = Some(Duration::from_secs(10));
        let mut stream = std::net::TcpStream::connect_timeout(&addr, deadline.unwrap()).unwrap();
        stream.set_read_timeout(deadline).unwrap();
        stream.set_write_timeout(deadline).unwrap();
        let mut head = format!("POST {target} HTTP/1.1\r\n");
        for header in headers {
            head.push_str(header);
            head.push_str("\r\n");
        }
        head.push_str(&format!(
            "Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        stream.write_all(head.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let status = response[9..12].parse().unwrap();
        let head = response
            .split("\r\n\r\n")
            .next()
            .unwrap()
            .to_ascii_lowercase();
        (status, head)
    }

    const JSON: [&str; 2] = [
        "Content-Type: application/json",
        "Accept: application/json, text/event-stream",
    ];

    #[test]
    fn app_loopback_requires_a_loopback_bind_and_no_origins() {
        assert!(Endpoint::bind(Config::app_loopback("0.0.0.0:0".parse().unwrap())).is_err());
        let mut config = Config::app_loopback("127.0.0.1:0".parse().unwrap());
        config.allowed_origins.push("https://example.test".into());
        assert!(Endpoint::bind(config).is_err());
        let mut config = Config::app_loopback("127.0.0.1:0".parse().unwrap());
        config.bind = "0.0.0.0:0".parse().unwrap();
        assert!(Endpoint::bind(config).is_err());
        assert!(Endpoint::bind(Config::app_loopback("127.0.0.1:0".parse().unwrap())).is_ok());
    }

    #[test]
    fn app_loopback_serves_local_clients_without_a_credential() {
        let (addr, stop, thread) = spawn(Config::app_loopback("127.0.0.1:0".parse().unwrap()));
        let port = addr.port();
        let good = format!("Host: {addr}");
        let named = format!("Host: LocalHost:{port}");
        for (target, host) in [
            ("/".to_owned(), good.clone()),
            ("/".to_owned(), named),
            (format!("http://{addr}/"), good.clone()),
        ] {
            let (status, head) = exchange(addr, &target, &[&host, JSON[0], JSON[1]], INIT);
            assert_eq!(status, 200, "{target} {host}");
            assert!(head.contains("mcp-session-id: "));
            assert!(!head.contains("access-control-"));
        }
        drop(stop);
        thread.join().unwrap();
    }

    #[test]
    fn app_loopback_refuses_browser_shaped_and_misdirected_requests() {
        let (addr, stop, thread) = spawn(Config::app_loopback("127.0.0.1:0".parse().unwrap()));
        let port = addr.port();
        let good = format!("Host: {addr}");
        let refused: Vec<(String, Vec<String>, u16)> = vec![
            ("/".into(), vec![good.clone(), "Origin: null".into()], 403),
            (
                "/".into(),
                vec![good.clone(), "Origin: http://example.test".into()],
                403,
            ),
            (
                "/".into(),
                vec![good.clone(), format!("Origin: http://{addr}")],
                403,
            ),
            ("/".into(), vec![], 403),
            ("/".into(), vec![good.clone(), good.clone()], 403),
            (
                "/".into(),
                vec![format!("Host: 127.0.0.1:{}", port.wrapping_add(1))],
                403,
            ),
            ("/".into(), vec!["Host: 127.0.0.1".into()], 403),
            ("/".into(), vec![format!("Host: example.test:{port}")], 403),
            ("/".into(), vec![format!("Host: localhost.:{port}")], 403),
            ("/".into(), vec![format!("Host: [::1]:{port}")], 403),
            (
                format!("http://example.test:{port}/"),
                vec![good.clone()],
                403,
            ),
            (format!("http://localhost:{port}/"), vec![good.clone()], 403),
            (
                "/".into(),
                vec![
                    good.clone(),
                    "Content-Type: text/plain".into(),
                    JSON[1].into(),
                ],
                415,
            ),
            (
                "/".into(),
                vec![good.clone(), JSON[0].into(), "Accept: */*".into()],
                406,
            ),
        ];
        for (target, mut headers, expected) in refused {
            if expected == 403 {
                headers.extend(JSON.iter().map(|h| h.to_string()));
            }
            let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
            let (status, head) = exchange(addr, &target, &headers, INIT);
            assert_eq!(status, expected, "{target} {headers:?}");
            assert!(!head.contains("mcp-session-id"), "{target} {headers:?}");
            assert!(!head.contains("access-control-"));
        }
        drop(stop);
        thread.join().unwrap();
    }

    #[test]
    fn bearer_endpoint_still_requires_its_token() {
        let mut config = Config::new(
            "127.0.0.1:0".parse().unwrap(),
            BearerToken::new(TOKEN).unwrap(),
        );
        config.allowed_origins.push("https://edge.example".into());
        let (addr, stop, thread) = spawn(config);
        let host = format!("Host: {addr}");
        let bearer = format!("Authorization: Bearer {TOKEN}");
        let (status, head) = exchange(addr, "/", &[&host, JSON[0], JSON[1]], INIT);
        assert_eq!(status, 401);
        assert!(head.contains("www-authenticate: bearer"));
        let wrong = "Authorization: Bearer wrong-token-0123456789abcdef0123456789";
        assert_eq!(
            exchange(addr, "/", &[&host, wrong, JSON[0], JSON[1]], INIT).0,
            401
        );
        let origin = "Origin: http://example.test";
        assert_eq!(
            exchange(addr, "/", &[&host, &bearer, origin, JSON[0], JSON[1]], INIT).0,
            403
        );
        assert_eq!(
            exchange(addr, "/", &[&host, &bearer, JSON[0], JSON[1]], INIT).0,
            200
        );
        let allowed = "Origin: https://edge.example";
        assert_eq!(
            exchange(
                addr,
                "/",
                &[&host, &bearer, allowed, JSON[0], JSON[1]],
                INIT
            )
            .0,
            200
        );
        assert_eq!(
            exchange(addr, "/", &[&host, allowed, JSON[0], JSON[1]], INIT).0,
            401
        );
        // Bearer endpoints keep their unrestricted Host (a hosting edge forwards).
        assert_eq!(
            exchange(
                addr,
                "/",
                &["Host: edge.example:443", &bearer, JSON[0], JSON[1]],
                INIT
            )
            .0,
            200
        );
        drop(stop);
        thread.join().unwrap();
    }

    #[test]
    fn stdio_still_rejects_embedded_carriage_returns_at_its_framing_boundary() {
        let mut output = Vec::new();
        let input = std::io::Cursor::new(b"{\r\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        assert!(super::super::serve(&[], Limits::default(), input, &mut output).is_err());
        assert!(output.is_empty());
    }

    #[test]
    fn scoped_session_isolates_tools_blocks_delivery_shortcuts_and_fails_closed_on_withdrawal() {
        use std::collections::HashMap;
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;
        use std::sync::{mpsc, Mutex};
        use triblespace::core::id::genid;

        fn raw_exchange(
            method: &str,
            addr: SocketAddr,
            headers: &[&str],
            body: &str,
        ) -> (u16, String, String) {
            let deadline = Some(Duration::from_secs(10));
            let mut stream =
                std::net::TcpStream::connect_timeout(&addr, deadline.unwrap()).unwrap();
            stream.set_read_timeout(deadline).unwrap();
            stream.set_write_timeout(deadline).unwrap();
            let mut req = format!("{method} / HTTP/1.1\r\n");
            for header in headers {
                req.push_str(header);
                req.push_str("\r\n");
            }
            if !body.is_empty() || method == "POST" {
                req.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            req.push_str(&format!("Connection: close\r\n\r\n{body}"));
            stream.write_all(req.as_bytes()).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            let status: u16 = response[9..12].parse().unwrap();
            let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
            (status, head.to_owned(), body.to_owned())
        }

        fn header_val(head: &str, name: &str) -> Option<String> {
            let want = name.to_ascii_lowercase();
            head.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                (k.trim().to_ascii_lowercase() == want).then(|| v.trim().to_owned())
            })
        }

        struct NodeTool {
            entered: Option<mpsc::Sender<()>>,
            release: Option<Mutex<mpsc::Receiver<()>>>,
        }
        impl Faculty for NodeTool {
            fn tools(&self) -> &[super::super::Tool] {
                &[
                    super::super::Tool {
                        name: "config_edit_workspace",
                        description: "node-only admin tool",
                        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                    },
                    super::super::Tool {
                        name: "node_block",
                        description: "blocks sequential worker to test queued withdrawal",
                        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                    },
                ]
            }
            fn call(
                &self,
                name: &str,
                _: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                if name == "node_block" {
                    if let Some(tx) = &self.entered {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = &self.release {
                        let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    }
                }
                out.text(format!("node:{name}"))
            }
        }

        struct ScopedCatalog;
        impl Faculty for ScopedCatalog {
            fn tools(&self) -> &[super::super::Tool] {
                &[super::super::Tool {
                    name: "scoped_ping",
                    description: "scoped-only tool",
                    input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                }]
            }
            fn call(
                &self,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("catalog must not be called directly")
            }
        }

        struct TestScopedAuth {
            grants: Mutex<HashMap<blake3::Hash, Id>>,
            active: Mutex<std::collections::HashSet<Id>>,
        }
        impl TestScopedAuth {
            fn new() -> Self {
                Self {
                    grants: Mutex::new(HashMap::new()),
                    active: Mutex::new(std::collections::HashSet::new()),
                }
            }
            fn issue(&self, token: &str) -> Id {
                let id = *genid();
                self.grants
                    .lock()
                    .unwrap()
                    .insert(blake3::hash(token.as_bytes()), id);
                self.active.lock().unwrap().insert(id);
                id
            }
            fn withdraw(&self, id: Id) {
                self.active.lock().unwrap().remove(&id);
            }
        }
        impl ScopedAuth for TestScopedAuth {
            fn authenticate(&self, bearer: &str) -> Option<Id> {
                let hash = blake3::hash(bearer.as_bytes());
                let id = *self.grants.lock().unwrap().get(&hash)?;
                self.active.lock().unwrap().contains(&id).then_some(id)
            }
        }

        struct TestScopedFaculty {
            catalog: ScopedCatalog,
            auth: Arc<TestScopedAuth>,
            calls: Arc<AtomicUsize>,
        }
        impl ScopedFaculty for TestScopedFaculty {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, grant: Id) -> std::result::Result<(), ScopedGrantError> {
                if self.auth.active.lock().unwrap().contains(&grant) {
                    Ok(())
                } else {
                    Err(ScopedGrantError::Denied("grant_withdrawn"))
                }
            }
            fn call(
                &self,
                grant: Id,
                name: &str,
                _: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                self.check(grant)?;
                self.calls.fetch_add(1, Ordering::SeqCst);
                out.text(format!("scoped:{grant:x}:{name}"))
            }
        }

        struct TestDeliveryAuth {
            binding: super::super::delivery::Binding,
            cred: String,
            opens: Arc<AtomicUsize>,
        }
        impl super::super::delivery::DeliveryAuthority for TestDeliveryAuth {
            fn resolve(
                &self,
                credential: &str,
            ) -> std::result::Result<
                super::super::delivery::Binding,
                super::super::delivery::DeliveryRefused,
            > {
                if credential == self.cred {
                    Ok(self.binding.clone())
                } else {
                    Err(super::super::delivery::DeliveryRefused::Unknown)
                }
            }
            fn open(&self, _: &super::super::delivery::Binding) -> Result<crate::orient::Orient> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                bail!("unused in shortcut gate test")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let node_token = "node-bearer-token-for-scoped-http-boundary-test";
        let hosted_a = "hosted-bearer-a-token-for-scoped-http-boundary-test";
        let hosted_b = "hosted-bearer-b-token-for-scoped-http-boundary-test";
        let deliv_cred = "delivery-cred-token-for-scoped-http-boundary-test";
        let auth = Arc::new(TestScopedAuth::new());
        let grant_a = auth.issue(hosted_a);
        let grant_b = auth.issue(hosted_b);
        let opens = Arc::new(AtomicUsize::new(0));
        let delivery = super::super::delivery::Delivery::new(
            Arc::new(TestDeliveryAuth {
                binding: super::super::delivery::Binding {
                    id: *genid(),
                    workspace: *genid(),
                    persona: *genid(),
                    run: Some(*genid()),
                    conversation: "conv-1".to_owned(),
                },
                cred: deliv_cred.to_owned(),
                opens: opens.clone(),
            }),
            dir.path().join("ledger"),
        );

        let config = Config::new(
            SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)),
            BearerToken::new(node_token).unwrap(),
        )
        .with_delivery(delivery)
        .with_scoped_auth(auth.clone());
        let endpoint = Endpoint::bind(config).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let (stop, mut stopping) = tokio::sync::watch::channel(false);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let scoped_calls = Arc::new(AtomicUsize::new(0));
        let auth_worker = auth.clone();
        let calls_worker = scoped_calls.clone();
        let worker = std::thread::spawn(move || {
            let node = NodeTool {
                entered: Some(entered_tx),
                release: Some(Mutex::new(release_rx)),
            };
            let scoped = TestScopedFaculty {
                catalog: ScopedCatalog,
                auth: auth_worker,
                calls: calls_worker,
            };
            endpoint
                .serve_until_scoped(&[&node], &scoped, async move {
                    let _ = stopping.changed().await;
                })
                .unwrap();
        });

        let host = format!("Host: {addr}");
        let node_auth = format!("Authorization: Bearer {node_token}");
        let auth_a = format!("Authorization: Bearer {hosted_a}");
        let auth_b = format!("Authorization: Bearer {hosted_b}");
        let deliv_hdr = format!(
            "{}: {deliv_cred}",
            super::super::delivery::CREDENTIAL_HEADER
        );
        let init_with_deliv = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{"experimental":{{"{}":{{}}}}}},"clientInfo":{{"name":"t","version":"1"}}}}}}"#,
            super::super::delivery::CAPABILITY
        );

        // 1. Node initializes WITH delivery capability negotiated.
        let (status, head, body) = raw_exchange(
            "POST",
            addr,
            &[&host, &node_auth, &deliv_hdr, JSON[0], JSON[1]],
            &init_with_deliv,
        );
        assert_eq!(status, 200);
        assert!(
            body.contains(super::super::delivery::CAPABILITY),
            "node negotiated delivery: {body}"
        );
        let node_session = header_val(&head, "mcp-session-id").unwrap();
        let node_sess_hdr = format!("Mcp-Session-Id: {node_session}");
        assert_eq!(
            raw_exchange(
                "POST",
                addr,
                &[&host, &node_auth, &node_sess_hdr, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .0,
            202
        );

        // Agy can send both frames before initialization. Neither creates a session.
        let discover = r#"{"jsonrpc":"2.0","id":10,"method":"server/discover","params":{}}"#;
        let pre =
            |body: &str| raw_exchange("POST", addr, &[&host, &auth_a, JSON[0], JSON[1]], body);
        let (status, head, body) = pre(discover);
        assert_eq!(status, 200);
        assert!(header_val(&head, "mcp-session-id").is_none());
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["id"], 10);
        assert_eq!(reply["error"]["code"], -32601);
        let (status, head, body) =
            pre(r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed","params":{}}"#);
        assert_eq!(status, 202);
        assert!(header_val(&head, "mcp-session-id").is_none());
        assert!(body.is_empty());
        assert_eq!(
            pre(r#"{"jsonrpc":"2.0","id":11,"method":"tools/list"}"#).0,
            400
        );

        // 2. Hosted A initializes WITH delivery capability requested -> NO delivery negotiated.
        let (status, head, body) = raw_exchange(
            "POST",
            addr,
            &[&host, &auth_a, &deliv_hdr, JSON[0], JSON[1]],
            &init_with_deliv,
        );
        assert_eq!(status, 200);
        assert!(
            !body.contains(super::super::delivery::CAPABILITY),
            "hosted principal must never negotiate delivery: {body}"
        );
        let sess_a = header_val(&head, "mcp-session-id").unwrap();
        let sess_a_hdr = format!("Mcp-Session-Id: {sess_a}");
        assert_eq!(
            raw_exchange(
                "POST",
                addr,
                &[&host, &auth_a, &sess_a_hdr, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .0,
            202
        );

        // 3. Hosted A tools/list sees ONLY scoped_ping, never config_edit_workspace.
        let (status, _, body) = raw_exchange(
            "POST",
            addr,
            &[&host, &auth_a, &sess_a_hdr, JSON[0], JSON[1]],
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        );
        assert_eq!(status, 200);
        assert!(body.contains("scoped_ping"), "{body}");
        assert!(!body.contains("config_edit_workspace"), "{body}");

        // 4. Hosted A tools/call succeeds on scoped_ping.
        let (status, _, body) = raw_exchange(
            "POST",
            addr,
            &[&host, &auth_a, &sess_a_hdr, JSON[0], JSON[1]],
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"scoped_ping","arguments":{}}}"#,
        );
        assert_eq!(status, 200);
        assert!(
            body.contains(&format!("scoped:{grant_a:x}:scoped_ping")),
            "{body}"
        );
        assert_eq!(scoped_calls.load(Ordering::SeqCst), 1);

        // 5. Hosted A CANNOT enter delivery GET stream or confirm shortcut even with node_session + delivery cred!
        let (status, _, _) = raw_exchange(
            "GET",
            addr,
            &[
                &host,
                &auth_a,
                &deliv_hdr,
                &node_sess_hdr,
                "Accept: text/event-stream",
            ],
            "",
        );
        assert_eq!(
            status, 403,
            "hosted GET with node delivery session must be refused"
        );
        let confirm_body = format!(
            r#"{{"jsonrpc":"2.0","id":4,"method":"{}","params":{{"delivery":"{:x}"}}}}"#,
            super::super::delivery::CONFIRM_METHOD,
            *genid()
        );
        let (status, _, _) = raw_exchange(
            "POST",
            addr,
            &[&host, &auth_a, &deliv_hdr, &node_sess_hdr, JSON[0], JSON[1]],
            &confirm_body,
        );
        assert_eq!(
            status, 403,
            "hosted delivery confirm with node session must be refused"
        );
        assert_eq!(opens.load(Ordering::SeqCst), 0);

        // 6. Cross-principal pairing refused on POST (list/notification) and DELETE.
        for body in [
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/list","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ] {
            assert_eq!(
                raw_exchange(
                    "POST",
                    addr,
                    &[&host, &auth_a, &node_sess_hdr, JSON[0], JSON[1]],
                    body
                )
                .0,
                403
            );
            assert_eq!(
                raw_exchange(
                    "POST",
                    addr,
                    &[&host, &node_auth, &sess_a_hdr, JSON[0], JSON[1]],
                    body
                )
                .0,
                403
            );
            assert_eq!(
                raw_exchange(
                    "POST",
                    addr,
                    &[&host, &auth_b, &sess_a_hdr, JSON[0], JSON[1]],
                    body
                )
                .0,
                403
            );
        }
        assert_eq!(
            raw_exchange("DELETE", addr, &[&host, &auth_b, &sess_a_hdr], "").0,
            403
        );
        assert_eq!(
            raw_exchange("DELETE", addr, &[&host, &auth_a, &node_sess_hdr], "").0,
            403
        );

        // 7. Withdrawal WHILE QUEUED: block worker with node_block, queue hosted_a call,
        //    withdraw grant_a while queued, release node_block -> queued call fails closed (401)!
        let host_c = host.clone();
        let node_auth_c = node_auth.clone();
        let node_sess_c = node_sess_hdr.clone();
        let blocker = std::thread::spawn(move || {
            raw_exchange(
                "POST",
                addr,
                &[&host_c, &node_auth_c, &node_sess_c, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"node_block","arguments":{}}}"#,
            )
            .0
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let host_q = host.clone();
        let auth_a_q = auth_a.clone();
        let sess_a_q = sess_a_hdr.clone();
        let queued = std::thread::spawn(move || {
            raw_exchange(
                "POST",
                addr,
                &[&host_q, &auth_a_q, &sess_a_q, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"scoped_ping","arguments":{}}}"#,
            )
            .0
        });
        std::thread::sleep(Duration::from_millis(80));
        auth.withdraw(grant_a);
        release_tx.send(()).unwrap();
        assert_eq!(blocker.join().unwrap(), 200);
        assert_eq!(
            queued.join().unwrap(),
            401,
            "withdrawal while queued must fail closed"
        );
        assert_eq!(
            scoped_calls.load(Ordering::SeqCst),
            1,
            "withdrawn queued call must never invoke ScopedFaculty::call"
        );

        assert_eq!(pre(discover).0, 401);

        // 8. After withdrawal: tools/list, tools/call, DELETE, and re-initialize all fail closed (401).
        assert_eq!(
            raw_exchange(
                "POST",
                addr,
                &[&host, &auth_a, &sess_a_hdr, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","id":8,"method":"tools/list","params":{}}"#,
            )
            .0,
            401
        );
        assert_eq!(
            raw_exchange("POST", addr, &[&host, &auth_a, JSON[0], JSON[1]], INIT).0,
            401
        );
        // Grant B remains unaffected by Grant A's withdrawal!
        let (status, head_b, _) =
            raw_exchange("POST", addr, &[&host, &auth_b, JSON[0], JSON[1]], INIT);
        assert_eq!(status, 200);
        let sess_b = header_val(&head_b, "mcp-session-id").unwrap();
        let sess_b_hdr = format!("Mcp-Session-Id: {sess_b}");
        assert_eq!(
            raw_exchange(
                "POST",
                addr,
                &[&host, &auth_b, &sess_b_hdr, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .0,
            202
        );
        let (status, _, body) = raw_exchange(
            "POST",
            addr,
            &[&host, &auth_b, &sess_b_hdr, JSON[0], JSON[1]],
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"scoped_ping","arguments":{}}}"#,
        );
        assert_eq!(status, 200);
        assert!(
            body.contains(&format!("scoped:{grant_b:x}:scoped_ping")),
            "{body}"
        );

        drop(stop);
        worker.join().unwrap();
    }

    #[test]
    fn scoped_host_input_withdrawal_while_reading_fails_closed_before_finish() {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;
        use std::sync::Mutex;
        use triblespace::core::id::genid;

        struct ScopedFileCatalog;
        impl Faculty for ScopedFileCatalog {
            fn tools(&self) -> &[super::super::Tool] {
                &[super::super::Tool {
                    name: "read_file_tool",
                    description: "test host input tool",
                    input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                }]
            }
            fn call(
                &self,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("unused")
            }
        }

        struct ToggleAuth {
            grant: Id,
            hash: blake3::Hash,
            active: Mutex<bool>,
        }
        impl ScopedAuth for ToggleAuth {
            fn authenticate(&self, bearer: &str) -> Option<Id> {
                (*self.active.lock().unwrap() && blake3::hash(bearer.as_bytes()) == self.hash)
                    .then_some(self.grant)
            }
        }

        struct HostInputScoped {
            catalog: ScopedFileCatalog,
            auth: Arc<ToggleAuth>,
            path: std::path::PathBuf,
            finished: Arc<AtomicUsize>,
        }
        impl ScopedFaculty for HostInputScoped {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, grant: Id) -> std::result::Result<(), ScopedGrantError> {
                if grant == self.auth.grant && *self.auth.active.lock().unwrap() {
                    Ok(())
                } else {
                    Err(ScopedGrantError::Denied("grant_withdrawn"))
                }
            }
            fn prepare_host_input(
                &self,
                grant: Id,
                _: &str,
                _: super::super::Bytes,
            ) -> Result<Option<super::super::HostInput<'_>>> {
                self.check(grant)?;
                // Withdraw the grant right after prepare_host_input hands off to the reader thread!
                *self.auth.active.lock().unwrap() = false;
                let finished = self.finished.clone();
                Ok(Some(super::super::HostInput {
                    path: self.path.to_string_lossy().into_owned(),
                    finish: Box::new(move |_bytes, out| {
                        finished.fetch_add(1, Ordering::SeqCst);
                        out.text("must-not-run")
                    }),
                }))
            }
            fn call(
                &self,
                _: Id,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("must take host input path")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input.txt");
        std::fs::write(&file, b"hello host input").unwrap();
        let node_token = "node-token-for-scoped-host-input-withdrawal-test";
        let hosted_token = "hosted-token-for-scoped-host-input-withdrawal-test";
        let auth = Arc::new(ToggleAuth {
            grant: *genid(),
            hash: blake3::hash(hosted_token.as_bytes()),
            active: Mutex::new(true),
        });
        let finished = Arc::new(AtomicUsize::new(0));
        let endpoint = Endpoint::bind(
            Config::new(
                SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)),
                BearerToken::new(node_token).unwrap(),
            )
            .with_scoped_auth(auth.clone()),
        )
        .unwrap();
        let addr = endpoint.local_addr().unwrap();
        let (stop, mut stopping) = tokio::sync::watch::channel(false);
        let auth_w = auth.clone();
        let fin_w = finished.clone();
        let file_w = file.clone();
        let worker = std::thread::spawn(move || {
            let scoped = HostInputScoped {
                catalog: ScopedFileCatalog,
                auth: auth_w,
                path: file_w,
                finished: fin_w,
            };
            endpoint
                .serve_until_scoped(&[], &scoped, async move {
                    let _ = stopping.changed().await;
                })
                .unwrap();
        });

        let req = |headers: &[&str], body: &str| -> (u16, String) {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut head = String::from("POST / HTTP/1.1\r\n");
            for h in headers {
                head.push_str(h);
                head.push_str("\r\n");
            }
            head.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            stream.write_all(head.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            let status: u16 = resp[9..12].parse().unwrap();
            (status, resp)
        };

        let host = format!("Host: {addr}");
        let bearer = format!("Authorization: Bearer {hosted_token}");
        let (status, resp) = req(&[&host, &bearer, JSON[0], JSON[1]], INIT);
        assert_eq!(status, 200);
        let sess = resp
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_owned())
            })
            .unwrap();
        let sess_hdr = format!("Mcp-Session-Id: {sess}");
        assert_eq!(
            req(
                &[&host, &bearer, &sess_hdr, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .0,
            202
        );
        let (status, _) = req(
            &[&host, &bearer, &sess_hdr, JSON[0], JSON[1]],
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_file_tool","arguments":{}}}"#,
        );
        assert_eq!(
            status, 401,
            "withdrawal during host-input wait must fail closed"
        );
        assert_eq!(
            finished.load(Ordering::SeqCst),
            0,
            "finish closure must never run"
        );

        drop(stop);
        worker.join().unwrap();
    }

    #[test]
    fn scoped_pending_work_does_not_block_node_review_and_completes_on_release() {
        let grant_id = *triblespace::core::id::genid();
        let node_token = "node-secret-token-0123456789abcdef0123456789abcdef";
        let hosted_token = "hosted-secret-token-fedcba9876543210fedcba9876543210";

        struct StaticScopedAuth {
            token: String,
            grant: Id,
        }
        impl ScopedAuth for StaticScopedAuth {
            fn authenticate(&self, bearer: &str) -> Option<Id> {
                (bearer == self.token).then_some(self.grant)
            }
        }

        struct PendingReviewState {
            paused_started: std::sync::mpsc::SyncSender<()>,
            release_tx: std::sync::Mutex<Option<std::sync::mpsc::SyncSender<Result<()>>>>,
            release_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<Result<()>>>>,
            executed: AtomicUsize,
        }

        struct ReviewNodeFaculty {
            state: Arc<PendingReviewState>,
        }
        impl Faculty for ReviewNodeFaculty {
            fn tools(&self) -> &[super::super::Tool] {
                &[super::super::Tool {
                    name: "review_release",
                    description: "release paused scoped tool",
                    input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                }]
            }
            fn call(
                &self,
                name: &str,
                _: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                assert_eq!(name, "review_release");
                let tx = self
                    .state
                    .release_tx
                    .lock()
                    .unwrap()
                    .take()
                    .expect("release sender present");
                tx.send(Ok(())).unwrap();
                out.text("released")
            }
        }

        struct ScopedActionCatalog;
        impl Faculty for ScopedActionCatalog {
            fn tools(&self) -> &[super::super::Tool] {
                &[super::super::Tool {
                    name: "effectful_op",
                    description: "effectful tool gated by pending review",
                    input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                }]
            }
            fn call(
                &self,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("unused")
            }
        }

        struct GatedScoped {
            catalog: ScopedActionCatalog,
            state: Arc<PendingReviewState>,
        }
        impl ScopedFaculty for GatedScoped {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, _grant: Id) -> std::result::Result<(), ScopedGrantError> {
                Ok(())
            }
            fn prepare_pending(
                &self,
                _grant: Id,
                name: &str,
                _arguments: super::super::Bytes,
            ) -> Result<Option<super::super::PendingWork<'_>>> {
                if name != "effectful_op" {
                    return Ok(None);
                }
                let rx = self
                    .state
                    .release_rx
                    .lock()
                    .unwrap()
                    .take()
                    .expect("release receiver present");
                let started = self.state.paused_started.clone();
                let state = self.state.clone();
                Ok(Some(super::super::PendingWork {
                    wait: Box::new(move |_cancelled| {
                        let _ = started.send(());
                        rx.recv_timeout(Duration::from_secs(5))
                            .map_err(|_| anyhow::anyhow!("timed out awaiting review_release"))?
                    }),
                    finish: Box::new(move |out| {
                        state.executed.fetch_add(1, Ordering::SeqCst);
                        out.text("effectful_committed")
                    }),
                }))
            }
            fn call(
                &self,
                _grant: Id,
                _name: &str,
                _arguments: super::super::Bytes,
                _out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("must pause via prepare_pending")
            }
        }

        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let shared_state = Arc::new(PendingReviewState {
            paused_started: started_tx,
            release_tx: std::sync::Mutex::new(Some(release_tx)),
            release_rx: std::sync::Mutex::new(Some(release_rx)),
            executed: AtomicUsize::new(0),
        });

        let auth = Arc::new(StaticScopedAuth {
            token: hosted_token.to_owned(),
            grant: grant_id,
        });
        let config = Config::new(
            SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)),
            BearerToken::new(node_token).unwrap(),
        )
        .with_scoped_auth(auth);
        let endpoint = Endpoint::bind(config).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let (stop, mut stopping) = tokio::sync::watch::channel(false);
        let state_w = shared_state.clone();
        let worker = std::thread::spawn(move || {
            let node_review = ReviewNodeFaculty {
                state: state_w.clone(),
            };
            let scoped = GatedScoped {
                catalog: ScopedActionCatalog,
                state: state_w,
            };
            endpoint
                .serve_until_scoped(&[&node_review], &scoped, async move {
                    let _ = stopping.changed().await;
                })
                .unwrap();
        });

        let req = move |headers: &[&str], body: &str| -> (u16, String) {
            use std::io::Write as _;
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut head = String::from("POST / HTTP/1.1\r\n");
            for h in headers {
                head.push_str(h);
                head.push_str("\r\n");
            }
            head.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            stream.write_all(head.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            let status: u16 = resp[9..12].parse().unwrap();
            (status, resp)
        };

        let host = format!("Host: {addr}");
        let hosted_bearer = format!("Authorization: Bearer {hosted_token}");
        let node_bearer = format!("Authorization: Bearer {node_token}");

        // Initialize hosted session and start the gated effectful call on another thread.
        let (status, resp) = req(&[&host, &hosted_bearer, JSON[0], JSON[1]], INIT);
        assert_eq!(status, 200);
        let hosted_sess = resp
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_owned())
            })
            .unwrap();
        let hosted_sess_hdr = format!("Mcp-Session-Id: {hosted_sess}");
        assert_eq!(
            req(
                &[&host, &hosted_bearer, &hosted_sess_hdr, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .0,
            202
        );

        let host_c = host.clone();
        let hosted_bearer_c = hosted_bearer.clone();
        let hosted_sess_hdr_c = hosted_sess_hdr.clone();
        let caller = std::thread::spawn(move || {
            req(
                &[
                    &host_c,
                    &hosted_bearer_c,
                    &hosted_sess_hdr_c,
                    JSON[0],
                    JSON[1],
                ],
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"effectful_op","arguments":{}}}"#,
            )
        });

        // Wait until the scoped call is genuinely paused off-worker.
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("scoped call entered pending wait");
        assert_eq!(
            shared_state.executed.load(Ordering::SeqCst),
            0,
            "finish must not run while paused"
        );

        // Node principal calls review_release on the SAME HTTP endpoint while
        // the scoped call is paused — proving the worker thread is unblocked!
        let (status, resp) = req(&[&host, &node_bearer, JSON[0], JSON[1]], INIT);
        assert_eq!(status, 200);
        let node_sess = resp
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_owned())
            })
            .unwrap();
        let node_sess_hdr = format!("Mcp-Session-Id: {node_sess}");
        assert_eq!(
            req(
                &[&host, &node_bearer, &node_sess_hdr, JSON[0], JSON[1]],
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .0,
            202
        );
        let (rev_status, rev_body) = req(
            &[&host, &node_bearer, &node_sess_hdr, JSON[0], JSON[1]],
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"review_release","arguments":{}}}"#,
        );
        assert_eq!(rev_status, 200);
        assert!(
            rev_body.contains("released"),
            "unexpected review response: {rev_body}"
        );

        let (call_status, call_body) = caller.join().unwrap();
        assert_eq!(call_status, 200);
        assert!(
            call_body.contains("effectful_committed"),
            "unexpected released call response: {call_body}"
        );
        assert_eq!(shared_state.executed.load(Ordering::SeqCst), 1);

        drop(stop);
        worker.join().unwrap();
    }

    #[test]
    fn scoped_session_survives_idle_timeout_while_grant_is_live_and_evicts_on_revoke() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use triblespace::core::id::genid;

        struct EmptyCatalog;
        impl Faculty for EmptyCatalog {
            fn tools(&self) -> &[super::super::Tool] {
                &[]
            }
            fn call(
                &self,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("unused")
            }
        }
        struct ToggleScoped {
            catalog: EmptyCatalog,
            live: Arc<AtomicBool>,
        }
        impl ScopedFaculty for ToggleScoped {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, _: Id) -> std::result::Result<(), ScopedGrantError> {
                if self.live.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(ScopedGrantError::Denied("grant_withdrawn"))
                }
            }
            fn call(
                &self,
                _: Id,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("unused")
            }
        }

        let live = Arc::new(AtomicBool::new(true));
        let scoped_faculty = ToggleScoped {
            catalog: EmptyCatalog,
            live: live.clone(),
        };
        let grant = genid().id;
        let stale = Instant::now() - Duration::from_secs(3600);
        let mut worker = Worker {
            faculties: Vec::new(),
            scoped: Some(&scoped_faculty),
            limits: Limits::default(),
            sessions: HashMap::from([
                (
                    "scoped-sess".to_owned(),
                    Session {
                        rpc: Server::new(&[]).unwrap(),
                        principal: Principal::Scoped(grant),
                        touched: stale,
                    },
                ),
                (
                    "node-sess".to_owned(),
                    Session {
                        rpc: Server::new(&[]).unwrap(),
                        principal: Principal::Node,
                        touched: stale,
                    },
                ),
            ]),
            max_sessions: 16,
            idle_timeout: Duration::from_secs(30 * 60),
            delivery: None,
            tool_list_changes: None,
        };

        // Past idle_timeout: Node session expires, live Scoped session stays.
        worker.expire(|_| false);
        assert!(!worker.sessions.contains_key("node-sess"));
        assert!(worker.sessions.contains_key("scoped-sess"));

        // Once the hosted run grant ends, expire() evicts the Scoped session immediately.
        live.store(false, Ordering::SeqCst);
        worker.expire(|_| false);
        assert!(!worker.sessions.contains_key("scoped-sess"));
    }

    #[test]
    fn pending_node_session_survives_idle_timeout_while_work_runs_and_still_cancels_on_delete() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;

        struct ParkState {
            started: std::sync::mpsc::SyncSender<()>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            cancelled_seen: Arc<AtomicBool>,
        }
        struct ParkFaculty {
            state: Arc<ParkState>,
        }
        impl Faculty for ParkFaculty {
            fn tools(&self) -> &[super::super::Tool] {
                &[
                    super::super::Tool {
                        name: "slow_scan",
                        description: "offloaded scan",
                        input_schema: r#"{"type":"object","properties":{}}"#,
                    },
                    super::super::Tool {
                        name: "quick_ping",
                        description: "fast call",
                        input_schema: r#"{"type":"object","properties":{}}"#,
                    },
                ]
            }
            fn prepare_pending(
                &self,
                name: &str,
                _arguments: super::super::Bytes,
            ) -> Result<Option<super::super::PendingWork<'_>>> {
                if name != "slow_scan" {
                    return Ok(None);
                }
                let rx = self
                    .state
                    .release
                    .lock()
                    .unwrap()
                    .take()
                    .expect("release receiver");
                let started = self.state.started.clone();
                let cancelled_seen = self.state.cancelled_seen.clone();
                Ok(Some(super::super::PendingWork {
                    wait: Box::new(move |cancelled| {
                        let _ = started.send(());
                        loop {
                            if cancelled.load(Ordering::Acquire) {
                                cancelled_seen.store(true, Ordering::Release);
                                bail!("cancelled");
                            }
                            match rx.recv_timeout(Duration::from_millis(10)) {
                                Ok(()) => return Ok(()),
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                    bail!("disconnected")
                                }
                            }
                        }
                    }),
                    finish: Box::new(move |out| out.text("scan_complete")),
                }))
            }
            fn call(
                &self,
                name: &str,
                _arguments: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                match name {
                    "quick_ping" => out.text("pong"),
                    _ => bail!("unexpected direct call {name}"),
                }
            }
        }

        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let cancelled_seen = Arc::new(AtomicBool::new(false));
        let state = Arc::new(ParkState {
            started: started_tx,
            release: Mutex::new(Some(release_rx)),
            cancelled_seen: cancelled_seen.clone(),
        });

        let token = "test-pending-idle-token-not-secret";
        let mut config = Config::new(
            SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)),
            BearerToken::new(token).unwrap(),
        );
        config.session_idle_timeout = Duration::from_millis(80);
        let endpoint = Endpoint::bind(config).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let (stop, mut stopping) = tokio::sync::watch::channel(false);
        let state_w = state.clone();
        let worker = std::thread::spawn(move || {
            let faculty = ParkFaculty { state: state_w };
            endpoint
                .serve_until(&[&faculty], async move {
                    let _ = stopping.changed().await;
                })
                .unwrap();
        });

        let raw_req = move |method: &str,
                            session: Option<&str>,
                            body: &str|
              -> (u16, Option<String>, String) {
            use std::io::{Read as _, Write as _};
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut head = format!(
                "{method} / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept: application/json, text/event-stream\r\n"
            );
            if let Some(s) = session {
                head.push_str(&format!(
                    "Mcp-Session-Id: {s}\r\nMCP-Protocol-Version: 2025-06-18\r\n"
                ));
            }
            if !body.is_empty() {
                head.push_str("Content-Type: application/json\r\n");
                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            head.push_str("Connection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).unwrap();
            if !body.is_empty() {
                stream.write_all(body.as_bytes()).unwrap();
            }
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            let status = resp
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse::<u16>().ok())
                .unwrap_or(0);
            let sid = resp.split("\r\n\r\n").next().and_then(|h| {
                h.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("mcp-session-id")
                        .then(|| v.trim().to_owned())
                })
            });
            (status, sid, resp)
        };

        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        let initialized = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

        // Open two node sessions: s_scan (runs slow_scan) and s_idle (sits idle).
        let (st, Some(s_scan), _) = raw_req("POST", None, init) else {
            panic!("init s_scan failed");
        };
        assert_eq!(st, 200);
        assert_eq!(raw_req("POST", Some(&s_scan), initialized).0, 202);

        let (st, Some(s_idle), _) = raw_req("POST", None, init) else {
            panic!("init s_idle failed");
        };
        assert_eq!(st, 200);
        assert_eq!(raw_req("POST", Some(&s_idle), initialized).0, 202);

        // Start slow_scan on s_scan in background.
        let s_scan_bg = s_scan.clone();
        let bg = std::thread::spawn(move || {
            raw_req(
                "POST",
                Some(&s_scan_bg),
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"slow_scan","arguments":{}}}"#,
            )
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("slow_scan entered wait");

        // Wait past session_idle_timeout (80ms) and trigger worker.expire() via a fresh session.
        std::thread::sleep(Duration::from_millis(140));
        let (st, Some(s_probe), _) = raw_req("POST", None, init) else {
            panic!("init s_probe failed");
        };
        assert_eq!(st, 200);
        assert_eq!(raw_req("POST", Some(&s_probe), initialized).0, 202);
        let (ping_st, _, ping_resp) = raw_req(
            "POST",
            Some(&s_probe),
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"quick_ping","arguments":{}}}"#,
        );
        assert_eq!(ping_st, 200);
        assert!(ping_resp.contains("pong"), "{ping_resp}");

        // The truly idle session must have been evicted, while s_scan survives and completes.
        let (idle_st, _, _) = raw_req(
            "POST",
            Some(&s_idle),
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"quick_ping","arguments":{}}}"#,
        );
        assert_eq!(
            idle_st, 404,
            "idle session without pending work must expire"
        );

        release_tx.send(()).unwrap();
        let (scan_st, _, scan_resp) = bg.join().unwrap();
        assert_eq!(
            scan_st, 200,
            "pending node session must survive idle_timeout: {scan_resp}"
        );
        assert!(scan_resp.contains("scan_complete"), "{scan_resp}");
        assert!(!cancelled_seen.load(Ordering::Acquire));

        // Explicit DELETE on a parked session must still cancel it immediately.
        let (release_tx2, release_rx2) = std::sync::mpsc::channel();
        *state.release.lock().unwrap() = Some(release_rx2);
        let s_scan_bg2 = s_scan.clone();
        let bg2 = std::thread::spawn(move || {
            raw_req(
                "POST",
                Some(&s_scan_bg2),
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"slow_scan","arguments":{}}}"#,
            )
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("second slow_scan entered wait");
        let (del_st, _, _) = raw_req("DELETE", Some(&s_scan), "");
        assert_eq!(del_st, 204);
        let (cancel_st, _, cancel_resp) = bg2.join().unwrap();
        assert_eq!(cancel_st, 200);
        assert!(cancel_resp.contains("-32800"), "{cancel_resp}");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cancelled_seen.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(cancelled_seen.load(Ordering::Acquire));
        drop(release_tx2);

        let _ = stop.send(true);
        worker.join().unwrap();
    }

    #[test]
    fn scoped_dynamic_tools_are_isolated_per_grant_and_update_live() {
        use std::sync::Mutex;
        use triblespace::core::id::genid;
        struct BaseCatalog;
        impl Faculty for BaseCatalog {
            fn tools(&self) -> &[super::super::Tool] {
                &[super::super::Tool {
                    name: "base_ping",
                    description: "static base tool",
                    input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                }]
            }
            fn call(
                &self,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("unused")
            }
        }
        struct PerGrantScoped {
            catalog: BaseCatalog,
            grant_a: Id,
            tools_a: Mutex<Vec<super::super::DynamicTool>>,
        }
        impl ScopedFaculty for PerGrantScoped {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, _grant: Id) -> std::result::Result<(), ScopedGrantError> {
                Ok(())
            }
            fn dynamic_tools(&self, grant: Id) -> Result<Vec<super::super::DynamicTool>> {
                if grant == self.grant_a {
                    Ok(self.tools_a.lock().unwrap().clone())
                } else {
                    Ok(Vec::new())
                }
            }
            fn call(
                &self,
                grant: Id,
                name: &str,
                _arguments: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                out.text(format!("{grant:X}:{name}"))
            }
        }

        let grant_a = genid().id;
        let grant_b = genid().id;
        let scoped = PerGrantScoped {
            catalog: BaseCatalog,
            grant_a,
            tools_a: Mutex::new(vec![super::super::DynamicTool {
                name: "kiln_only_a".to_owned(),
                description: "grant A custom tool".to_owned(),
                input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#
                    .to_owned(),
            }]),
        };
        let mut rpc_a = Server::new(&[scoped.catalog()]).unwrap();
        let mut rpc_b = Server::new(&[scoped.catalog()]).unwrap();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        let ready = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        for rpc in [&mut rpc_a, &mut rpc_b] {
            rpc.dispatch(super::super::Bytes::from(init.as_bytes().to_vec()))
                .unwrap();
            rpc.dispatch(super::super::Bytes::from(ready.as_bytes().to_vec()))
                .unwrap();
        }
        let list_req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let call_req = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"kiln_only_a","arguments":{}}}"#;

        // Grant A sees kiln_only_a in tools/list and routes tools/call; Grant B sees neither.
        let list_a = match rpc_a
            .route_with_dynamic(
                super::super::Bytes::from(list_req.as_bytes().to_vec()),
                Some(&|| scoped.dynamic_tools(grant_a)),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => reply,
            _ => panic!("unexpected non-reply for list_a"),
        };
        assert!(list_a.contains("kiln_only_a"), "{list_a}");
        let list_b = match rpc_b
            .route_with_dynamic(
                super::super::Bytes::from(list_req.as_bytes().to_vec()),
                Some(&|| scoped.dynamic_tools(grant_b)),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => reply,
            _ => panic!("unexpected non-reply for list_b"),
        };
        assert!(!list_b.contains("kiln_only_a"), "{list_b}");

        match rpc_a
            .route_with_dynamic(
                super::super::Bytes::from(call_req.as_bytes().to_vec()),
                Some(&|| scoped.dynamic_tools(grant_a)),
            )
            .unwrap()
        {
            super::super::Routed::Call(call) => assert_eq!(call.name, "kiln_only_a"),
            _ => panic!("expected Call for grant A"),
        }
        match rpc_b
            .route_with_dynamic(
                super::super::Bytes::from(call_req.as_bytes().to_vec()),
                Some(&|| scoped.dynamic_tools(grant_b)),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => {
                assert!(
                    reply.contains("-32602") && reply.contains("Unknown tool"),
                    "{reply}"
                );
            }
            _ => panic!("expected Unknown tool reply for grant B"),
        }

        // Withdraw live on Grant A -> disappears from tools/list and refuses tools/call.
        scoped.tools_a.lock().unwrap().clear();
        let list_a2 = match rpc_a
            .route_with_dynamic(
                super::super::Bytes::from(list_req.as_bytes().to_vec()),
                Some(&|| scoped.dynamic_tools(grant_a)),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => reply,
            _ => panic!("unexpected non-reply for list_a2"),
        };
        assert!(!list_a2.contains("kiln_only_a"), "{list_a2}");
        match rpc_a
            .route_with_dynamic(
                super::super::Bytes::from(call_req.as_bytes().to_vec()),
                Some(&|| scoped.dynamic_tools(grant_a)),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => {
                assert!(
                    reply.contains("-32602") && reply.contains("Unknown tool"),
                    "{reply}"
                );
            }
            _ => panic!("expected Unknown tool reply after withdrawal"),
        }
    }

    #[test]
    fn tool_list_changes_coalesce_until_the_stream_is_polled() {
        use super::super::notifications::{NotificationTarget, ToolListChanges};
        use futures_util::{FutureExt, StreamExt};
        use triblespace::core::id::genid;

        let changes = ToolListChanges::new();
        let scope = genid().id;
        let target = NotificationTarget::Scoped {
            grant: genid().id,
            scope: Some(scope),
        };
        let mut stream = changes
            .open_stream("consumer".into(), target)
            .into_body()
            .into_data_stream();

        // A live HTTP server can drain the channel between any two sends.
        // Hold the receiver here so the whole burst is pending at once.
        for _ in 0..5 {
            changes.notify_scope(scope);
        }
        assert!(matches!(stream.next().now_or_never(), Some(Some(Ok(_)))));
        assert!(stream.next().now_or_never().is_none());
        changes.notify_scope(scope);
        assert!(matches!(stream.next().now_or_never(), Some(Some(Ok(_)))));
    }

    #[test]
    fn tool_list_changes_sse_scoping_and_revocation() {
        use std::collections::HashMap as StdHashMap;
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use triblespace::core::id::genid;

        struct EmptyCatalog;
        impl Faculty for EmptyCatalog {
            fn tools(&self) -> &[super::super::Tool] {
                &[]
            }
            fn call(
                &self,
                _name: &str,
                _arguments: super::super::Bytes,
                _out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                Ok(())
            }
        }

        struct TwoGrantAuth {
            tokens: StdHashMap<String, Id>,
        }
        impl ScopedAuth for TwoGrantAuth {
            fn authenticate(&self, bearer: &str) -> Option<Id> {
                self.tokens.get(bearer).copied()
            }
        }

        struct TwoScopeFaculty {
            catalog: EmptyCatalog,
            scopes: StdHashMap<Id, Id>,
            grant_a: Id,
            grant_a_live: Arc<AtomicBool>,
        }
        impl ScopedFaculty for TwoScopeFaculty {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, grant: Id) -> std::result::Result<(), ScopedGrantError> {
                if grant == self.grant_a && !self.grant_a_live.load(Ordering::SeqCst) {
                    return Err(ScopedGrantError::Denied("grant_withdrawn"));
                }
                if self.scopes.contains_key(&grant) {
                    Ok(())
                } else {
                    Err(ScopedGrantError::Denied("unknown_grant"))
                }
            }
            fn notification_scope(&self, grant: Id) -> Option<Id> {
                self.scopes.get(&grant).copied()
            }
            fn call(
                &self,
                _grant: Id,
                _name: &str,
                _arguments: super::super::Bytes,
                _out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                Ok(())
            }
        }

        let grant_a = genid().id;
        let grant_b = genid().id;
        let scope_a = genid().id;
        let scope_b = genid().id;
        let tok_node = "node-bearer-token-for-tool-list-changes-sse-test-0001";
        let tok_a = "scoped-bearer-token-a-for-tool-list-changes-test-0001";
        let tok_b = "scoped-bearer-token-b-for-tool-list-changes-test-0001";
        let auth = Arc::new(TwoGrantAuth {
            tokens: StdHashMap::from([(tok_a.to_owned(), grant_a), (tok_b.to_owned(), grant_b)]),
        });
        let grant_a_live = Arc::new(AtomicBool::new(true));
        let changes = super::super::notifications::ToolListChanges::new();
        let config = Config::new(
            "127.0.0.1:0".parse().unwrap(),
            BearerToken::new(tok_node).unwrap(),
        )
        .with_scoped_auth(auth)
        .with_tool_list_changes(changes.clone());
        let endpoint = Endpoint::bind(config).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let live_flag = grant_a_live.clone();
        let server = std::thread::spawn(move || {
            let scoped = TwoScopeFaculty {
                catalog: EmptyCatalog,
                scopes: StdHashMap::from([(grant_a, scope_a), (grant_b, scope_b)]),
                grant_a,
                grant_a_live: live_flag,
            };
            endpoint.serve_until_scoped(&[&EmptyCatalog], &scoped, async move {
                let _ = stop_rx.await;
            })
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let client = reqwest::Client::new();
            let url = format!("http://{addr}/");
            let init_session = |tok: &str| {
                let client = client.clone();
                let url = url.clone();
                let tok = tok.to_owned();
                async move {
                    let resp = client
                        .post(&url)
                        .bearer_auth(&tok)
                        .header("Content-Type", "application/json")
                        .header("Accept", "application/json, text/event-stream")
                        .body(INIT)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(resp.status().as_u16(), 200);
                    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
                    let body = resp.text().await.unwrap();
                    assert!(
                        body.contains(r#""tools":{"listChanged":true}"#),
                        "expected tools.listChanged=true: {body}"
                    );
                    let ack = client
                        .post(&url)
                        .bearer_auth(&tok)
                        .header("Content-Type", "application/json")
                        .header("Accept", "application/json, text/event-stream")
                        .header(SESSION_HEADER, &sid)
                        .header(VERSION_HEADER, PROTOCOL_VERSION)
                        .body(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(ack.status().as_u16(), 202);
                    sid
                }
            };

            let sid_node = init_session(tok_node).await;
            let sid_a = init_session(tok_a).await;
            let sid_b = init_session(tok_b).await;

            // Validation failures on GET:
            // - missing Accept: text/event-stream -> 406
            let r = client
                .get(&url)
                .bearer_auth(tok_node)
                .header(SESSION_HEADER, &sid_node)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 406);
            // - missing Mcp-Session-Id -> 400
            let r = client
                .get(&url)
                .bearer_auth(tok_node)
                .header("Accept", "text/event-stream")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 400);
            // - foreign principal session -> 403
            let r = client
                .get(&url)
                .bearer_auth(tok_b)
                .header("Accept", "text/event-stream")
                .header(SESSION_HEADER, &sid_a)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403);
            // - unknown session -> 404
            let r = client
                .get(&url)
                .bearer_auth(tok_node)
                .header("Accept", "text/event-stream")
                .header(SESSION_HEADER, "deadbeef")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 404);

            // Open raw HTTP/1.1 SSE streams for Node, Grant A, and Grant B.
            async fn open_sse(
                addr: SocketAddr,
                tok: &str,
                sid: &str,
            ) -> BufReader<tokio::net::TcpStream> {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let req = format!(
                    "GET / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {tok}\r\nAccept: text/event-stream\r\nMcp-Session-Id: {sid}\r\nMCP-Protocol-Version: {PROTOCOL_VERSION}\r\n\r\n"
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut status_line = String::new();
                reader.read_line(&mut status_line).await.unwrap();
                assert!(status_line.starts_with("HTTP/1.1 200"), "{status_line}");
                let mut saw_sse = false;
                loop {
                    let mut header_line = String::new();
                    reader.read_line(&mut header_line).await.unwrap();
                    if header_line == "\r\n" || header_line.is_empty() {
                        break;
                    }
                    if header_line
                        .to_ascii_lowercase()
                        .starts_with("content-type: text/event-stream")
                    {
                        saw_sse = true;
                    }
                }
                assert!(saw_sse, "expected text/event-stream header");
                reader
            }

            async fn read_sse_event_within(
                reader: &mut BufReader<tokio::net::TcpStream>,
                wait: Duration,
            ) -> Option<String> {
                let mut buf = String::new();
                let deadline = tokio::time::Instant::now() + wait;
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return None;
                    }
                    let mut line = String::new();
                    let Ok(res) = tokio::time::timeout(remaining, reader.read_line(&mut line)).await
                    else {
                        return None;
                    };
                    let n = res.unwrap();
                    if n == 0 {
                        return None;
                    }
                    if let Some(data) = line.strip_prefix("data: ") {
                        buf.push_str(data.trim_end());
                    }
                    if (line == "\n" || line == "\r\n") && !buf.is_empty() {
                        return Some(buf);
                    }
                }
            }

            let mut sse_node = open_sse(addr, tok_node, &sid_node).await;
            let mut sse_a = open_sse(addr, tok_a, &sid_a).await;
            let mut sse_b = open_sse(addr, tok_b, &sid_b).await;
            assert_eq!(changes.active_streams(), 3);

            // One scope change reaches the node and A, never B.
            changes.notify_scope(scope_a);
            let ev_node = read_sse_event_within(&mut sse_node, Duration::from_secs(3))
                .await
                .expect("Node SSE must receive notifications/tools/list_changed");
            let ev_a = read_sse_event_within(&mut sse_a, Duration::from_secs(3))
                .await
                .expect("Grant A SSE must receive notifications/tools/list_changed");
            assert_eq!(
                ev_node,
                r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#
            );
            assert_eq!(ev_a, ev_node);

            assert!(
                read_sse_event_within(&mut sse_b, Duration::from_millis(120))
                    .await
                    .is_none(),
                "Grant B must stay silent on scope_a notification"
            );
            assert!(
                read_sse_event_within(&mut sse_a, Duration::from_millis(120))
                    .await
                    .is_none(),
                "one change must not reach Grant A twice"
            );

            // notify_node wakes ONLY Node, neither Grant A nor Grant B!
            changes.notify_node();
            let ev_node2 = read_sse_event_within(&mut sse_node, Duration::from_secs(3))
                .await
                .expect("Node SSE must receive notify_node");
            assert_eq!(ev_node2, ev_node);
            assert!(
                read_sse_event_within(&mut sse_a, Duration::from_millis(120))
                    .await
                    .is_none(),
                "notify_node must not wake Grant A"
            );

            // Revoking Grant A closes Grant A's SSE stream immediately (EOF) and drops active_streams to 2.
            grant_a_live.store(false, Ordering::SeqCst);
            changes.revoke_scoped(grant_a);
            assert_eq!(changes.active_streams(), 2);
            loop {
                let mut line = String::new();
                let n = tokio::time::timeout(Duration::from_secs(2), sse_a.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                if n == 0 || line == "0\r\n" {
                    break;
                }
                assert_eq!(line, "\r\n", "unexpected data after revoke: {line:?}");
            }

            // Re-opening GET on revoked Grant A fails closed with 401.
            let r = client
                .get(&url)
                .bearer_auth(tok_a)
                .header("Accept", "text/event-stream")
                .header(SESSION_HEADER, &sid_a)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401);
        });

        let _ = stop_tx.send(());
        server.join().unwrap().unwrap();
        assert_eq!(changes.active_streams(), 0);
    }

    #[test]
    fn scoped_allows_tool_filters_list_and_refuses_call() {
        use super::super::Tool;
        struct TwoTools;
        const TWO_TOOLS: &[Tool] = &[
            Tool {
                name: "shared_tool",
                description: "allowed on all grants",
                input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
            },
            Tool {
                name: "private_only_tool",
                description: "allowed only on grant A",
                input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
            },
        ];
        impl Faculty for TwoTools {
            fn tools(&self) -> &[Tool] {
                TWO_TOOLS
            }
            fn call(
                &self,
                name: &str,
                _arguments: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                out.text(format!("ok:{name}"))
            }
        }
        struct FilterScoped {
            grant_a: Id,
            catalog: TwoTools,
        }
        impl ScopedFaculty for FilterScoped {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, _grant: Id) -> std::result::Result<(), ScopedGrantError> {
                Ok(())
            }
            fn tool_filter(
                &self,
                grant: Id,
            ) -> std::result::Result<Option<Box<dyn Fn(&str) -> bool + '_>>, ScopedGrantError>
            {
                let is_a = grant == self.grant_a;
                Ok(Some(Box::new(move |name: &str| {
                    is_a || name != "private_only_tool"
                })))
            }
            fn call(
                &self,
                _grant: Id,
                name: &str,
                arguments: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                self.catalog.call(name, arguments, out)
            }
        }

        let grant_a = *triblespace::core::id::genid();
        let grant_b = *triblespace::core::id::genid();
        let scoped = FilterScoped {
            grant_a,
            catalog: TwoTools,
        };
        let mut rpc_a = Server::new(&[scoped.catalog()]).unwrap();
        let mut rpc_b = Server::new(&[scoped.catalog()]).unwrap();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        let ready = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        for rpc in [&mut rpc_a, &mut rpc_b] {
            rpc.dispatch(super::super::Bytes::from(init.as_bytes().to_vec()))
                .unwrap();
            rpc.dispatch(super::super::Bytes::from(ready.as_bytes().to_vec()))
                .unwrap();
        }
        let list_req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let call_priv = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"private_only_tool","arguments":{}}}"#;

        let filter_a = scoped.tool_filter(grant_a).unwrap();
        let list_a = match rpc_a
            .route_with_scope(
                super::super::Bytes::from(list_req.as_bytes().to_vec()),
                None,
                filter_a.as_deref(),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => reply,
            _ => panic!("expected reply for list_a"),
        };
        assert!(list_a.contains("shared_tool") && list_a.contains("private_only_tool"));

        let filter_b = scoped.tool_filter(grant_b).unwrap();
        let list_b = match rpc_b
            .route_with_scope(
                super::super::Bytes::from(list_req.as_bytes().to_vec()),
                None,
                filter_b.as_deref(),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => reply,
            _ => panic!("expected reply for list_b"),
        };
        assert!(list_b.contains("shared_tool"));
        assert!(!list_b.contains("private_only_tool"), "{list_b}");

        let call_b = match rpc_b
            .route_with_scope(
                super::super::Bytes::from(call_priv.as_bytes().to_vec()),
                None,
                filter_b.as_deref(),
            )
            .unwrap()
        {
            super::super::Routed::Reply(Some(reply)) => reply,
            _ => panic!("expected rejection reply for hidden tool on grant_b"),
        };
        assert!(
            call_b.contains("-32602") && call_b.contains("Unknown tool"),
            "{call_b}"
        );
    }

    #[test]
    fn scoped_unavailable_returns_503_without_evicting_session_while_denied_evicts_with_401() {
        let grant_id = *triblespace::core::id::genid();
        let node_token = "node-secret-token-0123456789abcdef0123456789abcdef";
        let hosted_token = "hosted-secret-token-fedcba9876543210fedcba9876543210";

        struct StaticScopedAuth {
            token: String,
            grant: Id,
        }
        impl ScopedAuth for StaticScopedAuth {
            fn authenticate(&self, bearer: &str) -> Option<Id> {
                (bearer == self.token).then_some(self.grant)
            }
        }

        #[derive(Clone, Copy)]
        enum GateMode {
            Ok,
            CheckUnavailable,
            FilterUnavailable,
            Denied,
        }

        struct State {
            mode: std::sync::Mutex<GateMode>,
            calls: AtomicUsize,
            pending_started: std::sync::mpsc::SyncSender<()>,
            pending_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<Result<()>>>>,
            arm_pending: std::sync::atomic::AtomicBool,
        }

        struct Catalog;
        impl Faculty for Catalog {
            fn tools(&self) -> &[super::super::Tool] {
                &[super::super::Tool {
                    name: "probe_op",
                    description: "probe tool",
                    input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
                }]
            }
            fn call(
                &self,
                _: &str,
                _: super::super::Bytes,
                _: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                bail!("unused")
            }
        }

        struct ModeScoped {
            catalog: Catalog,
            state: Arc<State>,
        }
        impl ScopedFaculty for ModeScoped {
            fn catalog(&self) -> &dyn Faculty {
                &self.catalog
            }
            fn check(&self, _grant: Id) -> std::result::Result<(), ScopedGrantError> {
                match *self.state.mode.lock().unwrap() {
                    GateMode::Ok | GateMode::FilterUnavailable => Ok(()),
                    GateMode::CheckUnavailable => {
                        Err(ScopedGrantError::Unavailable("placement_incomplete"))
                    }
                    GateMode::Denied => Err(ScopedGrantError::Denied("grant_withdrawn")),
                }
            }
            fn tool_filter(
                &self,
                _grant: Id,
            ) -> std::result::Result<Option<Box<dyn Fn(&str) -> bool + '_>>, ScopedGrantError>
            {
                match *self.state.mode.lock().unwrap() {
                    GateMode::FilterUnavailable => {
                        Err(ScopedGrantError::Unavailable("placement_incomplete"))
                    }
                    GateMode::Denied => Err(ScopedGrantError::Denied("grant_withdrawn")),
                    GateMode::Ok | GateMode::CheckUnavailable => Ok(None),
                }
            }
            fn prepare_pending(
                &self,
                _grant: Id,
                name: &str,
                _arguments: super::super::Bytes,
            ) -> Result<Option<super::super::PendingWork<'_>>> {
                if name != "probe_op" || !self.state.arm_pending.swap(false, Ordering::SeqCst) {
                    return Ok(None);
                }
                let started = self.state.pending_started.clone();
                let rx = self
                    .state
                    .pending_rx
                    .lock()
                    .unwrap()
                    .take()
                    .expect("pending rx");
                let state = Arc::clone(&self.state);
                Ok(Some(super::super::PendingWork {
                    wait: Box::new(move |_| {
                        let _ = started.send(());
                        rx.recv().map_err(|_| anyhow::anyhow!("closed"))?
                    }),
                    finish: Box::new(move |out| {
                        state.calls.fetch_add(1, Ordering::SeqCst);
                        out.text("pending_ok")
                    }),
                }))
            }
            fn call(
                &self,
                _grant: Id,
                _name: &str,
                _arguments: super::super::Bytes,
                out: &mut crate::out::Out<'_>,
            ) -> Result<()> {
                self.state.calls.fetch_add(1, Ordering::SeqCst);
                out.text("direct_ok")
            }
        }

        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let state = Arc::new(State {
            mode: std::sync::Mutex::new(GateMode::Ok),
            calls: AtomicUsize::new(0),
            pending_started: started_tx,
            pending_rx: std::sync::Mutex::new(Some(release_rx)),
            arm_pending: std::sync::atomic::AtomicBool::new(false),
        });
        let auth = Arc::new(StaticScopedAuth {
            token: hosted_token.to_owned(),
            grant: grant_id,
        });
        let changes = super::super::notifications::ToolListChanges::new();
        let config = Config::new(
            SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)),
            BearerToken::new(node_token).unwrap(),
        )
        .with_scoped_auth(auth)
        .with_tool_list_changes(changes);
        let endpoint = Endpoint::bind(config).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let (stop, mut stopping) = tokio::sync::watch::channel(false);
        let state_w = Arc::clone(&state);
        let worker = std::thread::spawn(move || {
            let scoped = ModeScoped {
                catalog: Catalog,
                state: state_w,
            };
            endpoint
                .serve_until_scoped(&[], &scoped, async move {
                    let _ = stopping.changed().await;
                })
                .unwrap();
        });

        let raw_http = |method: &str, extra_headers: &str, body: &[u8]| -> String {
            use std::io::Write as _;
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut head = format!("{method} / HTTP/1.1\r\nHost: {addr}\r\n{extra_headers}");
            if !body.is_empty() {
                head.push_str("Content-Type: application/json\r\n");
                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            head.push_str("Connection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            resp
        };
        let extract_header = |resp: &str, name: &str| -> Option<String> {
            resp.split("\r\n\r\n")
                .next()?
                .lines()
                .skip(1)
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
                })
        };

        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        let ready = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let call_req = |id: u64| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"probe_op","arguments":{{}}}}}}"#
            )
        };
        let post_scoped = |session: Option<&str>, body: &str| {
            let mut extra = format!(
                "Authorization: Bearer {hosted_token}\r\nAccept: application/json, text/event-stream\r\n"
            );
            if let Some(s) = session {
                extra.push_str(&format!(
                    "Mcp-Session-Id: {s}\r\nMCP-Protocol-Version: 2025-06-18\r\n"
                ));
            }
            raw_http("POST", &extra, body.as_bytes())
        };

        let init_resp = post_scoped(None, init);
        assert!(init_resp.starts_with("HTTP/1.1 200 OK"), "{init_resp}");
        let session = extract_header(&init_resp, "mcp-session-id").expect("session id");
        let ready_resp = post_scoped(Some(&session), ready);
        assert!(
            ready_resp.starts_with("HTTP/1.1 202 Accepted"),
            "{ready_resp}"
        );
        let ok1 = post_scoped(Some(&session), &call_req(2));
        assert!(ok1.starts_with("HTTP/1.1 200 OK"), "{ok1}");
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);

        // 1. Check Unavailable -> 503 on POST and GET SSE, tool not executed, session preserved.
        *state.mode.lock().unwrap() = GateMode::CheckUnavailable;
        let u_post = post_scoped(Some(&session), &call_req(3));
        assert!(
            u_post.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{u_post}"
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        let u_get = raw_http(
            "GET",
            &format!(
                "Authorization: Bearer {hosted_token}\r\nAccept: text/event-stream\r\nMcp-Session-Id: {session}\r\nMCP-Protocol-Version: 2025-06-18\r\n"
            ),
            b"",
        );
        assert!(
            u_get.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{u_get}"
        );

        *state.mode.lock().unwrap() = GateMode::Ok;
        let ok2 = post_scoped(Some(&session), &call_req(4));
        assert!(ok2.starts_with("HTTP/1.1 200 OK"), "{ok2}");
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);

        // 2. tool_filter Unavailable -> 503 without evicting session.
        *state.mode.lock().unwrap() = GateMode::FilterUnavailable;
        let u_filter = post_scoped(Some(&session), &call_req(5));
        assert!(
            u_filter.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{u_filter}"
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        *state.mode.lock().unwrap() = GateMode::Ok;
        let ok3 = post_scoped(Some(&session), &call_req(6));
        assert!(ok3.starts_with("HTTP/1.1 200 OK"), "{ok3}");
        assert_eq!(state.calls.load(Ordering::SeqCst), 3);

        // 3. Deferred PendingReady Unavailable -> 503, finish skipped, admission released, session preserved.
        state.arm_pending.store(true, Ordering::SeqCst);
        let session_bg = session.clone();
        let bg = std::thread::spawn(move || {
            use std::io::Write as _;
            let body = call_req(7);
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let req = format!(
                "POST / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {hosted_token}\r\nAccept: application/json, text/event-stream\r\nMcp-Session-Id: {session_bg}\r\nMCP-Protocol-Version: 2025-06-18\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            resp
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("pending wait started");
        *state.mode.lock().unwrap() = GateMode::CheckUnavailable;
        release_tx.send(Ok(())).unwrap();
        let u_pending = bg.join().unwrap();
        assert!(
            u_pending.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{u_pending}"
        );
        assert_eq!(
            state.calls.load(Ordering::SeqCst),
            3,
            "deferred finish must not run when verification is unavailable"
        );
        *state.mode.lock().unwrap() = GateMode::Ok;
        let ok4 = post_scoped(Some(&session), &call_req(8));
        assert!(ok4.starts_with("HTTP/1.1 200 OK"), "{ok4}");
        assert_eq!(state.calls.load(Ordering::SeqCst), 4);

        // 4. Denied -> 401 AND evicts the session (subsequent Ok sees 404).
        *state.mode.lock().unwrap() = GateMode::Denied;
        let denied = post_scoped(Some(&session), &call_req(9));
        assert!(denied.starts_with("HTTP/1.1 401 Unauthorized"), "{denied}");
        *state.mode.lock().unwrap() = GateMode::Ok;
        let evicted = post_scoped(Some(&session), &call_req(10));
        assert!(
            evicted.starts_with("HTTP/1.1 404 Not Found"),
            "Denied must evict active sessions, got: {evicted}"
        );

        let _ = stop.send(true);
        worker.join().unwrap();
    }
}
