//! Independent Goals MCP tools over native operations.
//! Launcher configuration is private; attribution is explicit on write calls.

use std::path::PathBuf;

use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;

use super::{render, AddOptions, Goals as Operations, ListOptions, NoteOptions};
use crate::mcp::{decode_arguments, Faculty, Tool};
use crate::out::Out;

const TOOLS: &[Tool] = &[
    Tool {
        name: "goals_add",
        description: "Add a goal with an initial status and optional note. Title and note are literal text; leading @ characters never read host files. An @label inside the title or note mentions that Relations persona or group (Orient tells them once); a tag equal to a persona's own label assigns the goal to it.",
        input_schema: r#"{"type":"object","properties":{"title":{"type":"string"},"status":{"type":"string","default":"curious","description":"A lane: curious, committed, achieved, maintenance or abandoned."},"parent":{"type":"string","description":"Parent goal id or unique prefix"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"note":{"type":"string"},"persona":{"type":"string","description":"Optional active Relations persona label or full id for cooperative attribution; never read from the server's PERSONA environment."}},"required":["title"],"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_list",
        description: "List goals in lane columns (curious, committed, achieved, maintenance, abandoned). Goals recorded under the old words read in their lane; old blocked goals keep their own column. Achieved and abandoned goals are hidden unless all is true or a status is selected. Concurrent status heads show together in a concurrent statuses column. A status filter selects a whole lane, old words included, and a goal any of whose heads is in it; `blocked` selects goals with a standing blocker note. [blocked] marks a goal whose note tagged blocked no later note supersedes.",
        input_schema: r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_priorities",
        description: "Show full-board priority layers and direct explicit/child-before-parent relations. Different layers can still contain incomparable goals. Filters select displayed goals, preserving hidden ordering evidence and off-filter relation endpoint ids; cycles remain visible with diagnostics.",
        input_schema: r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_priority_pair",
        description: "Offer two open goals with no priority path between them. Read details with goals_show, then vote with goals_prioritize or pass the two IDs in skip next time. This read records nothing.",
        input_schema: r#"{"type":"object","properties":{"seed":{"type":"integer","minimum":0,"maximum":9223372036854775807,"description":"Optional repeatable tie-break seed."},"skip":{"type":"array","items":{"type":"array","minItems":2,"maxItems":2,"items":{"type":"string","pattern":"^[a-fA-F0-9]{32}$"}},"description":"Pairs of full goal IDs to omit on this call, in either order."}},"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_move",
        description: "Move a goal to a lane: curious, committed, achieved, maintenance or abandoned. Committed is a standing commitment and stays while work pauses; it does not go back to curious. The old words todo, doing, done and cancelled are refused with their lane. Blockers are not a status: add a note tagged blocked, and clear it with a note that supersedes it.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string"},"status":{"type":"string"},"persona":{"type":"string","description":"Optional active Relations persona label or full id for cooperative attribution; never read from the server's PERSONA environment."}},"required":["id","status"],"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_tag",
        description: "Add tags to an existing goal. A tag is the same fact goals_add writes, asserted later; tags cannot be removed. Tags the goal already holds are reported, not written again. The tag sits on the goal, which has no author slot, so no persona is recorded.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string","description":"Goal id or unique prefix"},"tags":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["id","tags"],"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_note",
        description: "Append a literal note with optional tags, exact references, and note supersedes links. Superseded notes remain visible. An @label inside the note mentions that Relations persona or every member of that group.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string"},"note":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"references":{"type":"array","items":{"type":"string"},"default":[]},"supersedes":{"type":"array","items":{"type":"string","description":"Existing full 32-character note id"},"default":[]},"persona":{"type":"string","description":"Optional active Relations persona label or full id for cooperative attribution; never read from the server's PERSONA environment."}},"required":["id","note"],"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_show",
        description: "Show a goal, its status history, and every note with references and attribution.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_prioritize",
        description: "Assert one goal is more important than another; reject priority cycles and conflicts with child-before-parent ordering.",
        input_schema: r#"{"type":"object","properties":{"higher":{"type":"string"},"over":{"type":"string"},"persona":{"type":"string","description":"Optional active Relations persona label or full id; never read from the server's PERSONA environment."}},"required":["higher","over"],"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_deprioritize",
        description: "Append a retraction of an active explicit priority relationship.",
        input_schema: r#"{"type":"object","properties":{"higher":{"type":"string"},"over":{"type":"string"},"persona":{"type":"string","description":"Optional active Relations persona label or full id; never read from the server's PERSONA environment."}},"required":["higher","over"],"additionalProperties":false}"#,
    },
    Tool {
        name: "goals_resolve",
        description: "Resolve a goal's unique hex prefix to its full id.",
        input_schema: r#"{"type":"object","properties":{"prefix":{"type":"string"}},"required":["prefix"],"additionalProperties":false}"#,
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddArguments {
    title: String,
    #[serde(default = "curious")]
    status: String,
    parent: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    note: Option<String>,
    persona: Option<String>,
}

fn curious() -> String {
    "curious".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArguments {
    #[serde(default)]
    all: bool,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    statuses: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairArguments {
    #[serde(default, deserialize_with = "pair_seed")]
    seed: Option<u64>,
    #[serde(default)]
    skip: Vec<[String; 2]>,
}

fn pair_seed<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let seed = Option::<u64>::deserialize(deserializer)?;
    if seed.is_some_and(|seed| seed > i64::MAX as u64) {
        return Err(serde::de::Error::custom(
            "seed must be at most 9223372036854775807",
        ));
    }
    Ok(seed)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArguments {
    id: String,
    status: String,
    persona: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteArguments {
    id: String,
    note: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    references: Vec<String>,
    #[serde(default)]
    supersedes: Vec<String>,
    persona: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TagArguments {
    id: String,
    tags: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowArguments {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorityArguments {
    higher: String,
    over: String,
    persona: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveArguments {
    prefix: String,
}

pub struct Goals {
    operations: Operations,
}

impl Goals {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }

    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            operations: Operations::with_storage(storage),
        }
    }
}

impl Faculty for Goals {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::compass::DEFAULT_SCOPE_ID]
    }

    fn call(&self, name: &str, arguments: Bytes, output: &mut Out<'_>) -> Result<()> {
        match name {
            "goals_add" => {
                let args: AddArguments = decode_arguments(arguments)?;
                let receipt = self.operations.add(
                    &args.title,
                    AddOptions {
                        status: &args.status,
                        parent: args.parent.as_deref(),
                        tags: &args.tags,
                        note: args.note.as_deref(),
                        persona: args.persona.as_deref(),
                    },
                )?;
                render::added(&receipt, output)
            }
            "goals_list" => {
                let args: ListArguments = decode_arguments(arguments)?;
                render::board(
                    &self.operations.board(ListOptions {
                        statuses: &args.statuses,
                        tags: &args.tags,
                        all: args.all,
                    })?,
                    output,
                )
            }
            "goals_priorities" => {
                let args: ListArguments = decode_arguments(arguments)?;
                render::board(
                    &self.operations.priorities(ListOptions {
                        statuses: &args.statuses,
                        tags: &args.tags,
                        all: args.all,
                    })?,
                    output,
                )
            }
            "goals_priority_pair" => {
                let args: PairArguments = decode_arguments(arguments)?;
                let seed = args.seed.unwrap_or_else(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos() as u64
                });
                render::board(&self.operations.priority_pair(seed, &args.skip)?, output)
            }
            "goals_move" => {
                let args: MoveArguments = decode_arguments(arguments)?;
                render::moved(
                    &self
                        .operations
                        .move_goal(&args.id, &args.status, args.persona.as_deref())?,
                    output,
                )
            }
            "goals_tag" => {
                let args: TagArguments = decode_arguments(arguments)?;
                render::tagged(&self.operations.tag(&args.id, &args.tags)?, output)
            }
            "goals_note" => {
                let args: NoteArguments = decode_arguments(arguments)?;
                let receipt = self.operations.note(
                    &args.id,
                    &args.note,
                    NoteOptions {
                        tags: &args.tags,
                        references: &args.references,
                        supersedes: &args.supersedes,
                        persona: args.persona.as_deref(),
                    },
                )?;
                render::noted(&receipt, output)
            }
            "goals_show" => {
                let args: ShowArguments = decode_arguments(arguments)?;
                render::board(&self.operations.show(&args.id)?, output)
            }
            "goals_prioritize" => {
                let args: PriorityArguments = decode_arguments(arguments)?;
                render::prioritized(
                    &self.operations.prioritize(
                        &args.higher,
                        &args.over,
                        args.persona.as_deref(),
                    )?,
                    output,
                )
            }
            "goals_deprioritize" => {
                let args: PriorityArguments = decode_arguments(arguments)?;
                render::prioritized(
                    &self.operations.deprioritize(
                        &args.higher,
                        &args.over,
                        args.persona.as_deref(),
                    )?,
                    output,
                )
            }
            "goals_resolve" => {
                let args: ResolveArguments = decode_arguments(arguments)?;
                output.line(format!("{:x}", self.operations.resolve(&args.prefix)?))
            }
            other => bail!("Goals MCP has no tool {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_pair_seed_preserves_signed_integer_boundary() {
        let args: PairArguments = serde_json::from_str(r#"{"seed":9223372036854775807}"#).unwrap();
        assert_eq!(args.seed, Some(i64::MAX as u64));
        assert!(serde_json::from_str::<PairArguments>(r#"{"seed":9223372036854775808}"#).is_err());
    }
}
