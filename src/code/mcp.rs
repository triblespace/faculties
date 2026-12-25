//! Explicit finite Code MCP adapter.
//!
//! Prose is literal here: no `@file`, no `@-`, no ambient `PERSONA` fallback,
//! and no CLI subprocess. Every tool answers from the same operations the CLI
//! uses, and every read renders the same provenance footer, because an answer
//! that cannot say which revisions it is true at is the failure this faculty
//! exists to prevent — through any frontend.

use std::path::PathBuf;

use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;

use super::arch::{render_arch, ArchRequest, ArchRule};
use super::index::Tier;
use super::operations::{Code as Operations, Filter, IngestOptions, Revision};
use super::render;
use super::share::{LineRange, ShareRequest};
use super::upward::{render_structure, StructureRequest};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;

pub struct Code {
    operations: Operations,
    discord: crate::discord::Discord,
}

impl Code {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }

    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            discord: crate::discord::Discord::with_storage(storage.clone()),
            operations: Operations::with_storage(storage),
        }
    }
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "code_git_import",
        description: "Import all reachable Code scans and ordered Git parent links from one full local ref. Marks only the tip (refs/heads/main as main). Writes to Code, never changes the checkout. Refuses shallow history.",
        input_schema: r#"{"type":"object","properties":{"repository":{"type":"string","description":"Authorized working copy root on the MCP server's host."},"reference":{"type":"string","description":"Full reference such as refs/heads/main."}},"required":["repository","reference"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_history",
        description: "Trace one exact Rust declaration name across all ancestors of one imported Git revision from Code alone. Reports placements and ordered parents. Versions inferred by unique file/name/kind or a single equal-body candidate version elsewhere. No proof of origin, renames, scope or binding continuity.",
        input_schema: r#"{"type":"object","properties":{"name":{"type":"string","minLength":1},"repo":{"type":"string"},"at":{"type":"string","description":"One revision, e.g. repo@ref:main or repo@commit."}},"required":["name","at"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_ingest",
        description: "Catalogue one or more git working copies into the Code collection. Git is the walker, so ignore rules, submodules and target directories come from it. Re-ingesting an unchanged tree parses nothing and writes nothing; an uncommitted tree is catalogued under a content digest of itself. Does not build a search index.",
        input_schema: r#"{"type":"object","properties":{"dirs":{"type":"array","items":{"type":"string"},"description":"Repository root paths."},"commit":{"type":"string","description":"Read this revision from git objects instead of the working tree."},"refs":{"type":"array","items":{"type":"string"},"description":"Mark the scan as catalogued for these refs, e.g. main or lane/x. An annotation: the same commit under two refs is one scan with two marks. The default view is the scan most recently marked main."},"dry_run":{"type":"boolean","description":"Report what would be read without writing anything."}},"required":["dirs"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_find",
        description: "Where a name is DEFINED. An absence is an affirmative verdict carrying the number of units it is absent from and the revisions it was checked at, plus exactly-queried name-similar declarations that are labelled as NOT answers. Never uses a lexical index, because a lexical index cannot represent absence.",
        input_schema: r#"{"type":"object","properties":{"name":{"type":"string","description":"Exact declaration name."},"kind":{"type":"string"},"repo":{"type":"string"},"at":{"type":"string","description":"Revisions to answer at: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>. Default: the scan most recently marked main per repository, else its newest scan (the answer says which)."}},"required":["name"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_uses",
        description: "Which declarations syntactically NAME an identifier, including paths recovered from inside macro token streams. Accepts a full '::'-joined path such as burn::train. Mentions are UNRESOLVED and positionless, so a common identifier returns a spread line and that caveat rather than a settled answer. Zero rows is the answer, not an empty result.",
        input_schema: r#"{"type":"object","properties":{"identifier":{"type":"string"},"imports":{"type":"boolean","description":"Instead count the units whose 'use' paths start with this root."},"kind":{"type":"string"},"repo":{"type":"string"},"at":{"type":"string","description":"Revisions to answer at: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>. Default: the scan most recently marked main per repository, else its newest scan (the answer says which)."}},"required":["identifier"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_definition",
        description: "Go to definition at one source position in ONE catalogued revision (repo, at). Reads the stored file text, binds the spelling with syntactic Rust 2018 path rules (module items, use/alias/re-export, crate/self/super, local scopes), and prints the declaration's exact range, the import steps, and the catalogue item. Not compiler-checked: methods, macro bodies, associated items and other crates are reported UNRESOLVED with the reason.",
        input_schema: r#"{"type":"object","properties":{"file":{"type":"string","description":"Repo-relative file path, as code_find prints it (not a path on any host)."},"line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1,"description":"1-based, in characters."},"repo":{"type":"string"},"at":{"type":"string"}},"required":["file","line","column"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_references",
        description: "Find references to the declaration the occurrence at one source position binds to, in the same single revision: exact ranges with role and enclosing declaration. The same spelling that binds elsewhere or not at all (methods, macro tokens, locals) is listed separately by reason, with the units searched as denominator. Syntactic, not compiler-checked.",
        input_schema: r#"{"type":"object","properties":{"file":{"type":"string","description":"Repo-relative file path, as code_find prints it (not a path on any host)."},"line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1,"description":"1-based, in characters."},"repo":{"type":"string"},"at":{"type":"string"},"limit":{"type":"integer","minimum":1}},"required":["file","line","column"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_show",
        description: "Everything the catalogue holds about one declaration, selected by item id prefix or by name, including every location in the selected revisions. Byte-identical code in two files is ONE item with two placements.",
        input_schema: r#"{"type":"object","properties":{"selector":{"type":"string"},"kind":{"type":"string"},"repo":{"type":"string"},"at":{"type":"string","description":"Same revision selector as code_find, e.g. repo@commit."},"source":{"type":"boolean","description":"Include the declaration's source lines."}},"required":["selector"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_share",
        description: "Post one declaration's exact source, as the catalogue holds it, to a Discord channel as the workspace's Secrets-backed bot, so the source never passes through the caller: pass a reference (selector, optional at/repo/file/kind and line range), never the text. The header names the path, the line range and the exact revision. Up to Discord's 2000 characters it is a fenced code block, longer (or containing a fence) it is an attachment of the exact bytes; nothing is truncated and nobody is pinged. An unknown selector, more than one matching placement (listed), or lines outside the declaration refuse before anything is sent. The message is stored as an ordinary Discord observation. An uncertain send must not be retried automatically.",
        input_schema: r#"{"type":"object","properties":{"selector":{"type":"string","description":"Item id prefix (at least 4 hex digits) or exact declaration name."},"channel_id":{"type":"string","pattern":"^[1-9][0-9]{0,19}$","description":"Discord channel id."},"lines":{"type":"string","pattern":"^[0-9]+(-[0-9]+)?$","description":"Optional file lines A-B (or A), inside the declaration's span."},"reply_to":{"type":"string","pattern":"^[1-9][0-9]{0,19}$","description":"Optional Discord message id to reply to, stored in this channel (as discord_read shows it)."},"note":{"type":"string","maxLength":1000,"description":"Optional literal prose posted above the code."},"file":{"type":"string","description":"Only a placement in exactly this repo-relative file, as code_find prints it (not a path on any host)."},"kind":{"type":"string"},"repo":{"type":"string"},"at":{"type":"string","description":"Revisions to answer at: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>. Default: the scan most recently marked main per repository, else its newest scan (the answer says which)."},"dry_run":{"type":"boolean","description":"Resolve and report what would be posted, without the bytes; send nothing."}},"required":["selector","channel_id"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_dup",
        description: "Code that exists in more than one place, as a self-join on the placement relation. These are EXACT duplicates; near-duplicates are out of scope. Exactness is the normalized token stream, which under rust-syn-v1 includes `///` doc comments, so two identical bodies are separate items when only one is documented and the reported count is a floor.",
        input_schema: r#"{"type":"object","properties":{"min_lines":{"type":"integer","description":"Ignore duplicates shorter than this many lines."},"cross_repo":{"type":"boolean","description":"Only duplication that crosses a repository boundary."},"repo":{"type":"string"},"at":{"type":"string","description":"Revisions to answer at: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>. Default: the scan most recently marked main per repository, else its newest scan (the answer says which)."}},"additionalProperties":false}"#,
    },
    Tool {
        name: "code_stats",
        description: "What the catalogue holds per revision: units, placements, parse failures and declaration kinds.",
        input_schema: r#"{"type":"object","properties":{"repo":{"type":"string"},"at":{"type":"string","description":"Revisions to answer at: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>. Default: the scan most recently marked main per repository, else its newest scan (the answer says which)."}},"additionalProperties":false}"#,
    },
    Tool {
        name: "code_index",
        description: "Build or refresh the two lexical covers over declaration prose and declaration tokens. The only Code operation that maintains a search index; ingest and reads never do.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "code_search",
        description: "The capability question: what do we already have that is about this? Ranks FILES rather than declarations and attaches derived evidence — the rarest 'use' roots of each file by corpus frequency, and the overlap with the top hit. Lexical: it cannot answer whether something is absent.",
        input_schema: r#"{"type":"object","properties":{"query":{"type":"string"},"top":{"type":"integer"},"in":{"type":"string","enum":["docs","text","both"],"description":"Rank over declaration prose, declaration tokens, or both."},"kind":{"type":"string"},"repo":{"type":"string"},"at":{"type":"string","description":"Revisions to answer at: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>. Default: the scan most recently marked main per repository, else its newest scan (the answer says which)."}},"required":["query"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_candidates",
        description: "Explore declaration candidates from existing lexical indexes and shared unresolved mentions. Returns independent reasons and source spans, not equivalence or substitution verdicts. Exact placements remain separate. Scope applies before top, which limits EACH channel; their union has at most twice top items.",
        input_schema: r#"{"type":"object","properties":{"item":{"type":"string","description":"Exact opaque Code item ID."},"top":{"type":"integer","minimum":0},"source":{"type":"boolean"},"kind":{"type":"string"},"repo":{"type":"string"},"at":{"type":"string","description":"Revisions to answer at: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>. Default: the scan most recently marked main per repository, else its newest scan (the answer says which)."}},"required":["item"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_blame",
        description: "Ask git which commits added or removed an occurrence of an identifier. The deliberate seam between the catalogue and history: git shows the diff, so unlike a difference between two scans it cannot misread a rename-with-edit as a removal.",
        input_schema: r#"{"type":"object","properties":{"identifier":{"type":"string"},"dirs":{"type":"array","items":{"type":"string"},"description":"Repository root paths to search."},"limit":{"type":"integer"}},"required":["identifier","dirs"],"additionalProperties":false}"#,
    },
    Tool {
        name: "code_structure",
        description: "Upward-compile ONE catalogued revision via stratified Avalanche rules: trace direct and transitive field/alias type containment (`holds`, e.g. [\"BTreeMap\",\"BTreeSet\"]) and/or derive a Mermaid UML classDiagram (`uml: true`). Reports exact rust-syn-v2 and rust-nav-v1 coverage denominators and refuses `holds` on v1-only scans rather than claiming zero hits.",
        input_schema: r#"{"type":"object","properties":{"holds":{"type":"array","items":{"type":"string"},"description":"Target type names to trace directly and transitively through struct/enum/union fields and type aliases."},"path_prefix":{"type":"string","description":"Optional repo-relative path prefix restricting displayed hits and UML edges."},"uml":{"type":"boolean","description":"Include a Mermaid classDiagram of derived UML composition and use edges."},"limit":{"type":"integer","minimum":0,"description":"Maximum UML edges per relation (default 200; 0 means unlimited)."},"repo":{"type":"string"},"at":{"type":"string","description":"Single revision to inspect: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>."}},"additionalProperties":false}"#,
    },
    Tool {
        name: "code_arch",
        description: "Check compiler-backed architecture boundary rules over ONE catalogued revision via stratified positive Avalanche rules: e.g. only importer modules may use `serde_json`, or only MCP modules may use `axum`. Uses rustc-v1 canonical external crate identities (immune to `--extern` / `use ... as ...` renames, `pub use` re-exports, and same-named local modules), separates direct uses from transitive calls through disallowed code (stopping at allowed boundary modules), refuses scans with no rustc-v1 mark, reports uncovered Rust units explicitly as unknown, and optionally emits a Lean 4 certificate module (`lean_certificate: true`) checkable by `CodeArchCert.lean`.",
        input_schema: r#"{"type":"object","properties":{"rules":{"type":"array","minItems":1,"items":{"type":"object","properties":{"crate":{"type":"string","minLength":1,"description":"Canonical external crate name (e.g. serde_json, axum)."},"symbol_prefix":{"type":"string","description":"Optional qualified symbol prefix inside the crate (e.g. axum::serve)."},"allow":{"type":"array","items":{"type":"string"},"description":"Repo-relative file or directory prefixes permitted to use this crate; empty forbids everywhere."},"roles":{"type":"array","items":{"type":"string"},"description":"Optional occurrence role filter (e.g. call, method, type, import); empty matches all roles."},"transitive":{"type":"boolean","default":true,"description":"Also trace transitive calls through disallowed items (stopping at allowed boundary modules)."}},"required":["crate"],"additionalProperties":false}},"lean_certificate":{"type":"boolean","default":false,"description":"Emit a Lean 4 certificate module (`import CodeArchCert`) encoding the exact snapshot facts, rules, and per-violation proofs."},"repo":{"type":"string"},"at":{"type":"string","description":"Single revision to inspect: <repo>@<commit prefix>, worktree, a bare commit prefix, or [<repo>@]ref:<name>."}},"required":["rules"],"additionalProperties":false}"#,
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitImport {
    repository: PathBuf,
    reference: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    name: String,
    repo: Option<String>,
    at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ingest {
    dirs: Vec<PathBuf>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find {
    name: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Uses {
    identifier: String,
    #[serde(default)]
    imports: bool,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    selector: String,
    #[serde(default)]
    source: bool,
    kind: Option<String>,
    repo: Option<String>,
    at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Share {
    selector: String,
    channel_id: String,
    #[serde(default)]
    lines: Option<String>,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dup {
    #[serde(default = "default_min_lines")]
    min_lines: u64,
    #[serde(default)]
    cross_repo: bool,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

fn default_min_lines() -> u64 {
    8
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stats {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    #[serde(default = "default_top")]
    top: usize,
    #[serde(default = "default_tier", rename = "in")]
    tier: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

fn default_top() -> usize {
    8
}

fn default_tier() -> String {
    "both".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidates {
    item: String,
    #[serde(default = "default_candidates_top")]
    top: usize,
    #[serde(default)]
    source: bool,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

fn default_candidates_top() -> usize {
    20
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Blame {
    identifier: String,
    dirs: Vec<PathBuf>,
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchRuleArg {
    #[serde(rename = "crate")]
    crate_name: String,
    #[serde(default)]
    symbol_prefix: Option<String>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default = "default_true")]
    transitive: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arch {
    rules: Vec<ArchRuleArg>,
    #[serde(default)]
    lean_certificate: bool,
    repo: Option<String>,
    at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Structure {
    #[serde(default)]
    holds: Vec<String>,
    #[serde(default)]
    path_prefix: Option<String>,
    #[serde(default)]
    uml: bool,
    #[serde(default = "default_uml_limit")]
    limit: usize,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    at: Option<String>,
}

fn default_uml_limit() -> usize {
    200
}

fn default_limit() -> usize {
    10
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Navigate {
    /// Repo-relative, as `code find` prints it; named `file` like
    /// `code_share`'s, because an MCP `path` names a file on the server's host.
    file: String,
    line: u64,
    column: u64,
    repo: Option<String>,
    at: Option<String>,
    #[serde(default = "default_references")]
    limit: usize,
}

fn default_references() -> usize {
    50
}

impl Navigate {
    fn selection(&self) -> Result<super::navigate::Selection> {
        if self.line == 0 || self.column == 0 || self.file.is_empty() {
            return Err(invalid_arguments(anyhow::anyhow!(
                "file, and 1-based line and column, are required"
            )));
        }
        Ok(super::navigate::Selection {
            path: self.file.clone(),
            line: self.line,
            column: self.column,
        })
    }
}

fn filter(kind: Option<String>, repo: Option<String>, at: Option<String>) -> Filter {
    Filter {
        kind,
        repo,
        revision: Revision::parse(at.as_deref()),
    }
}

impl Faculty for Code {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::code::DEFAULT_SCOPE_ID]
    }

    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "code_git_import" => {
                let request: GitImport = decode_arguments(arguments)?;
                let r = self
                    .operations
                    .git_import(&request.repository, &request.reference)?;
                out.line(format!(
                    "{}@{} imported={} reused={} parsed={} publications={}",
                    r.repo, r.tip, r.imported, r.reused, r.parsed, r.publications
                ))
            }
            "code_history" => {
                let request: History = decode_arguments(arguments)?;
                let selected = filter(None, request.repo, Some(request.at));
                out.text(self.operations.history(&request.name, &selected)?)
            }
            "code_ingest" => {
                let request: Ingest = decode_arguments(arguments)?;
                let report = self.operations.ingest(
                    &request.dirs,
                    &IngestOptions {
                        commit: request.commit,
                        refs: request.refs,
                        dry_run: request.dry_run,
                        ..IngestOptions::default()
                    },
                )?;
                render::ingest(&report, out)
            }
            "code_find" => {
                let request: Find = decode_arguments(arguments)?;
                let answer = self.operations.find(
                    &request.name,
                    &filter(request.kind, request.repo, request.at),
                )?;
                render::definition(&answer, out)
            }
            "code_uses" => {
                let request: Uses = decode_arguments(arguments)?;
                let selected = filter(request.kind, request.repo, request.at);
                if request.imports {
                    let (count, provenance) =
                        self.operations.imports(&request.identifier, &selected)?;
                    out.line(format!(
                        "{} — first segment of a `use` path in {count} unit(s)",
                        request.identifier
                    ))?;
                    out.line("")?;
                    return render::provenance(&provenance, out);
                }
                let answer = self.operations.uses(&request.identifier, &selected)?;
                render::usage(&answer, out)
            }
            "code_definition" | "code_references" => {
                let request: Navigate = decode_arguments(arguments)?;
                let selection = request.selection()?;
                let selected = filter(None, request.repo.clone(), request.at.clone());
                if name == "code_definition" {
                    return super::navigate::render::definition(
                        &self.operations.definition(&selection, &selected)?,
                        out,
                    );
                }
                super::navigate::render::references(
                    &self.operations.references(&selection, &selected)?,
                    request.limit,
                    out,
                )
            }
            "code_show" => {
                let request: Show = decode_arguments(arguments)?;
                let detail = self.operations.show_at(
                    &request.selector,
                    request.source,
                    &filter(request.kind, request.repo, request.at),
                )?;
                render::detail(&detail, out)
            }
            "code_share" => {
                let request: Share = decode_arguments(arguments)?;
                let share = ShareRequest {
                    selector: request.selector,
                    filter: filter(request.kind, request.repo, request.at),
                    path: request.file,
                    lines: request
                        .lines
                        .as_deref()
                        .map(LineRange::parse)
                        .transpose()
                        .map_err(invalid_arguments)?,
                    note: request.note,
                };
                if request.dry_run {
                    crate::discord::validate_snowflake(&request.channel_id)
                        .map_err(invalid_arguments)?;
                    crate::discord::operations::validate_reply_to(request.reply_to.as_deref())
                        .map_err(invalid_arguments)?;
                    return render::share_plan(&self.operations.share_plan(&share)?, out);
                }
                render::shared(
                    &self.operations.share(
                        &share,
                        &request.channel_id,
                        request.reply_to.as_deref(),
                        &self.discord,
                    )?,
                    out,
                )
            }
            "code_dup" => {
                let request: Dup = decode_arguments(arguments)?;
                let report = self.operations.duplicates(
                    request.min_lines,
                    request.cross_repo,
                    &filter(None, request.repo, request.at),
                )?;
                render::duplicates(&report, out)
            }
            "code_stats" => {
                let request: Stats = decode_arguments(arguments)?;
                let report = self
                    .operations
                    .stats(&filter(None, request.repo, request.at))?;
                render::stats(&report, out)
            }
            "code_index" => {
                let _: Index = decode_arguments(arguments)?;
                render::index(&self.operations.index()?, out)
            }
            "code_search" => {
                let request: Search = decode_arguments(arguments)?;
                let Some(tier) = Tier::from_name(&request.tier) else {
                    bail!("Code search tier must be one of: docs, text, both");
                };
                let report = self.operations.search(
                    &request.query,
                    tier,
                    request.top,
                    &filter(request.kind, request.repo, request.at),
                )?;
                render::search(&report, out)
            }
            "code_candidates" => {
                let request: Candidates = decode_arguments(arguments)?;
                let item = triblespace::prelude::Id::from_hex(&request.item)
                    .ok_or_else(|| anyhow::anyhow!("expected an exact Code item ID"))?;
                render::candidates(
                    &self.operations.candidates(
                        item,
                        request.top,
                        request.source,
                        &filter(request.kind, request.repo, request.at),
                    )?,
                    out,
                )
            }
            "code_blame" => {
                let request: Blame = decode_arguments(arguments)?;
                let report =
                    self.operations
                        .blame(&request.identifier, &request.dirs, request.limit)?;
                render::blame(&report, out)
            }
            "code_structure" => {
                let request: Structure = decode_arguments(arguments)?;
                let report = self.operations.structure(&StructureRequest {
                    filter: filter(None, request.repo, request.at),
                    holds: request.holds,
                    path_prefix: request.path_prefix,
                    include_uml: request.uml,
                    uml_limit: request.limit,
                })?;
                render_structure(&report, out)
            }
            "code_arch" => {
                let request: Arch = decode_arguments(arguments)?;
                let rules = request
                    .rules
                    .into_iter()
                    .map(|r| ArchRule {
                        crate_name: r.crate_name,
                        symbol_prefix: r.symbol_prefix,
                        allow: r.allow,
                        roles: r.roles,
                        transitive: r.transitive,
                    })
                    .collect();
                let report = self.operations.arch(&ArchRequest {
                    filter: filter(None, request.repo, request.at),
                    rules,
                    lean_certificate: request.lean_certificate,
                })?;
                render_arch(&report, out)
            }
            _ => bail!("unknown Code MCP tool {name:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_declares_a_closed_object_schema() {
        for tool in TOOLS {
            assert!(tool.name.starts_with("code_"), "{}", tool.name);
            assert!(
                tool.input_schema.contains("\"additionalProperties\":false"),
                "{} accepts unknown arguments",
                tool.name
            );
        }
    }

    #[test]
    fn every_read_tool_accepts_the_same_revision_selector() {
        // One vocabulary, spelled identically wherever it appears, so a caller
        // learns `--at` once and it means the same thing everywhere.
        for tool in TOOLS {
            if matches!(
                tool.name,
                "code_ingest" | "code_git_import" | "code_index" | "code_blame"
            ) {
                continue;
            }
            assert!(
                tool.input_schema.contains("\"at\""),
                "{} cannot be asked at a revision",
                tool.name
            );
        }
    }
}
