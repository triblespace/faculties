//! A finite MCP boundary over explicit faculty MCP adapters.
//!
//! This implements MCP 2025-06-18 initialization, ping, tool discovery and
//! calls. Each faculty supplies its own tool schemas and decodes its arguments
//! before calling shared library operations. No CLI grammar, process, or stdout
//! parser is involved. Results are emitted as native Parts.
//!
//! Handlers are blocking. Register finite commands, not watchers such as
//! `orient wait`. The HTTP frontend runs [`Server::dispatch`] sequentially on a
//! bounded native worker outside its asynchronous I/O runtime, constructing Out
//! there. The stdio frontend ([`serve`]) handles protocol messages in order on
//! the reading thread and runs each `tools/call` on its own scoped thread, so a
//! slow read never holds a quick call's response behind it; JSON-RPC matches
//! responses by id, and each response line is written whole under one lock.
//! Adapters it serves must therefore be `Sync`.
//! Handler allocation/computation is outside the transport budget. The adapter
//! bounds incoming frames, JSON nesting, and encoded responses, including media
//! expansion. It closes the transport on an oversized frame rather than trying
//! to identify or reply to a possibly truncated notification.

pub mod catalog;
pub mod delivery;
#[cfg(all(test, unix))]
mod delivery_tests;
pub mod http;
pub mod input;
pub mod notifications;
pub mod object;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

pub use anybytes::Bytes;
use anyhow::{anyhow, bail, Result};
use base64::Engine as _;
use serde::de::DeserializeOwned;
use triblespace::core::id::Id;
use triblespace::core::import::scanner as sc;

use crate::archive_source::{canonical_json_string as quote, string};
use crate::out::{Out, Part};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const ERROR_RESERVE: usize = 2048;

/// An explicit MCP tool, independent of any CLI declaration. The input schema
/// is a JSON object with `type: "object"`; it is checked and compacted once when
/// a server registers this tool. Argument validation belongs to the adapter.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: &'static str,
}

/// An owned MCP tool resolved dynamically from pile or workspace state without
/// restarting the server or conversation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynamicTool {
    pub name: String,
    pub description: String,
    pub input_schema: String,
}

/// A faculty's MCP entrypoint. Store trusted launcher configuration in the
/// implementing value, not among caller-supplied arguments. Decode and validate
/// all arguments before performing an operation or emitting output.
pub trait Faculty {
    fn tools(&self) -> &[Tool];
    /// Optional tools resolved dynamically per `tools/list` and `tools/call`
    /// without restarting the MCP session. Default: none.
    fn dynamic_tools(&self) -> Result<Vec<DynamicTool>> {
        Ok(Vec::new())
    }
    /// Collection roles that must be configured in an explicit workspace route
    /// table for this faculty's static tools to be advertised and callable
    /// there. Empty means the faculty needs no specific workspace role.
    fn required_roles(&self) -> &'static [Id] {
        &[]
    }
    /// A launcher may add explicit request context without leaking a dynamic
    /// schema into static storage. Ordinary faculty schemas stay unchanged.
    fn input_schema<'a>(&'a self, tool: &'a Tool) -> &'a str {
        tool.input_schema
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()>;
    /// Optional pre-admission input for a serialized HTTP owner. Only the
    /// bounded regular-file read runs off-owner. Its continuation stays on
    /// the owner and can be dropped before admission without a write.
    fn prepare_host_input(&self, _name: &str, _arguments: Bytes) -> Result<Option<HostInput<'_>>> {
        Ok(None)
    }
    /// Optional non-blocking pre-admission wait for a serialized HTTP owner
    /// (for example, awaiting a Tier-2 immune review decision). Only `wait`
    /// runs off the worker thread; `finish` runs back on the worker thread
    /// only if `wait` returns `Ok(())` and the session/grant is still valid.
    fn prepare_pending(&self, _name: &str, _arguments: Bytes) -> Result<Option<PendingWork<'_>>> {
        Ok(None)
    }
}

pub struct HostInput<'a> {
    pub path: String,
    pub finish: Box<dyn FnOnce(Bytes, &mut Out<'_>) -> Result<()> + 'a>,
}

pub struct PendingWork<'a> {
    pub wait: Box<dyn FnOnce(&AtomicBool) -> Result<()> + Send>,
    pub finish: Box<dyn FnOnce(&mut Out<'_>) -> Result<()> + 'a>,
}

impl<T: Faculty + ?Sized> Faculty for Arc<T> {
    fn tools(&self) -> &[Tool] {
        (**self).tools()
    }
    fn dynamic_tools(&self) -> Result<Vec<DynamicTool>> {
        (**self).dynamic_tools()
    }
    fn required_roles(&self) -> &'static [Id] {
        (**self).required_roles()
    }
    fn input_schema<'a>(&'a self, tool: &'a Tool) -> &'a str {
        (**self).input_schema(tool)
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        (**self).call(name, arguments, out)
    }
    fn prepare_host_input(&self, name: &str, arguments: Bytes) -> Result<Option<HostInput<'_>>> {
        (**self).prepare_host_input(name, arguments)
    }
    fn prepare_pending(&self, name: &str, arguments: Bytes) -> Result<Option<PendingWork<'_>>> {
        (**self).prepare_pending(name, arguments)
    }
}

/// Typed argument-decoding failure, reported as JSON-RPC invalid params rather
/// than as a failed tool operation. An anyhow context preserves this marker.
#[derive(Debug)]
pub struct InvalidArguments(serde_json::Error);

impl std::fmt::Display for InvalidArguments {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Invalid tool arguments: {}", self.0)
    }
}

