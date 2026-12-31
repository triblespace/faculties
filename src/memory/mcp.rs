//! Explicit local MCP tools over resident Memory operations. Content is literal;
//! no @ expansion, ambient persona, host-cache cover paths, or argv dispatch.
//! Embedding tools retain the trusted local model configuration/compute boundary.
use super::cli::emit_context;
use super::operations::{parse_tai_timestamp, parse_time_range};
use super::{ChurnOptions, CoverOpts};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;
use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::path::PathBuf;

pub struct Memory {
    operations: super::Memory,
    files: crate::files::operations::Files,
}
impl Memory {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            operations: super::Memory::with_storage(storage.clone()),
            files: crate::files::operations::Files::with_storage(storage),
        }
    }
}

static TOOLS: &[Tool] = &[
    Tool {
        name: "memory_raw",
        description: "Read the exact selected UTF-8 summary of one immutable memory by its full id, including empty text and whitespace. Diagnostic notes remain separate; no formatted show wrapper.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string","minLength":32,"maxLength":32}},"required":["id"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_show",
        description: "Show one immutable episode by id/alias prefix or range. Images are native bounded derived image content, never host paths.",
        input_schema: r#"{"type":"object","properties":{"selector":{"type":"string","description":"Immutable chunk id/alias prefix or TAI from..to range."}},"required":["selector"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_turn",
        description: "Show the memory facets associated with an execution-result id prefix.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_meta",
        description: "Inspect immutable episode metadata and historical links.",
        input_schema: r#"{"type":"object","properties":{"selector":{"type":"string","description":"Immutable chunk id/alias prefix or TAI from..to range."}},"required":["selector"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_provenance",
        description: "List cognition/archive events overlapping an episode.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_create",
        description: "Journal literal resident text, optionally over an explicit positive-duration TAI range and optionally attaching one lossless image by Files file_id; no host file/stdin expansion. An explicit persona records who wrote it; without one no writer is recorded.",
        input_schema: r#"{"type":"object","properties":{"summary":{"type":"string","minLength":1},"range":{"type":"string"},"tags":{"type":"array","items":{"type":"string","minLength":1}},"persona":{"type":"string","minLength":1,"description":"The writing persona (an active Relations label or id), recorded as the memory's author outside its identity. Never inherited from the host."},"image_file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$","description":"Optional 32-hex Files entity ID or single-file import ID of an image explicitly linked to this memory."}},"required":["summary"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_image",
        description: "Store one image's exact bytes as a wordless memory, from a Files file_id or an absolute path on the host the MCP server runs on (read with the server process's permissions, which are a capability, not authority: pass only paths the user or task authorizes, and workspace selection authorizes none); when is a TAI point or from..to. Display validates/derives media separately.",
        input_schema: r#"{"type":"object","properties":{"when":{"type":"string"},"file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$","description":"Exact 32-hex Files entity ID or single-file import ID of the image."},"path":{"type":"string","description":"Absolute path of the image on the MCP server's host."}},"required":["when"],"oneOf":[{"required":["file_id"]},{"required":["path"]}],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_respan",
        description: "Write identical text over corrected positive-duration coordinates; old id remains readable. Content cannot be edited here.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string"},"range":{"type":"string"}},"required":["id","range"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_correct",
        description: "Correct a memory that should not be recalled as it stands; the text is a full replacement, not a note (a note written with memory_create stays beside the original). With text, a new memory at the original's exact span stands in its place in recall (cover and range lookup); withdraw presents nothing there; restore presents the original again. The original stays readable by id; naming a correction corrects its original again; concurrent corrections both stand until the next one settles them. An explicit persona records who wrote the replacement.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string","minLength":1},"text":{"type":"string","minLength":1},"withdraw":{"type":"boolean","default":false},"restore":{"type":"boolean","default":false},"persona":{"type":"string","minLength":1}},"required":["id"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_respan_instants",
        description: "Repair zero/inverted text coordinates from their own prose or a journal moment; one publication, or dry-run report.",
        input_schema: r#"{"type":"object","properties":{"dry_run":{"type":"boolean","default":false}},"required":[],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_respan_seams",
        description: "Repair rounded small seams between wide stored arcs; one publication, or dry-run report. Does not alter the recollection sampler.",
        input_schema: r#"{"type":"object","properties":{"dry_run":{"type":"boolean","default":false}},"required":[],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_search",
        description: "Ranked BM25 word retrieval (or case-insensitive substring when literal is true) over one frozen maintained Memory view. Uses attached BM25/trigram covers when indexed. Reports truncation when capped; limit=0 returns all matches.",
        input_schema: r#"{"type":"object","properties":{"query":{"type":"string","minLength":1,"description":"Literal query; @ has no host-file meaning."},"literal":{"type":"boolean","default":false,"description":"Match query as a case-insensitive substring instead of BM25 word tokens."},"limit":{"type":"integer","minimum":0,"default":10,"description":"Maximum matches to return; 0 means unlimited."}},"required":["query"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_similar",
        description: "Rank memory chunks, prose and images alike, by meaning in the one WeMM space. Requires the wemm build and the resident `faculties maintain`, which embeds the query (this process loads no model and waits at most 30 s for it). It derives the rows in the background; a partial index says so. Reports truncation when capped; limit=0 removes the result-count cap (MCP response-size limits still apply, including attached images).",
        input_schema: r#"{"type":"object","properties":{"query":{"type":"string","minLength":1,"description":"Literal query; @ has no host-file meaning."},"limit":{"type":"integer","minimum":0,"default":10,"description":"Maximum matches to return; 0 means no result-count cap."}},"required":["query"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_context",
        description: "Deliberately lossy recollection filled from buckets of age, oldest first. The budget is the most it may use. First text part is exact charged cover text; later diagnostic part is outside its budget. Filters are chunk-level: coarse prose can mention excluded material, and unscorable images fail open with explicit warnings. filter/remove are fuzzy (similarity over a threshold); tags/without_tags are crisp (a memory carries the tag or not); all compose.",
        input_schema: r#"{"type":"object","properties":{"budget_chars":{"type":"integer","minimum":0,"default":200000},"chunk_overhead":{"type":"integer","minimum":0,"default":0},"about":{"type":"string"},"filter":{"type":"string"},"remove":{"type":"string"},"sim_threshold":{"type":"number","minimum":0,"maximum":1,"default":0.55},"tags":{"type":"array","items":{"type":"string","minLength":1},"description":"Keep only memories carrying every one of these tags."},"without_tags":{"type":"array","items":{"type":"string","minLength":1},"description":"Drop memories carrying any of these tags."}},"required":[],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_tag",
        description: "List the tags in use with their counts, or the memories carrying one tag in time order.",
        input_schema: r#"{"type":"object","properties":{"tag":{"type":"string"}},"required":[],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_list",
        description: "Inspect time ranges as a containment outline or at a grain; this diagnostic does not reorder recollection.",
        input_schema: r#"{"type":"object","properties":{"grain":{"type":"string","description":"Positive duration such as 90m, 2h, 1d, 4w."}},"required":[],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_check",
        description: "Report coverage gaps at a positive diagnostic grain; perfect temporal coverage is not required for recollection.",
        input_schema: r#"{"type":"object","properties":{"grain":{"type":"string","description":"Positive duration such as 90m, 2h, 1d, 4w."}},"required":["grain"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_density",
        description: "Inspect stored density/containment, optionally at a diagnostic grain.",
        input_schema: r#"{"type":"object","properties":{"grain":{"type":"string","description":"Positive duration such as 90m, 2h, 1d, 4w."}},"required":[],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_churn",
        description: "Replay recollection over observation history without writing memories or changing the sampler.",
        input_schema: r#"{"type":"object","properties":{"budget_chars":{"type":"integer","minimum":0,"default":800000},"steps":{"type":"integer","minimum":0,"default":160},"step_units":{"type":"integer","minimum":1,"default":1}},"required":[],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_consolidate_start",
        description: "Set an explicit persona's consolidation edge.",
        input_schema: r#"{"type":"object","properties":{"persona":{"type":"string","minLength":1,"description":"Explicit session cursor identity; never inherited from the host."},"timestamp":{"type":"string","description":"TAI YYYY-MM-DDTHH:MM:SS."}},"required":["persona","timestamp"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_consolidate_stop",
        description: "Stop an explicit persona's consolidation cursor.",
        input_schema: r#"{"type":"object","properties":{"persona":{"type":"string","minLength":1,"description":"Explicit session cursor identity; never inherited from the host."}},"required":["persona"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_consolidate",
        description: "Journal literal text from the persona's open edge to until, then advance its cursor; interrupted Memory-then-Comb publication is retryable.",
        input_schema: r#"{"type":"object","properties":{"persona":{"type":"string","minLength":1,"description":"Explicit session cursor identity; never inherited from the host."},"until":{"type":"string","description":"TAI YYYY-MM-DDTHH:MM:SS."},"summary":{"type":"string","minLength":1}},"required":["persona","until","summary"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_replay_start",
        description: "Start chronological journal replay at a diagnostic grain for an explicit persona.",
        input_schema: r#"{"type":"object","properties":{"persona":{"type":"string","minLength":1,"description":"Explicit session cursor identity; never inherited from the host."},"grain":{"type":"string","description":"Positive duration such as 90m, 2h, 1d, 4w."},"from":{"type":"string","description":"TAI YYYY-MM-DDTHH:MM:SS."}},"required":["persona","grain"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_replay_stop",
        description: "Stop an explicit persona's journal replay.",
        input_schema: r#"{"type":"object","properties":{"persona":{"type":"string","minLength":1,"description":"Explicit session cursor identity; never inherited from the host."}},"required":["persona"],"additionalProperties":false}"#,
    },
    Tool {
        name: "memory_replay",
        description: "Deliver a coordinate-complete journal batch and then advance that persona's cursor; same-start episodes may exceed count.",
        input_schema: r#"{"type":"object","properties":{"persona":{"type":"string","minLength":1,"description":"Explicit session cursor identity; never inherited from the host."},"count":{"type":"integer","minimum":1,"default":5}},"required":["persona"],"additionalProperties":false}"#,
    },
];

