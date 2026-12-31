//! Explicit resident Archive MCP adapter. No CLI, environment persona or host input paths.
use super::{parse_tai_timestamp, ImportSource};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;
use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub struct Archive {
    operations: super::Archive,
    files: crate::files::operations::Files,
}
impl Archive {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            operations: super::Archive::with_storage(storage.clone()),
            files: crate::files::operations::Files::with_storage(storage),
        }
    }
}
const TOOLS:&[Tool]=&[
    Tool { name: "archive_import", description: "Import one immutable source in any of eight formats, publishing only after complete projection. The source is exactly one of a Files file_id, an absolute path on the host the MCP server runs on (read with the server process's permissions, which are a capability, not authority: pass only paths the user or task authorizes, and workspace selection authorizes none), or a literal content string. source_name is provenance only, never a file to open. Attachments take a file_id or path each; ChatGPT attachment keys are logical export filenames, Gemini keys exact pointer strings; other formats use embedded assets. Missing external references stay unresolved; never follows references inside the source to host files or networks.", input_schema:r#"{"type":"object","properties":{"source":{"type":"string","enum":["agy","chatgpt","claude-code","claude-web","codex","codex-cloud","copilot","gemini"],"default":"claude-code"},"source_name":{"type":"string"},"file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$","description":"Exact 32-hex Files entity ID or single-file import ID of the export."},"path":{"type":"string","description":"Absolute path of the export on the MCP server's host."},"content":{"type":"string","description":"Literal export text, for small sources."},"attachments":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string"},"file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"},"path":{"type":"string"}},"required":["name"],"oneOf":[{"required":["file_id"]},{"required":["path"]}],"additionalProperties":false}}},"required":["source_name"],"additionalProperties":false}"# },
    Tool { name: "archive_list", description: "List selected recent source projection summaries from one frozen Archive view, or with library the files a source's library holds, by conversation and then time. Snippets of content a recorded safety-classifier stop followed are withheld as in archive_show; reader_provider declares the reading model's provider (anthropic, google or openai; advisory).", input_schema:r#"{"type":"object","properties":{"reader_provider":{"type":"string"},"limit":{"type":"integer","minimum":0,"default":50,"description":"Maximum entries to show (default 50; 0 means unlimited)."},"library":{"type":"boolean","default":false}},"additionalProperties":false}"# },
    Tool { name: "archive_show", description: "Inspect one exact projection's text, provenance and held-fact metadata, by projection (receipt) id prefix, one node by the id a search hit leads with, or one library file by its whole id. Media rows identify resident blobs or unresolved external pointers; this diagnostic does not claim to render media. Content a recorded safety-classifier stop followed is withheld and named in its place, for a reader of the stopped provider or one that declares none; reader_provider (anthropic, google or openai; any other value counts as none) is the caller's own advisory declaration, and another provider's reader gets the content after a note; force prints it.", input_schema:r#"{"type":"object","properties":{"reader_provider":{"type":"string"},"id":{"type":"string"},"force":{"type":"boolean","default":false}},"required":["id"],"additionalProperties":false}"# },
    Tool { name: "archive_thread", description: "Inspect the full canonical ancestor DAG of one projection (receipt) id prefix, or of one node by the id a search hit leads with, or of a conversation's newest held leaf by its source locator (session/<id>, which leaves subagent threads out, or thread/<id>), or where a native zooid's history ends (zooid/<name>), named in a first line; exceeding limit is an error so no fork is hidden. tail shows only the newest N ancestors (fewest steps back, ties by id), in reading order, and says whether older ones exist; limit does not apply to it. compact shows the newest records compactly within max_bytes (default 32768, at least 1024): text as said (long text cut, with its size), a tool call as its name and the start of its arguments, a tool result or other long body as its node and byte count (archive_show reads it), reasoning left out; the walk stops at the cap and names the next node back to go on from. Content a recorded safety-classifier stop followed is withheld and named in its place, for a reader of the stopped provider or one that declares none; reader_provider (anthropic, google or openai; any other value counts as none) is the caller's own advisory declaration, and another provider's reader gets the content after a note; force prints it.", input_schema:r#"{"type":"object","properties":{"reader_provider":{"type":"string"},"id":{"type":"string"},"limit":{"type":"integer","minimum":1,"default":100},"tail":{"type":"integer","minimum":1},"compact":{"type":"boolean","default":false},"max_bytes":{"type":"integer","minimum":1024},"force":{"type":"boolean","default":false}},"required":["id"],"additionalProperties":false}"# },
    Tool { name: "archive_search", description: "Search canonical node text with exact portable BM25. The query is literal, including @ prefixes. Snippets of content a recorded safety-classifier stop followed are withheld as in archive_show; reader_provider declares the reading model's provider (anthropic, google or openai; advisory).", input_schema:r#"{"type":"object","properties":{"reader_provider":{"type":"string"},"text":{"type":"string"},"limit":{"type":"integer","minimum":0,"default":50,"description":"Maximum matching nodes to show (default 50; 0 means unlimited)."}},"required":["text"],"additionalProperties":false}"# },
    Tool { name: "archive_index", description: "Maintain exact accelerated-Succinct and portable BM25 derived indexes without authoring new source events.", input_schema:r#"{"type":"object","properties":{},"additionalProperties":false}"# },
    Tool { name: "archive_replay_start", description: "Start or reset this explicit persona's exact Archive replay cursor at the supplied Gregorian TAI timestamp.", input_schema:r#"{"type":"object","properties":{"persona":{"type":"string"},"from":{"type":"string"}},"required":["persona","from"],"additionalProperties":false}"# },
    Tool { name: "archive_replay_stop", description: "Stop this explicit persona's Archive replay cursor.", input_schema:r#"{"type":"object","properties":{"persona":{"type":"string"}},"required":["persona"],"additionalProperties":false}"# },
    Tool { name: "archive_replay", description: "Deliver the next canonical block batch then advance its exact block cursor only after output acceptance. Equal timestamps may split safely. Media stays diagnostic metadata, not synthesized content. Content a recorded safety-classifier stop followed is withheld and named in its place, for a reader of the stopped provider or one that declares none; reader_provider (anthropic, google or openai; any other value counts as none) is the caller's own advisory declaration, and another provider's reader gets the content after a note; force prints it.", input_schema:r#"{"type":"object","properties":{"reader_provider":{"type":"string"},"persona":{"type":"string"},"limit":{"type":"integer","minimum":1,"default":20},"with_tools":{"type":"boolean","default":false},"force":{"type":"boolean","default":false}},"required":["persona"],"additionalProperties":false}"# },
];
fn fifty() -> usize {
    50
}
fn hundred() -> usize {
    100
}
fn twenty() -> usize {
    20
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
enum Source {
    Agy,
    #[serde(rename = "chatgpt")]
    ChatGpt,
    #[default]
    ClaudeCode,
    ClaudeWeb,
    Codex,
    CodexCloud,
    Copilot,
    Gemini,
}
impl From<Source> for ImportSource {
    fn from(source: Source) -> Self {
        match source {
            Source::Agy => Self::Agy,
            Source::ChatGpt => Self::ChatGpt,
            Source::ClaudeCode => Self::ClaudeCode,
            Source::ClaudeWeb => Self::ClaudeWeb,
            Source::Codex => Self::Codex,
            Source::CodexCloud => Self::CodexCloud,
            Source::Copilot => Self::Copilot,
            Source::Gemini => Self::Gemini,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    name: String,
    file_id: Option<String>,
    path: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    #[serde(default)]
    source: Source,
    source_name: String,
    file_id: Option<String>,
    path: Option<String>,
    content: Option<String>,
    #[serde(default, deserialize_with = "crate::mcp::object::vec")]
    attachments: Vec<Attachment>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limit {
    #[serde(default = "fifty")]
    limit: usize,
    #[serde(default)]
    library: bool,
    #[serde(default)]
    reader_provider: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    id: String,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    reader_provider: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Thread {
    id: String,
    #[serde(default = "hundred")]
    limit: usize,
    #[serde(default)]
    tail: Option<usize>,
    #[serde(default)]
    compact: bool,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    reader_provider: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    text: String,
    #[serde(default = "fifty")]
    limit: usize,
    #[serde(default)]
    reader_provider: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    persona: String,
    from: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Persona {
    persona: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replay {
    persona: String,
    #[serde(default = "twenty")]
    limit: usize,
    #[serde(default)]
    with_tools: bool,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    reader_provider: Option<String>,
}
/// A read as the request states it; nothing comes from the environment.
fn reading(force: bool, provider: &Option<String>) -> super::Reading<'_> {
    super::Reading {
        force,
        provider: provider.as_deref(),
    }
}
fn valid_persona(persona: &str) -> Result<()> {
    if persona.trim().is_empty() {
        return Err(invalid_arguments("persona must be nonempty"));
    }
    Ok(())
}
impl Faculty for Archive {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::blockdag::DEFAULT_SCOPE_ID]
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "archive_import" => {
                let a: Import = decode_arguments(arguments)?;
                if a.source_name.trim().is_empty() || a.source_name.contains('\0') {
                    return Err(invalid_arguments(
                        "source_name must be nonempty and contain no NUL",
                    ));
                }
                // The export and its attachments share one budget.
                let mut budget = crate::mcp::input::InputBudget::per_call();
                let bytes = match crate::mcp::input::exactly_one([
                    ("file_id", a.file_id.as_deref()),
                    ("path", a.path.as_deref()),
                    ("content", a.content.as_deref()),
                ])? {
                    ("file_id", id) => budget.file_id(&self.files, id)?,
                    ("path", path) => budget.host_file(path)?,
                    (_, content) => Bytes::from(content.to_owned()),
                };
                let source: ImportSource = a.source.into();
                if !a.attachments.is_empty()
                    && !matches!(source, ImportSource::ChatGpt | ImportSource::Gemini)
                {
                    return Err(invalid_arguments("attachment maps are supported for ChatGPT and Gemini; other formats use embedded assets"));
                }
                let mut attachments = BTreeMap::new();
                for a in a.attachments {
                    if a.name.is_empty() || a.name.contains('\0') {
                        return Err(invalid_arguments(
                            "attachment name must be nonempty and contain no NUL",
                        ));
                    }
                    let bytes =
                        budget.reference(&self.files, a.file_id.as_deref(), a.path.as_deref())?;
                    if attachments.insert(a.name, bytes).is_some() {
                        return Err(invalid_arguments("duplicate attachment name"));
                    }
                }
                self.operations
                    .import(source, &a.source_name, bytes, &attachments)?
                    .write(out)
            }
            "archive_list" => {
                let a: Limit = decode_arguments(arguments)?;
                if a.library {
                    return self.operations.list_library(a.limit, out);
                }
                self.operations
                    .list(a.limit, reading(false, &a.reader_provider), out)
            }
            "archive_show" => {
                let a: Show = decode_arguments(arguments)?;
                self.operations
                    .show(&a.id, reading(a.force, &a.reader_provider), out)
            }
            "archive_thread" => {
                let a: Thread = decode_arguments(arguments)?;
                if a.limit == 0 {
                    return Err(invalid_arguments("thread limit must be at least 1"));
                }
                if a.tail == Some(0) {
                    return Err(invalid_arguments("thread tail must be at least 1"));
                }
                if a.compact {
                    if a.tail.is_some() {
                        return Err(invalid_arguments(
                            "a compact thread walks to its byte cap; tail does not apply",
                        ));
                    }
                    return self.operations.thread_compact(
                        &a.id,
                        a.max_bytes
                            .unwrap_or(super::operations::compact::DEFAULT_MAX_BYTES),
                        reading(a.force, &a.reader_provider),
                        out,
                    );
                }
                if a.max_bytes.is_some() {
                    return Err(invalid_arguments(
                        "max_bytes applies only to a compact thread",
                    ));
                }
                self.operations.thread(
                    &a.id,
                    a.limit,
                    a.tail,
                    reading(a.force, &a.reader_provider),
                    out,
                )
            }
            "archive_search" => {
                let a: Search = decode_arguments(arguments)?;
                self.operations
                    .search(&a.text, a.limit, reading(false, &a.reader_provider), out)
            }
            "archive_index" => {
                let _: Empty = decode_arguments(arguments)?;
                self.operations.index(out)
            }
            "archive_replay_start" => {
                let a: Start = decode_arguments(arguments)?;
                valid_persona(&a.persona)?;
                let from = parse_tai_timestamp(&a.from).map_err(invalid_arguments)?;
                self.operations.replay_start(&a.persona, from)?;
                out.line(format!(
                    "replay started at {} (persona {})",
                    a.from, a.persona
                ))
            }
            "archive_replay_stop" => {
                let a: Persona = decode_arguments(arguments)?;
                valid_persona(&a.persona)?;
                self.operations.replay_stop(&a.persona)?;
                out.line(format!("replay stopped (persona {})", a.persona))
            }
            "archive_replay" => {
                let a: Replay = decode_arguments(arguments)?;
                valid_persona(&a.persona)?;
                if a.limit == 0 {
                    return Err(invalid_arguments("replay limit must be at least 1"));
                }
                self.operations.replay(
                    &a.persona,
                    a.limit,
                    a.with_tools,
                    reading(a.force, &a.reader_provider),
                    out,
                )
            }
            _ => bail!("unknown Archive MCP tool {name:?}"),
        }
    }
}