impl std::error::Error for InvalidArguments {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Decode the original argument bytes directly into an MCP-specific type. Use
/// `#[serde(deny_unknown_fields)]` on argument structs (including nested ones):
/// serde then rejects unknown fields, duplicates, and incorrect types before
/// the adapter calls its library operations. Deserializing through a JSON map
/// first would silently erase duplicate fields and must be avoided. For nested
/// object fields also use [`object::deserialize`] or [`object::vec`]: derived
/// named structs otherwise accept positional arrays as an alternative shape.
pub fn decode_arguments<T: DeserializeOwned>(bytes: Bytes) -> Result<T> {
    // Serde also accepts positional sequences for named structs (including
    // `[]` for an empty/default-only one). MCP arguments are always objects,
    // even when a native caller invokes the adapter without Server dispatch.
    if bytes
        .iter()
        .find(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        != Some(&b'{')
    {
        return Err(invalid_arguments("arguments must be a JSON object"));
    }
    serde_json::from_slice(bytes.as_ref()).map_err(|error| InvalidArguments(error).into())
}

/// Mark a semantic constraint failure detected by an MCP adapter before it
/// invokes an operation (for example, an invalid recipient byte budget).
pub fn invalid_arguments(message: impl std::fmt::Display) -> anyhow::Error {
    InvalidArguments(<serde_json::Error as serde::de::Error>::custom(message)).into()
}

struct RegisteredTool {
    name: &'static str,
    descriptor: String,
    /// Position of the owning faculty in `Server::faculties`.
    index: usize,
}

/// A validated `tools/call`, detached from the server so it can run while
/// the transport goes on reading and answering other messages.
struct Call {
    faculty_index: usize,
    name: String,
    arguments: Bytes,
    id: String,
    budget: usize,
    limits: Limits,
}

impl Call {
    fn run(self, faculty: &dyn Faculty, cancelled: &AtomicBool) -> Result<String> {
        let result = invoke_native(faculty, &self.name, self.arguments, self.budget, cancelled);
        Self::reply(self.limits, &self.id, self.budget, result)
    }

    fn run_with(
        self,
        handler: impl FnOnce(&str, Bytes, &mut Out<'_>) -> Result<()>,
        cancelled: &AtomicBool,
    ) -> Result<String> {
        let name = self.name;
        let arguments = self.arguments;
        let result = collect_native(self.budget, cancelled, |out| handler(&name, arguments, out));
        Self::reply(self.limits, &self.id, self.budget, result)
    }

    fn reply(
        limits: Limits,
        id: &str,
        budget: usize,
        result: Result<NativeResult>,
    ) -> Result<String> {
        match encode_native(result, budget) {
            Ok(result) => result_response(limits, id, &result),
            Err(error) => error_response(limits, id, error.code, &error.message),
        }
    }
}

enum Routed {
    Reply(Option<String>),
    Call(Call),
    /// `notifications/cancelled` for this raw request id.
    Cancel(String),
}

/// Calls running at once on the stdio transport. Reading pauses while all
/// are busy, so this also bounds the memory of concurrent handlers.
pub const MAX_CONCURRENT_CALLS: usize = 8;

/// Serve newline-delimited messages until EOF, running tool calls
/// concurrently (see the module documentation). Nothing except JSON-RPC
/// responses is written to `output`; each response is flushed promptly.
/// At EOF, calls already admitted finish and answer before this returns.
///
/// `notifications/cancelled` for a running call suppresses its response and
/// refuses the handler's further output, which ends a handler at its next
/// emission. Work a handler does before emitting is not interrupted.
pub fn serve(
    faculties: &[&(dyn Faculty + Sync)],
    limits: Limits,
    mut input: impl BufRead,
    output: impl Write + Send,
) -> Result<()> {
    let plain: Vec<&dyn Faculty> = faculties.iter().map(|&f| f as &dyn Faculty).collect();
    let mut server = Server::with_limits(&plain, limits)?;
    let output = Mutex::new(output);
    let failure = Mutex::new(None::<anyhow::Error>);
    let write = |response: &str| -> Result<()> {
        let mut output = output
            .lock()
            .map_err(|_| anyhow!("MCP output writer is poisoned"))?;
        output.write_all(response.as_bytes())?;
        output.write_all(b"\n")?;
        output.flush()?;
        Ok(())
    };
    // Running calls by raw request id, each with its cancellation flag.
    let running = Mutex::new(BTreeMap::<String, Arc<AtomicBool>>::new());
    let (release, slots) = mpsc::sync_channel::<()>(MAX_CONCURRENT_CALLS);
    for _ in 0..MAX_CONCURRENT_CALLS {
        release.send(()).expect("the slot channel holds every slot");
    }
    let read = std::thread::scope(|scope| -> Result<()> {
        loop {
            if let Some(error) = failure.lock().ok().and_then(|mut slot| slot.take()) {
                return Err(error);
            }
            let Some(line) = read_frame(&mut input, limits.request_bytes)? else {
                return Ok(());
            };
            match server.route(Bytes::from(line))? {
                Routed::Reply(Some(response)) => write(&response)?,
                Routed::Reply(None) => {}
                Routed::Cancel(id) => {
                    if let Some(flag) = running.lock().ok().and_then(|map| map.get(&id).cloned()) {
                        flag.store(true, Ordering::Relaxed);
                    }
                }
                Routed::Call(call) => {
                    let faculty = faculties[call.faculty_index];
                    slots.recv().expect("this function owns a slot sender");
                    let cancelled = Arc::new(AtomicBool::new(false));
                    if let Ok(mut map) = running.lock() {
                        map.insert(call.id.clone(), cancelled.clone());
                    }
                    let release = release.clone();
                    let (write, failure, running) = (&write, &failure, &running);
                    scope.spawn(move || {
                        let id = call.id.clone();
                        let result = call.run(faculty, &cancelled).and_then(|response| {
                            if let Ok(mut map) = running.lock() {
                                map.remove(&id);
                            }
                            // A cancelled request gets no response at all.
                            if cancelled.load(Ordering::Relaxed) {
                                return Ok(());
                            }
                            write(&response)
                        });
                        let _ = release.send(());
                        if let Err(error) = result {
                            if let Ok(mut slot) = failure.lock() {
                                slot.get_or_insert(error);
                            }
                        }
                    });
                }
            }
        }
    });
    let failed = failure.into_inner().ok().flatten();
    match (read, failed) {
        (Err(error), _) | (Ok(()), Some(error)) => Err(error),
        (Ok(()), None) => Ok(()),
    }
}

/// Wire budgets, excluding the newline delimiter. Defaults permit modest
/// inline media while keeping one request/result bounded in this local server.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub request_bytes: usize,
    pub response_bytes: usize,
    pub json_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_bytes: 1024 * 1024,
            response_bytes: 8 * 1024 * 1024,
            json_depth: 64,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum State {
    New,
    AwaitingInitialized,
    Ready,
}

/// One protocol session. Only tools are advertised; there are no server-side
/// requests, subscriptions, or task execution. When `tools_list_changed` is
/// opted in by an HTTP transport carrying a live notification hub, `initialize`
/// advertises `capabilities.tools.listChanged = true`.
pub struct Server<'a> {
    faculties: Vec<&'a dyn Faculty>,
    tools: Vec<RegisteredTool>,
    limits: Limits,
    state: State,
    tools_list_changed: bool,
}

impl<'a> Server<'a> {
    pub fn new(faculties: &[&'a dyn Faculty]) -> Result<Self> {
        Self::with_limits(faculties, Limits::default())
    }

    pub fn with_limits(faculties: &[&'a dyn Faculty], limits: Limits) -> Result<Self> {
        if limits.request_bytes == 0 || limits.response_bytes < 4096 || limits.json_depth == 0 {
            bail!("MCP requires a positive input/depth budget and at least 4096 output bytes");
        }
        // The scanner is recursive; configuration must not undo the stack bound.
        if limits.json_depth > 64 {
            bail!("MCP JSON nesting limit cannot exceed 64");
        }
        let mut names = BTreeSet::new();
        let mut tools = Vec::new();
        for (index, &faculty) in faculties.iter().enumerate() {
            for tool in faculty.tools() {
                if !names.insert(tool.name) {
                    bail!("duplicate MCP tool name {:?}", tool.name);
                }
                tools.push(RegisteredTool {
                    name: tool.name,
                    descriptor: tool_descriptor(tool, faculty.input_schema(tool))?,
                    index,
                });
            }
        }
        Ok(Self {
            faculties: faculties.to_vec(),
            tools,
            limits,
            state: State::New,
            tools_list_changed: false,
        })
    }

    /// Advertise `capabilities.tools.listChanged = true` on `initialize`.
    /// Only enable on transports that actually push
    /// `notifications/tools/list_changed` to subscribed sessions.
    pub fn with_tools_list_changed(mut self, enabled: bool) -> Self {
        self.tools_list_changed = enabled;
        self
    }

    /// Dispatch one complete JSON-RPC message. HTTP may include JSON whitespace;
    /// stdio enforces its physical-line framing separately. Notifications and
    /// unsolicited responses produce None. Resource-limit errors are fatal to
    /// this transport; ordinary JSON-RPC errors are encoded response messages.
    pub fn dispatch(&mut self, bytes: Bytes) -> Result<Option<String>> {
        match self.route(bytes)? {
            Routed::Reply(response) => Ok(response),
            Routed::Call(call) => {
                let faculty = self.faculties[call.faculty_index];
                call.run(faculty, &AtomicBool::new(false)).map(Some)
            }
            // Sequential dispatch has nothing running to cancel.
            Routed::Cancel(_) => Ok(None),
        }
    }

    /// Answer one message, or validate a `tools/call` without running it.
    fn route(&mut self, bytes: Bytes) -> Result<Routed> {
        self.route_with_dynamic(bytes, None)
    }

    /// Like [`Self::route`], additionally merging caller-scoped dynamic tools
    /// resolved for the current principal (e.g. a hosted `ScopedFaculty` grant).
    fn route_with_dynamic(
        &mut self,
        bytes: Bytes,
        extra_dynamic: Option<&dyn Fn() -> Result<Vec<DynamicTool>>>,
    ) -> Result<Routed> {
        self.route_with_scope(bytes, extra_dynamic, None)
    }

    fn route_with_scope(
        &mut self,
        bytes: Bytes,
        extra_dynamic: Option<&dyn Fn() -> Result<Vec<DynamicTool>>>,
        allowed: Option<&dyn Fn(&str) -> bool>,
    ) -> Result<Routed> {
        let reply = |response: Result<String>| response.map(Some).map(Routed::Reply);
        if bytes.len() > self.limits.request_bytes {
            bail!("MCP request exceeds {} bytes", self.limits.request_bytes);
        }
        let request = match envelope(bytes, self.limits.json_depth) {
            Ok(request) => request,
            Err(error) => return reply(self.error("null", error.code, &error.message)),
        };

        // We never send requests, so unsolicited responses have no destination.
        // In particular, never generate a response-to-response loop.
        if request.method.is_none() && request.response {
            return Ok(Routed::Reply(None));
        }
        let notification = request.id.is_none() && request.method.is_some();
        let version = request.version.and_then(|value| decoded(value).ok());
        let method = request.method.and_then(|value| decoded(value).ok());
        if notification {
            if !request.duplicate
                && !request.response
                && version.as_deref() == Some("2.0")
                && method.as_deref() == Some("notifications/initialized")
                && request.params.as_ref().is_none_or(is_object)
                && self.state == State::AwaitingInitialized
            {
                self.state = State::Ready;
            }
            if !request.duplicate
                && version.as_deref() == Some("2.0")
                && method.as_deref() == Some("notifications/cancelled")
            {
                let id = request
                    .params
                    .and_then(|params| fields::<1>(params, ["requestId"]).ok())
                    .and_then(|[id]| id)
                    .and_then(|id| request_id(id).ok());
                if let Some(id) = id {
                    return Ok(Routed::Cancel(id));
                }
            }
            // Even call-shaped notifications can never invoke a native handler.
            return Ok(Routed::Reply(None));
        }

        let id = match request.id.and_then(|value| request_id(value).ok()) {
            Some(id) if !request.duplicate => id,
            _ => return reply(self.error("null", -32600, "Invalid request ID or envelope")),
        };
        // Reserve enough space to echo the ID and return a bounded tool error.
        if id.len()
            > self
                .limits
                .response_bytes
                .saturating_sub(ERROR_RESERVE + 256)
        {
            bail!("MCP request ID does not fit the response budget");
        }
        if request.response || version.as_deref() != Some("2.0") || method.is_none() {
            return reply(self.error(&id, -32600, "Invalid JSON-RPC request"));
        }
        if request
            .params
            .as_ref()
            .is_some_and(|value| !is_object(value))
        {
            return reply(self.error(&id, -32602, "params must be an object"));
        }
        let method = method.expect("checked above");
        let result = match method.as_str() {
            "initialize" => self.initialize(request.params),
            "ping" => Ok("{}".to_owned()),
            "tools/list" | "tools/call" if self.state != State::Ready => {
                Err(RpcError::new(-32000, "MCP initialization is not complete"))
            }
            "tools/list" => self.list(
                request.params,
                self.result_budget(&id),
                extra_dynamic,
                allowed,
            ),
            "tools/call" => match self.prepare(request.params, extra_dynamic, allowed) {
                Ok((faculty_index, name, arguments)) => {
                    return Ok(Routed::Call(Call {
                        faculty_index,
                        name,
                        arguments,
                        budget: self.result_budget(&id),
                        id,
                        limits: self.limits,
                    }))
                }
                Err(error) => Err(error),
            },
            _ => Err(RpcError::new(-32601, "Method not found")),
        };
        reply(match result {
            Ok(result) => self.result(&id, &result),
            Err(error) => self.error(&id, error.code, &error.message),
        })
    }

    fn initialize(&mut self, params: Option<Bytes>) -> std::result::Result<String, RpcError> {
        if self.state != State::New {
            return Err(RpcError::new(-32600, "MCP is already initialized"));
        }
        let params = fields::<3>(
            required_params(params)?,
            ["protocolVersion", "capabilities", "clientInfo"],
        )?;
        let _requested_version = required_string(params[0].clone(), "protocolVersion")?;
        if !params[1].as_ref().is_some_and(is_object) {
            return Err(RpcError::params("capabilities must be an object"));
        }
        let client_info = params[2]
            .clone()
            .ok_or_else(|| RpcError::params("clientInfo is required"))?;
        let client = fields::<2>(client_info, ["name", "version"])?;
        required_string(client[0].clone(), "clientInfo.name")?;
        required_string(client[1].clone(), "clientInfo.version")?;
        // If the client's version is unsupported, MCP negotiation returns a
        // supported version; the client decides whether it can continue.
        self.state = State::AwaitingInitialized;
        let tools_cap = if self.tools_list_changed {
            "{\"listChanged\":true}"
        } else {
            "{}"
        };
        Ok(format!(
            "{{\"protocolVersion\":{},\"capabilities\":{{\"tools\":{tools_cap}}},\"serverInfo\":{{\"name\":\"faculties\",\"version\":{}}}}}",
            quote(PROTOCOL_VERSION), quote(crate::GIT_VERSION)
        ))
    }

    fn list(
        &self,
        params: Option<Bytes>,
        budget: usize,
        extra_dynamic: Option<&dyn Fn() -> Result<Vec<DynamicTool>>>,
        allowed: Option<&dyn Fn(&str) -> bool>,
    ) -> std::result::Result<String, RpcError> {
        if let Some(params) = params {
            let cursor = fields::<1>(params, ["cursor"])?;
            if cursor[0].is_some() {
                return Err(RpcError::params(
                    "This tool list has no continuation cursor",
                ));
            }
        }
        let mut seen = BTreeSet::new();
        let mut result = String::from("{\"tools\":[");
        let mut first = true;
        let mut push_descriptor = |descriptor: &str| -> std::result::Result<(), RpcError> {
            let additional = descriptor.len() + usize::from(!first) + 2;
            if additional > budget.saturating_sub(result.len()) {
                return Err(RpcError::new(
                    -32603,
                    "Tool list exceeds the response budget",
                ));
            }
            if !first {
                result.push(',');
            }
            first = false;
            result.push_str(descriptor);
            Ok(())
        };
        for tool in &self.tools {
            if let Some(allow) = allowed {
                if !allow(tool.name) {
                    continue;
                }
            }
            seen.insert(tool.name.to_owned());
            push_descriptor(&tool.descriptor)?;
        }
        for faculty in &self.faculties {
            let dynamic = faculty
                .dynamic_tools()
                .map_err(|error| RpcError::new(-32603, &brief(&error)))?;
            for tool in dynamic {
                if tool.name.is_empty() {
                    return Err(RpcError::new(
                        -32603,
                        "dynamic MCP tool name must not be empty",
                    ));
                }
                if !seen.insert(tool.name.clone()) {
                    return Err(RpcError::new(
                        -32603,
                        &format!("duplicate MCP tool name {:?}", tool.name),
                    ));
                }
                let descriptor =
                    tool_descriptor_parts(&tool.name, &tool.description, &tool.input_schema)
                        .map_err(|error| RpcError::new(-32603, &brief(&error)))?;
                push_descriptor(&descriptor)?;
            }
        }
        if let Some(extra) = extra_dynamic {
            let dynamic = extra().map_err(|error| RpcError::new(-32603, &brief(&error)))?;
            for tool in dynamic {
                if tool.name.is_empty() {
                    return Err(RpcError::new(
                        -32603,
                        "dynamic MCP tool name must not be empty",
                    ));
                }
                if !seen.insert(tool.name.clone()) {
                    return Err(RpcError::new(
                        -32603,
                        &format!("duplicate MCP tool name {:?}", tool.name),
                    ));
                }
                let descriptor =
                    tool_descriptor_parts(&tool.name, &tool.description, &tool.input_schema)
                        .map_err(|error| RpcError::new(-32603, &brief(&error)))?;
                push_descriptor(&descriptor)?;
            }
        }
        result.push_str("]}");
        Ok(result)
    }

    fn prepare(
        &self,
        params: Option<Bytes>,
        extra_dynamic: Option<&dyn Fn() -> Result<Vec<DynamicTool>>>,
        allowed: Option<&dyn Fn(&str) -> bool>,
    ) -> std::result::Result<(usize, String, Bytes), RpcError> {
        let params = fields::<2>(required_params(params)?, ["name", "arguments"])?;
        let name = required_string(params[0].clone(), "name")?;
        let static_tool = self.tools.iter().find(|tool| name == tool.name);
        let static_allowed = match (static_tool, allowed) {
            (Some(tool), Some(allow)) if allow(tool.name) => Some(tool),
            (Some(_), Some(_)) => None,
            (tool, None) => tool,
            (None, Some(_)) => None,
        };
        let faculty_index = if let Some(tool) = static_allowed {
            tool.index
        } else {
            let mut matched = None;
            for (index, faculty) in self.faculties.iter().enumerate() {
                let dynamic = faculty
                    .dynamic_tools()
                    .map_err(|error| RpcError::new(-32603, &brief(&error)))?;
                for tool in dynamic {
                    if tool.name == name {
                        if matched.replace((index, tool)).is_some() {
                            return Err(RpcError::new(
                                -32603,
                                &format!("duplicate MCP tool name {name:?}"),
                            ));
                        }
                    }
                }
            }
            if let Some(extra) = extra_dynamic {
                let dynamic = extra().map_err(|error| RpcError::new(-32603, &brief(&error)))?;
                for tool in dynamic {
                    if tool.name == name {
                        if matched.replace((0, tool)).is_some() {
                            return Err(RpcError::new(
                                -32603,
                                &format!("duplicate MCP tool name {name:?}"),
                            ));
                        }
                    }
                }
            }
            let Some((index, tool)) = matched else {
                return Err(RpcError::params("Unknown tool"));
            };
            let _ = tool_descriptor_parts(&tool.name, &tool.description, &tool.input_schema)
                .map_err(|error| RpcError::new(-32603, &brief(&error)))?;
            index
        };
        let arguments = params[1]
            .clone()
            .unwrap_or_else(|| Bytes::from(b"{}".to_vec()));
        if !is_object(&arguments) {
            return Err(RpcError::params("arguments must be an object"));
        }
        Ok((faculty_index, name, arguments))
    }

    fn result_budget(&self, id: &str) -> usize {
        self.limits.response_bytes.saturating_sub(id.len() + 64)
    }

    fn result(&self, id: &str, result: &str) -> Result<String> {
        result_response(self.limits, id, result)
    }

    fn error(&self, id: &str, code: i32, message: &str) -> Result<String> {
        error_response(self.limits, id, code, message)
    }
}

/// Native output from one finite invocation. The same handler, cancellation,
/// panic and encoded-size policy serves native callers and MCP transports.
/// Acceptance here is buffering only; it is not remote or model consumption.
pub struct NativeResult {
    pub parts: Vec<Part>,
    pub is_error: bool,
}

pub fn invoke_native(
    faculty: &dyn Faculty,
    name: &str,
    arguments: Bytes,
    budget: usize,
    cancelled: &AtomicBool,
) -> Result<NativeResult> {
    collect_native(budget, cancelled, |out| faculty.call(name, arguments, out))
}

fn collect_native(
    budget: usize,
    cancelled: &AtomicBool,
    handler: impl FnOnce(&mut Out<'_>) -> Result<()>,
) -> Result<NativeResult> {
    if budget < ERROR_RESERVE + 64 {
        bail!("native faculty output budget cannot hold its error reserve");
    }
    let mut parts = Vec::new();
    let mut encoded_bytes = 0;
    let content_budget = budget.saturating_sub(ERROR_RESERVE + 64);
    let mut rejected = false;
    let result = {
        let mut emit = |part: Part| {
            if rejected {
                bail!("MCP output emission previously failed");
            }
            if cancelled.load(Ordering::Relaxed) {
                bail!("MCP request was cancelled");
            }
            let separator = usize::from(!parts.is_empty());
            match encode_part(
                part.clone(),
                content_budget.saturating_sub(encoded_bytes + separator),
            ) {
                Ok(encoded) => {
                    encoded_bytes += encoded.len() + separator;
                    parts.push(part);
                    Ok(())
                }
                Err(error) => {
                    rejected = true;
                    Err(error)
                }
            }
        };
        // Some optional model/rendering libraries still expose panicking
        // loaders. Isolate an ordinary unwind to this call, retaining any
        // accepted output. This does not recover process aborts/OOM, undo
        // effects, repair backend state, or permit automatic retries.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if cancelled.load(Ordering::Relaxed) {
                bail!("MCP request was cancelled before invocation");
            }
            handler(&mut Out::new(&mut emit))
        }))
        .unwrap_or_else(|_| Err(anyhow!(
            "faculty handler panicked; output or side effects may already exist; the operation was not retried"
        )))
    };
    if let Err(error) = &result {
        if error.is::<InvalidArguments>() {
            return Err(result.expect_err("invalid argument result"));
        }
    }
    let failed = result.is_err() || rejected;
    if failed {
        let message = if rejected {
            "MCP output exceeded the response budget".to_owned()
        } else {
            brief(&result.expect_err("failed invocation"))
        };
        parts.push(Part::Text { text: message });
    }
    Ok(NativeResult {
        parts,
        is_error: failed,
    })
}

/// Run one validated tool call, bounding its encoded content to `budget`.
fn encode_native(
    result: Result<NativeResult>,
    budget: usize,
) -> std::result::Result<String, RpcError> {
    let result = result.map_err(|error| RpcError::params(&brief(&error)))?;
    let content = result
        .parts
        .into_iter()
        .map(|part| encode_part(part, budget).expect("native collector checked encoded extent"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(format!(
        "{{\"content\":[{content}],\"isError\":{}}}",
        result.is_error
    ))
}

fn result_response(limits: Limits, id: &str, result: &str) -> Result<String> {
    let response = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}");
    if response.len() > limits.response_bytes {
        bail!("MCP response exceeds the output budget");
    }
    Ok(response)
}

fn error_response(limits: Limits, id: &str, code: i32, message: &str) -> Result<String> {
    let message = quote(message);
    let response = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":{code},\"message\":{message}}}}}"
    );
    if response.len() > limits.response_bytes {
        bail!("MCP error response exceeds the output budget");
    }
    Ok(response)
}

fn read_frame(input: &mut impl BufRead, limit: usize) -> Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            if frame.is_empty() {
                return Ok(None);
            }
            bail!("MCP input ended before the newline delimiter");
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let length = newline.unwrap_or(available.len());
        // One trailing CR is allowed for a CRLF delimiter.
        if length > limit.saturating_add(1).saturating_sub(frame.len()) {
            bail!("MCP request exceeds {limit} bytes");
        }
        frame.extend_from_slice(&available[..length]);
        input.consume(length + usize::from(newline.is_some()));
        if newline.is_some() {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            if frame.len() > limit {
                bail!("MCP request exceeds {limit} bytes");
            }
            if frame.contains(&b'\r') {
                bail!("MCP stdio frame contains an embedded carriage return");
            }
            return Ok(Some(frame));
        }
    }
}