macro_rules! arguments {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct $name { $($field: $ty),* }
    };
}
arguments!(Selector { selector: String });
arguments!(Id { id: String });
arguments!(Query {
    query: String,
    limit: Option<usize>
});
arguments!(Create {
    summary: String,
    range: Option<String>,
    tags: Option<Vec<String>>,
    persona: Option<String>,
    image_file_id: Option<String>,
});
arguments!(Image {
    when: String,
    file_id: Option<String>,
    path: Option<String>
});
arguments!(Respan {
    id: String,
    range: String
});
arguments!(Repair { dry_run: Option<bool> });
arguments!(Correct { id: String, text: Option<String>, withdraw: Option<bool>, restore: Option<bool>, persona: Option<String> });
arguments!(ContextArgs { budget_chars: Option<usize>, chunk_overhead: Option<usize>, about: Option<String>, filter: Option<String>, remove: Option<String>, sim_threshold: Option<f32>, tags: Option<Vec<String>>, without_tags: Option<Vec<String>> });
arguments!(SearchQuery {
    query: String,
    literal: Option<bool>,
    limit: Option<usize>
});
arguments!(Tag { tag: Option<String> });
arguments!(Grain { grain: String });
arguments!(OptionalGrain { grain: Option<String> });
arguments!(Churn { budget_chars: Option<usize>, steps: Option<usize>, step_units: Option<i128> });
arguments!(Persona { persona: String });
arguments!(ConsolidateStart {
    persona: String,
    timestamp: String
});
arguments!(Consolidate {
    persona: String,
    until: String,
    summary: String
});
arguments!(ReplayStart { persona: String, grain: String, from: Option<String> });
arguments!(Replay { persona: String, count: Option<usize> });