struct RpcError {
    code: i32,
    message: String,
}

impl RpcError {
    fn new(code: i32, message: &str) -> Self {
        Self {
            code,
            message: message.to_owned(),
        }
    }

    fn params(message: &str) -> Self {
        Self::new(-32602, message)
    }
}

#[derive(Default)]
struct Envelope {
    version: Option<Bytes>,
    id: Option<Bytes>,
    method: Option<Bytes>,
    params: Option<Bytes>,
    response: bool,
    duplicate: bool,
}

fn check_json_depth(bytes: &Bytes, depth_limit: usize) -> std::result::Result<(), RpcError> {
    let invalid = || RpcError::new(-32700, "Parse error");
    std::str::from_utf8(bytes.as_ref()).map_err(|_| invalid())?;
    let mut depth = 0_usize;
    let mut quoted = false;
    let mut escaped = false;
    // The scanner's recursive skipper is safe only after this non-recursive
    // bound. It ignores brackets inside strings, including escaped quotes.
    for byte in bytes.iter().copied() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > depth_limit {
                        return Err(RpcError::new(
                            -32700,
                            "JSON nesting exceeds the input limit",
                        ));
                    }
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    Ok(())
}

fn native_argument_budget(bytes: &Bytes, limits: Limits) -> Result<()> {
    if bytes.len() > limits.request_bytes || limits.json_depth == 0 || limits.json_depth > 64 {
        bail!("native faculty arguments exceed the input/depth budget");
    }
    check_json_depth(bytes, limits.json_depth).map_err(|error| invalid_arguments(&error.message))
}

fn envelope(mut bytes: Bytes, depth_limit: usize) -> std::result::Result<Envelope, RpcError> {
    let invalid = || RpcError::new(-32700, "Parse error");
    check_json_depth(&bytes, depth_limit)?;
    sc::skip_ws(&mut bytes);
    let raw = sc::take_value(&mut bytes).map_err(|_| invalid())?;
    sc::skip_ws(&mut bytes);
    if !bytes.is_empty() {
        return Err(invalid());
    }
    if !is_object(&raw) {
        return Err(RpcError::new(
            -32600,
            "Expected one JSON-RPC object; batches are unsupported",
        ));
    }
    sc::object(
        &mut raw.clone(),
        Envelope::default(),
        |mut envelope, key, value| {
            let key = key
                .view::<str>()
                .map_err(|_| sc::ScanError::Syntax("invalid key".into()))?;
            let slot = match key.as_ref() {
                "jsonrpc" => Some(&mut envelope.version),
                "id" => Some(&mut envelope.id),
                "method" => Some(&mut envelope.method),
                "params" => Some(&mut envelope.params),
                "result" | "error" => {
                    envelope.response = true;
                    None
                }
                _ => None,
            };
            if let Some(slot) = slot {
                envelope.duplicate |= slot.replace(sc::take_value(value)?).is_some();
            } else {
                sc::skip_value(value)?;
            }
            Ok(envelope)
        },
    )
    .map_err(|_| invalid())
}