impl Faculty for Memory {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::memory::DEFAULT_SCOPE_ID]
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        let memory = &self.operations;
        match name {
            "memory_raw" => {
                let args: Id = decode_arguments(arguments)?;
                let id = triblespace::prelude::Id::from_hex(&args.id).ok_or_else(|| {
                    invalid_arguments("id must be a full nonzero 32-hex memory id")
                })?;
                memory.raw(id, out)
            }
            "memory_show" => {
                let args: Selector = decode_arguments(arguments)?;
                memory.show(&args.selector, out)
            }
            "memory_turn" => {
                let args: Id = decode_arguments(arguments)?;
                memory.turn(&args.id, out)
            }
            "memory_meta" => {
                let args: Selector = decode_arguments(arguments)?;
                memory.meta(&args.selector, out)
            }
            "memory_provenance" => {
                let args: Id = decode_arguments(arguments)?;
                memory.provenance(&args.id, out)
            }
            "memory_create" => {
                let args: Create = decode_arguments(arguments)?;
                let range = args
                    .range
                    .as_deref()
                    .map(parse_time_range)
                    .transpose()
                    .map_err(invalid_arguments)?;
                let image_bytes = match args.image_file_id.as_deref() {
                    Some(file_id) => Some(crate::mcp::input::InputBudget::per_call().reference(
                        &self.files,
                        Some(file_id),
                        None,
                    )?),
                    None => None,
                };
                memory
                    .create_by_with_image(
                        &args.summary,
                        range,
                        &args.tags.unwrap_or_default(),
                        args.persona.as_deref(),
                        image_bytes.as_deref(),
                    )?
                    .emit(out)
            }
            "memory_image" => {
                let args: Image = decode_arguments(arguments)?;
                let range = if args.when.contains("..") {
                    parse_time_range(&args.when)
                } else {
                    parse_tai_timestamp(&args.when).map(|when| (when, when))
                }
                .map_err(invalid_arguments)?;
                let bytes = crate::mcp::input::InputBudget::per_call().reference(
                    &self.files,
                    args.file_id.as_deref(),
                    args.path.as_deref(),
                )?;
                memory.image(&bytes, range)?.emit(out)?;
                out.line(format!(
                    "({} image bytes stored; `faculties maintain` places it in the WeMM space)",
                    bytes.len()
                ))
            }
            "memory_correct" => {
                let args: Correct = decode_arguments(arguments)?;
                let action = match (
                    args.text.as_deref(),
                    args.withdraw.unwrap_or(false),
                    args.restore.unwrap_or(false),
                ) {
                    (Some(text), false, false) => super::CorrectionAction::Replace(text),
                    (None, true, false) => super::CorrectionAction::Withdraw,
                    (None, false, true) => super::CorrectionAction::Restore,
                    _ => {
                        return Err(invalid_arguments(
                            "memory_correct takes exactly one of text, withdraw or restore",
                        ))
                    }
                };
                memory
                    .correct(&args.id, action, args.persona.as_deref())?
                    .emit(out)
            }
            "memory_respan" => {
                let args: Respan = decode_arguments(arguments)?;
                memory
                    .respan(
                        &args.id,
                        parse_time_range(&args.range).map_err(invalid_arguments)?,
                    )?
                    .emit(out)
            }
            "memory_respan_instants" => {
                let args: Repair = decode_arguments(arguments)?;
                memory.respan_instants(args.dry_run.unwrap_or(false), out)
            }
            "memory_respan_seams" => {
                let args: Repair = decode_arguments(arguments)?;
                memory.respan_seams(args.dry_run.unwrap_or(false), out)
            }
            "memory_search" => {
                let args: SearchQuery = decode_arguments(arguments)?;
                memory.search_limited(
                    &args.query,
                    args.literal.unwrap_or(false),
                    args.limit.unwrap_or(super::operations::DEFAULT_SEARCH_LIMIT),
                    out,
                )
            }
            "memory_similar" => {
                let args: Query = decode_arguments(arguments)?;
                memory.similar_limited(
                    &args.query,
                    args.limit.unwrap_or(super::operations::DEFAULT_SIMILAR_LIMIT),
                    out,
                )
            }
            "memory_context" => {
                let args: ContextArgs = decode_arguments(arguments)?;
                let mut options = CoverOpts::plain(args.budget_chars.unwrap_or(200_000));
                options.chunk_overhead = args.chunk_overhead.unwrap_or(0);
                options.about = args.about;
                options.filter = args.filter;
                options.remove = args.remove;
                options.sim_threshold = args
                    .sim_threshold
                    .unwrap_or(crate::memory_cover::DEFAULT_SIM_THRESHOLD);
                options.tags = args.tags.unwrap_or_default();
                options.without_tags = args.without_tags.unwrap_or_default();
                emit_context(memory.context(&options)?, out)
            }
            "memory_tag" => {
                let args: Tag = decode_arguments(arguments)?;
                memory.tag(args.tag.as_deref(), out)
            }
            "memory_list" => {
                let args: OptionalGrain = decode_arguments(arguments)?;
                memory.list(args.grain.as_deref(), out)
            }
            "memory_check" => {
                let args: Grain = decode_arguments(arguments)?;
                memory.check(&args.grain, out)
            }
            "memory_density" => {
                let args: OptionalGrain = decode_arguments(arguments)?;
                memory.density(args.grain.as_deref(), out)
            }
            "memory_churn" => {
                let args: Churn = decode_arguments(arguments)?;
                let mut options = ChurnOptions::default();
                if let Some(value) = args.budget_chars {
                    options.budget_chars = value;
                }
                if let Some(value) = args.steps {
                    options.steps = value;
                }
                if let Some(value) = args.step_units {
                    options.step_units = value;
                }
                memory.churn(&options, out)
            }
            "memory_consolidate_start" => {
                let args: ConsolidateStart = decode_arguments(arguments)?;
                memory.consolidate_start(
                    &args.persona,
                    parse_tai_timestamp(&args.timestamp).map_err(invalid_arguments)?,
                )?;
                out.line(format!(
                    "consolidation edge set to {} (persona {})",
                    args.timestamp, args.persona
                ))
            }
            "memory_consolidate_stop" => {
                let args: Persona = decode_arguments(arguments)?;
                memory.consolidate_stop(&args.persona)?;
                out.line(format!("consolidation stopped (persona {})", args.persona))
            }
            "memory_consolidate" => {
                let args: Consolidate = decode_arguments(arguments)?;
                memory
                    .consolidate(
                        &args.persona,
                        parse_tai_timestamp(&args.until).map_err(invalid_arguments)?,
                        &args.summary,
                    )?
                    .emit(out)?;
                out.line(format!("edge → {}", args.until))
            }
            "memory_replay_start" => {
                let args: ReplayStart = decode_arguments(arguments)?;
                let from = args
                    .from
                    .as_deref()
                    .map(parse_tai_timestamp)
                    .transpose()
                    .map_err(invalid_arguments)?;
                memory.replay_start(&args.persona, &args.grain, from)?;
                out.line(format!(
                    "memory replay started at grain {} (persona {})",
                    args.grain, args.persona
                ))
            }
            "memory_replay_stop" => {
                let args: Persona = decode_arguments(arguments)?;
                memory.replay_stop(&args.persona)?;
                out.line(format!("memory replay stopped (persona {})", args.persona))
            }
            "memory_replay" => {
                let args: Replay = decode_arguments(arguments)?;
                memory.replay(&args.persona, args.count.unwrap_or(5), out)
            }
            _ => bail!("unknown Memory MCP tool {name}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_cover::CoverReport;
    use crate::out::Part;

    #[test]
    fn fail_open_warning_is_delivered_separately_from_exact_charged_text() {
        let cover = "\n2026-09-01T00:00:00..2026-09-02T00:00:00\nexact recollection\n";
        let warning = "memory: unscorable images kept (fail-open)";
        let mut parts = Vec::new();
        emit_context(
            CoverReport {
                text: cover.to_owned(),
                diagnostics: vec![warning.to_owned()],
                entries: Vec::new(),
                unavailable_summaries: 0,
            },
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
        // The warning is about the cover, never part of it: a note beside
        // the exact charged text, which every frontend delivers.
        assert_eq!(
            parts,
            [
                Part::Text {
                    text: cover.to_owned()
                },
                Part::Note {
                    text: warning.to_owned()
                },
            ]
        );
        assert!(!cover.contains(warning));
    }
}