fn is_object(value: &Bytes) -> bool {
    value.first() == Some(&b'{')
}

fn decoded(mut value: Bytes) -> std::result::Result<String, sc::ScanError> {
    let text = string(&mut value)?;
    if !value.is_empty() {
        return Err(sc::ScanError::Syntax("trailing string data".into()));
    }
    Ok(text.as_ref().to_owned())
}

fn request_id(value: Bytes) -> Result<String> {
    if value.first() == Some(&b'"') {
        decoded(value.clone())?;
    } else {
        let mut number = value.clone();
        sc::parse_number(&mut number)?;
        if !number.is_empty() || value.iter().any(|byte| matches!(*byte, b'.' | b'e' | b'E')) {
            bail!("MCP IDs must be strings or integers");
        }
    }
    // Echo the raw, already-validated spelling; never round integer IDs through
    // floating point or truncate them to a machine-sized integer.
    Ok(std::str::from_utf8(value.as_ref())?.to_owned())
}

fn required_params(params: Option<Bytes>) -> std::result::Result<Bytes, RpcError> {
    params.ok_or_else(|| RpcError::params("params are required"))
}

fn required_string(value: Option<Bytes>, name: &str) -> std::result::Result<String, RpcError> {
    value
        .and_then(|value| decoded(value).ok())
        .ok_or_else(|| RpcError::params(&format!("{name} must be a string")))
}

/// Project only the requested fields; unknown protocol extensions are skipped.
fn fields<const N: usize>(
    mut bytes: Bytes,
    names: [&str; N],
) -> std::result::Result<[Option<Bytes>; N], RpcError> {
    sc::object(
        &mut bytes,
        std::array::from_fn(|_| None),
        |mut fields, key, value| {
            let key = key
                .view::<str>()
                .map_err(|_| sc::ScanError::Syntax("invalid key".into()))?;
            if let Some(index) = names.iter().position(|name| *name == key.as_ref()) {
                if fields[index].replace(sc::take_value(value)?).is_some() {
                    return Err(sc::ScanError::Syntax("duplicate parameter".into()));
                }
            } else {
                sc::skip_value(value)?;
            }
            Ok(fields)
        },
    )
    .map_err(|_| RpcError::params("Expected an object without duplicate parameters"))
}

fn tool_descriptor(tool: &Tool, input_schema: &str) -> Result<String> {
    tool_descriptor_parts(tool.name, tool.description, input_schema)
}

fn tool_descriptor_parts(name: &str, description: &str, input_schema: &str) -> Result<String> {
    let schema: serde_json::Value = serde_json::from_str(input_schema)
        .map_err(|error| anyhow!("invalid input schema for MCP tool {name:?}: {error}"))?;
    if !schema.is_object()
        || schema.get("type").and_then(serde_json::Value::as_str) != Some("object")
    {
        bail!("input schema for MCP tool {name:?} must declare type object");
    }
    // Compact at registration, not on every tools/list. Literal newlines in a
    // readable schema must never introduce extra newline-delimited wire frames.
    Ok(serde_json::to_string(&serde_json::json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
    }))?)
}

fn quoted_len(value: &str) -> usize {
    value.bytes().fold(2_usize, |length, byte| {
        length.saturating_add(match byte {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 2,
            0..=0x1f => 6,
            _ => 1,
        })
    })
}

fn encode_part(part: Part, budget: usize) -> Result<String> {
    match part {
        Part::Text { text } => {
            if quoted_len(&text).saturating_add(23) > budget {
                bail!("MCP text output exceeds the response budget");
            }
            Ok(format!("{{\"type\":\"text\",\"text\":{}}}", quote(&text)))
        }
        // MCP content has no kind for a note, so it is labelled text the
        // caller sees beside the answer.
        Part::Note { text } => encode_part(
            Part::Text {
                text: crate::out::labelled_note(&text),
            },
            budget,
        ),
        Part::Image { bytes, mime_type } => encode_media("image", bytes, mime_type, budget),
        Part::Audio { bytes, mime_type } => encode_media("audio", bytes, mime_type, budget),
        Part::Blob {
            bytes,
            mime_type,
            uri,
        } => {
            let encoded_len = bytes
                .len()
                .checked_add(2)
                .and_then(|length| (length / 3).checked_mul(4))
                .ok_or_else(|| anyhow!("MCP blob length overflow"))?;
            let overhead = r#"{"type":"resource","resource":{"uri":,"mimeType":,"blob":""}}"#.len();
            if encoded_len
                .saturating_add(quoted_len(&uri))
                .saturating_add(quoted_len(&mime_type))
                .saturating_add(overhead)
                > budget
            {
                bail!("MCP blob output exceeds the response budget");
            }
            let data = base64::engine::general_purpose::STANDARD.encode(bytes.as_ref());
            Ok(format!(
                "{{\"type\":\"resource\",\"resource\":{{\"uri\":{},\"mimeType\":{},\"blob\":\"{data}\"}}}}",
                quote(&uri),
                quote(&mime_type),
            ))
        }
    }
}

fn encode_media(kind: &str, bytes: Bytes, mime_type: String, budget: usize) -> Result<String> {
    let encoded_len = bytes
        .len()
        .checked_add(2)
        .and_then(|length| (length / 3).checked_mul(4))
        .ok_or_else(|| anyhow!("MCP media length overflow"))?;
    if encoded_len
        .saturating_add(quoted_len(&mime_type))
        .saturating_add(43)
        > budget
    {
        bail!("MCP media output exceeds the response budget");
    }
    let data = base64::engine::general_purpose::STANDARD.encode(bytes.as_ref());
    Ok(format!(
        "{{\"type\":\"{kind}\",\"data\":\"{data}\",\"mimeType\":{}}}",
        quote(&mime_type)
    ))
}

fn brief(error: &anyhow::Error) -> String {
    struct Truncated(String);
    impl std::fmt::Write for Truncated {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            let remaining = 256_usize.saturating_sub(self.0.len());
            let mut end = remaining.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.0.push_str(&text[..end]);
            if end < text.len() {
                Err(std::fmt::Error)
            } else {
                Ok(())
            }
        }
    }
    let mut message = Truncated(String::new());
    let _ = write!(&mut message, "{error:#}");
    message.0
}

#[cfg(test)]
mod native_tests {
    use super::*;

    #[test]
    fn native_arguments_use_the_existing_nonrecursive_depth_bound() {
        let deep = Bytes::from(format!("{}0{}", "[".repeat(65), "]".repeat(65)).into_bytes());
        assert!(native_argument_budget(&deep, Limits::default()).is_err());
        let quoted = Bytes::from(br#"{"text":"[[[[\\\"{ not nesting"}"#.to_vec());
        native_argument_budget(&quoted, Limits::default()).unwrap();
    }

    struct Ordered;
    impl Faculty for Ordered {
        fn tools(&self) -> &[Tool] {
            &[]
        }
        fn call(&self, _: &str, _: Bytes, out: &mut Out<'_>) -> Result<()> {
            out.text("first")?;
            out.note("second")?;
            bail!("third: operation failed")
        }
    }

    #[test]
    fn native_invocation_preserves_part_order_and_operation_failure() {
        let result = invoke_native(
            &Ordered,
            "test",
            Bytes::from(b"{}".to_vec()),
            4096,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(result.is_error);
        assert_eq!(
            result.parts,
            vec![
                Part::Text {
                    text: "first".to_owned()
                },
                Part::Note {
                    text: "second".to_owned()
                },
                Part::Text {
                    text: "third: operation failed".to_owned()
                },
            ]
        );
    }

    #[test]
    fn native_invocation_cancellation_precedes_handler_side_effects() {
        struct MustNotRun;
        impl Faculty for MustNotRun {
            fn tools(&self) -> &[Tool] {
                &[]
            }
            fn call(&self, _: &str, _: Bytes, _: &mut Out<'_>) -> Result<()> {
                panic!("handler ran")
            }
        }
        let result = invoke_native(
            &MustNotRun,
            "test",
            Bytes::from(b"{}".to_vec()),
            4096,
            &AtomicBool::new(true),
        )
        .unwrap();
        assert!(result.is_error);
        assert_eq!(
            result.parts,
            vec![Part::Text {
                text: "MCP request was cancelled before invocation".to_owned()
            }]
        );
    }

    #[test]
    fn dynamic_tools_appear_update_and_disappear_live_on_one_session() {
        const STATIC: &[Tool] = &[Tool {
            name: "static_ping",
            description: "Built-in ping",
            input_schema: r#"{"type":"object","additionalProperties":false}"#,
        }];
        struct LiveFaculty {
            dynamic: Mutex<Vec<DynamicTool>>,
        }
        impl Faculty for LiveFaculty {
            fn tools(&self) -> &[Tool] {
                STATIC
            }
            fn dynamic_tools(&self) -> Result<Vec<DynamicTool>> {
                Ok(self.dynamic.lock().unwrap().clone())
            }
            fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
                let text = std::str::from_utf8(arguments.as_ref())?;
                out.text(format!("{name}:{text}"))
            }
        }
        let faculty = LiveFaculty {
            dynamic: Mutex::new(Vec::new()),
        };
        let mut server = Server::new(&[&faculty]).unwrap();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        server
            .dispatch(Bytes::from(init.as_bytes().to_vec()))
            .unwrap();
        server
            .dispatch(Bytes::from(
                br#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#.to_vec(),
            ))
            .unwrap();

        let rpc = |server: &mut Server<'_>, req: &str| -> serde_json::Value {
            let reply = server
                .dispatch(Bytes::from(req.as_bytes().to_vec()))
                .unwrap()
                .unwrap();
            serde_json::from_str(&reply).unwrap()
        };

        // 1. Initially only static tool is listed; dynamic tool is unknown.
        let list0 = rpc(
            &mut server,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        );
        let names0: Vec<&str> = list0["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names0, vec!["static_ping"]);
        let miss = rpc(
            &mut server,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"goals_list","arguments":{}}}"#,
        );
        assert_eq!(miss["error"]["code"], -32602);

        // 2. Add dynamic tool live on the same session: appears in tools/list and executes.
        faculty.dynamic.lock().unwrap().push(DynamicTool {
            name: "goals_list".to_owned(),
            description: "Loaded v1".to_owned(),
            input_schema: r#"{"type":"object","properties":{"all":{"type":"boolean"}},"additionalProperties":false}"#.to_owned(),
        });
        let list1 = rpc(
            &mut server,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}}"#,
        );
        let tools1 = list1["result"]["tools"].as_array().unwrap();
        assert_eq!(tools1.len(), 2);
        assert_eq!(tools1[1]["name"], "goals_list");
        assert_eq!(tools1[1]["description"], "Loaded v1");
        let call1 = rpc(
            &mut server,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"goals_list","arguments":{"all":true}}}"#,
        );
        assert_eq!(call1["result"]["isError"], false);
        assert_eq!(
            call1["result"]["content"][0]["text"],
            r#"goals_list:{"all":true}"#
        );

        // 3. Duplicate with static tool is rejected cleanly, never silently shadows.
        faculty.dynamic.lock().unwrap().push(DynamicTool {
            name: "static_ping".to_owned(),
            description: "Shadow attempt".to_owned(),
            input_schema: r#"{"type":"object"}"#.to_owned(),
        });
        let dup = rpc(
            &mut server,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/list","params":{}}"#,
        );
        assert_eq!(dup["error"]["code"], -32603);
        assert!(dup["error"]["message"]
            .as_str()
            .unwrap()
            .contains("duplicate"));

        // 4. Remove all dynamic tools: disappears from tools/list AND tools/call is refused.
        faculty.dynamic.lock().unwrap().clear();
        let list2 = rpc(
            &mut server,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/list","params":{}}"#,
        );
        let names2: Vec<&str> = list2["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names2, vec!["static_ping"]);
        let gone = rpc(
            &mut server,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"goals_list","arguments":{}}}"#,
        );
        assert_eq!(gone["error"]["code"], -32602);
    }
}
