//! Zooid MCP: spawn a zooid (declare its brief and where it lives, starting
//! it here when it lives here), rebrief or despawn one, read what was
//! spawned. No waiting tool:
//! a call must be finite, and a launched zooid messages its spawner itself.

use std::path::PathBuf;

use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;
use triblespace::prelude::Id;

use super::operations::{render_list, render_show_runs, shown_runs};
use super::{
    BriefRequest, CoverWish, DeclareWish, DespawnRequest, GoalRequest, LaunchConfig, Launched,
    PlaceWish, Provider, SpawnRequest, Spawned, ZooidWish,
};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;

const TOOLS: &[Tool] = &[
    Tool {
        name: "zooid_spawn",
        description: "Spawn a zooid: declare its brief and where it lives, and start its context on the MCP server's host when it lives here and none runs. Spawning is declaring: the declaration (place, and the model it binds when it binds one) follows every one standing for the zooid, and when the one standing already says the same nothing is written. Placed here (the default) and not running, a headless agent session (Claude by default) starts in its own systemd user unit that outlives the caller; it wakes into the shared self plus recollection chosen for the brief, and when it ends its report is recorded and the spawner is messaged by the zooid; the run records the declaration it realises. Placed here while a context of it runs, only the declaration is recorded. Placed on another host (host) or on any host (any_host), the zooid and its declaration are recorded and NO context starts: nothing realises such a declaration until a host that reads declarations (the Erlkönig node, not yet deployed) takes it up. Without name the brief names the zooid (its hash as two proquints). With name, an existing zooid keeps its brief when brief is omitted, and a different brief is recorded as a step in its lineage first, as zooid_brief records it. Moving a zooid is spawning it again with another place; zooid_despawn puts it at rest. workdir, effort, provider and cover shape a context started here only: an existing zooid's default to its latest run's, and they are refused for a zooid placed elsewhere. Returns the zooid's name.",
        input_schema: r#"{"type":"object","properties":{"brief":{"type":"string","minLength":1,"description":"The whole brief as text. Needed unless name names an existing zooid."},"name":{"type":"string","minLength":1,"description":"The zooid's name (lowercase letters, digits and dashes) instead of the brief's proquints; an existing zooid of that name is the one spawned."},"spawner":{"type":"string","minLength":1,"description":"The spawning persona (label or id): records the declaration, and is messaged when a context ends."},"here":{"type":"boolean","description":"Live on the MCP server's host. The default."},"host":{"type":"string","minLength":1,"description":"Live on the host with this node key (64 hex digits). Unless that is this host, no context starts here."},"any_host":{"type":"boolean","description":"Live on whichever host takes it up. No context starts here."},"model_spec":{"type":"string","minLength":1,"description":"Bind this model (hex id): the immutable entity a native runtime names it by in the archive. Without it the node chooses."},"model_label":{"type":"string","minLength":1,"description":"A model label to show. It binds nothing."},"why":{"type":"string","minLength":1,"description":"Why, in words: recorded on the declaration and on a brief revision it records."},"workdir":{"type":"string","minLength":1,"description":"Directory on the MCP server's host a context started here begins in. Needed for a new zooid that lives here."},"effort":{"type":"string","enum":["low","medium","high","xhigh","max"]},"provider":{"type":"string","enum":["claude","codex","mistral","agy","auto","local"],"description":"The agent. mistral runs Mistral Large 4 through vibe and bills money per token, capped per run; it is only used when named. agy runs the Antigravity CLI headless on this host's Google login, with its own HOME per zooid and no compaction; only used when named. auto picks whichever of claude and codex the latest fresh quota readings show with the most headroom, never mistral or agy; local runs the host's own executor, configured by SPAWN_LOCAL_EXECUTOR (an argv template with {prompt}, {message}, {name}, {effort}, {script}, {runtime}, {brief} (the zooid's first input: who she is and the brief, without the wake), {spawner} (the spawning persona) and {resume}, the archived node the zooid's history ends at or empty; it reads the prompt on stdin and may write the zooid's closing message to the {message} file, which is optional), and is refused on a host without one, never falling back to a hosted model; SPAWN_LOCAL_MAX_RUNTIME (seconds) optionally bounds a local unit, and a run stopped by it settles as a failure. Default: the zooid's latest run's, else claude."},"cover_percent":{"type":"number","exclusiveMinimum":0,"maximum":100,"description":"The cover's wished share of the worker's context window, in percent, for memories, beliefs and goals together (e.g. 20). Ranked Knowledge pages have an allowance of their own beside the journal's budget. Goals render whole. Sizing is returned and recorded. Default: the zooid's latest run's, else 240,000 journal characters, and up to 40,000 of Knowledge readings."},"window":{"type":"integer","minimum":1,"description":"The worker model's context window in tokens, before any other source. Only used with cover_percent."}},"required":["spawner"],"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_goal",
        description: "Start a task zooid for a goal, like zooid_spawn, with the brief rendered from the goal's current revision: its title, its parent chain, its latest notes, and the zooid's authority to note, move and check off that goal itself. The spawn records the goal and the revision, and the zooid notes its launch on the goal; nothing moves the goal when the zooid exits. A new note on the goal makes a new brief and so a new zooid. Returns the zooid's name.",
        input_schema: r#"{"type":"object","properties":{"goal":{"type":"string","minLength":1,"description":"The goal id or a unique prefix."},"workdir":{"type":"string","minLength":1,"description":"Directory on the MCP server's host the zooid starts in."},"extra":{"type":"string","description":"The spawner's own instructions, appended to the rendered brief."},"effort":{"type":"string","enum":["low","medium","high","xhigh","max"]},"spawner":{"type":"string","minLength":1,"description":"The spawning persona (label or id), messaged when the zooid ends."},"provider":{"type":"string","enum":["claude","codex","mistral","agy","auto","local"]},"cover_percent":{"type":"number","exclusiveMinimum":0,"maximum":100,"description":"The cover's wished share of the worker's context window, in percent, for memories, beliefs and goals together (e.g. 20). Ranked Knowledge pages have an allowance of their own beside the journal's budget. Goals render whole. Sizing is returned and recorded. Default: 240,000 journal characters, and up to 40,000 of Knowledge readings."},"window":{"type":"integer","minimum":1,"description":"The worker model's context window in tokens, before any other source. Only used with cover_percent."}},"required":["goal","workdir","spawner"],"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_brief",
        description: "Give a named zooid (one started with a name) another brief, as a step in its lineage. Its first brief stays its identity and stays readable; this records a brief revision following every one standing here, with persona as who recorded it, the time and why. Its next run, by zooid_spawn with that name or by its next context starting by itself, starts from it; a run already going keeps the brief it started with. Starts, stops and asks nothing: the way to change a resting zooid's brief, or to correct one before a host takes it up. zooid_spawn with name and a different brief records the same revision and then spawns. A zooid named by its brief's hash takes no other brief. When revisions recorded concurrently both stand, the one recorded latest is current, and on equal times the larger brief hash. Recording the brief it already has writes nothing.",
        input_schema: r#"{"type":"object","properties":{"name":{"type":"string","minLength":1,"description":"The zooid's name."},"brief":{"type":"string","minLength":1,"description":"The whole new brief as text."},"persona":{"type":"string","minLength":1,"description":"The active persona recording it (label or id). No PERSONA fallback."},"why":{"type":"string","minLength":1}},"required":["name","brief","persona"],"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_despawn",
        description: "Put a zooid at rest: its own goodbye when it feels its purpose is fulfilled, its spawner's for it, or anyone else's. Records a declaration at rest following every one standing. Said by the zooid itself or a spawner of one of its runs it is a despawn, with the optional report; a report is never required, and despawning without one is complete. Said by anyone else it is a plain rest, with why and no report. The context under way ends at its turn's end (a fed resident's input closes) and no next context starts. zooid_spawn places it again.",
        input_schema: r#"{"type":"object","properties":{"name":{"type":"string","minLength":1,"description":"The zooid's name."},"persona":{"type":"string","minLength":1,"description":"Who says it (label or id). No PERSONA fallback."},"report":{"type":"string","description":"An optional report, as text: the zooid's or its spawner's only."},"why":{"type":"string","minLength":1,"description":"Why, in words."}},"required":["name","persona"],"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_list",
        description: "Every spawned zooid, one line each: name, number of runs, how the latest ended, the brief's first line.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_show",
        description: "One spawned zooid by name, where it declares that it lives, and its latest runs (start and end, exit, unit, workdir, persona, spawner) with the newest report whole and a count of older runs; and its latest past requests of the removed host queue, with their outcomes. all prints every run with every report; run prints exactly one run with its report.",
        input_schema: r#"{"type":"object","properties":{"name":{"type":"string","minLength":1},"brief":{"type":"boolean","description":"Also print the brief."},"all":{"type":"boolean","description":"Print every run, each with its report."},"run":{"type":"string","description":"Print exactly this run (its full id in hex), with its report."}},"required":["name"],"additionalProperties":false}"#,
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    #[serde(default)]
    brief: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    here: bool,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    any_host: bool,
    #[serde(default)]
    model_spec: Option<String>,
    #[serde(default)]
    model_label: Option<String>,
    #[serde(default)]
    why: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    spawner: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    cover_percent: Option<f64>,
    #[serde(default)]
    window: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Goal {
    goal: String,
    workdir: String,
    #[serde(default)]
    extra: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    spawner: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    cover_percent: Option<f64>,
    #[serde(default)]
    window: Option<u64>,
}

fn provider(name: Option<&str>) -> Result<Provider> {
    name.map_or(Ok(Provider::Claude), |name| {
        Provider::parse(name).map_err(|error| invalid_arguments(format!("{error:#}")))
    })
}

fn launched_line(launched: &Launched) -> String {
    let mut line = format!(
        "{} started in {} (run {:x}, {}: {}); it messages the spawner when it ends",
        launched.name,
        launched.unit,
        launched.run,
        launched.provider.name(),
        launched.provider_reason
    );
    match (&launched.model, &launched.model_unset) {
        (Some(model), _) => line.push_str(&format!("\nmodel: {model}")),
        (None, Some(why)) => line.push_str(&format!("\nmodel: none named; {why}")),
        (None, None) => {}
    }
    if let Some(why) = &launched.unprefixed {
        line.push_str(&format!("\n{why}"));
    }
    if let Some(why) = &launched.lexical_fallback {
        line.push_str(&format!(
            "\nsemantic tint unavailable (used the lexical cue): {why}"
        ));
    }
    if let Some(cover) = &launched.cover {
        line.push_str(&format!("\ncover sizing: {}", cover.summary));
    }
    if let Some(declaring) = &launched.declaring {
        line.push_str(&format!("\n{}", declaring.line(&launched.name)));
    }
    for warning in &launched.warnings {
        line.push_str(&format!("\nwarning: {warning}"));
    }
    line
}

fn spawned_line(spawned: &Spawned) -> String {
    match spawned {
        Spawned::Started { briefing, launched } => {
            let mut line = launched_line(launched);
            if let Some(briefing) = briefing {
                line.push_str(&format!("\n{}", briefing.line(&launched.name)));
            }
            line
        }
        Spawned::Declared {
            name,
            briefing,
            declaring,
            why,
        } => {
            let mut line = name.clone();
            if let Some(briefing) = briefing {
                line.push_str(&format!("\n{}", briefing.line(name)));
            }
            line.push_str(&format!(
                "\n{}\nnothing started here: {why}",
                declaring.line(name)
            ));
            line
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rebrief {
    name: String,
    brief: String,
    persona: String,
    #[serde(default)]
    why: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Despawn {
    name: String,
    persona: String,
    #[serde(default)]
    report: Option<String>,
    #[serde(default)]
    why: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    name: String,
    #[serde(default)]
    brief: bool,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    run: Option<String>,
}

pub struct Spawn {
    storage: crate::storage::Storage,
    launch: Option<LaunchConfig>,
}

impl Spawn {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }

    /// The launch layout is read from `$HOME` when `zooid_spawn` is called,
    /// never at construction or discovery.
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            storage,
            launch: None,
        }
    }

    pub fn with_launch(mut self, launch: LaunchConfig) -> Self {
        self.launch = Some(launch);
        self
    }

    fn operations(&self) -> Result<super::Spawn> {
        let launch = match &self.launch {
            Some(launch) => launch.clone(),
            None => LaunchConfig::from_home_env()?,
        };
        Ok(super::Spawn::new(self.storage.clone(), launch))
    }
}

impl Faculty for Spawn {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "zooid_spawn" => {
                let args: Run = decode_arguments(arguments)?;
                if args
                    .brief
                    .as_deref()
                    .is_some_and(|brief| brief.trim().is_empty())
                {
                    return Err(invalid_arguments("brief is empty"));
                }
                let place = match (args.here, args.host.as_deref(), args.any_host) {
                    (_, None, false) => PlaceWish::Here,
                    (false, host, any_host) => PlaceWish::one_of(false, host, any_host, false)
                        .map_err(|error| invalid_arguments(format!("{error:#}")))?,
                    (true, _, _) => {
                        return Err(invalid_arguments(
                            "name at most one place: here, host or any_host",
                        ))
                    }
                };
                let model_spec = args
                    .model_spec
                    .map(|text| {
                        Id::from_hex(text.trim()).ok_or_else(|| {
                            invalid_arguments(format!("invalid model specification id {text}"))
                        })
                    })
                    .transpose()?;
                let provider = args
                    .provider
                    .as_deref()
                    .map(|name| {
                        Provider::parse(name)
                            .map_err(|error| invalid_arguments(format!("{error:#}")))
                    })
                    .transpose()?;
                let spawned = self.operations()?.spawn(&SpawnRequest {
                    brief: args.brief,
                    name: args.name,
                    place,
                    declare: DeclareWish {
                        model_spec,
                        model_label: args.model_label,
                        reason: args.why,
                    },
                    workdir: args.workdir.map(PathBuf::from),
                    effort: args.effort,
                    provider,
                    cover: CoverWish {
                        percent: args.cover_percent,
                        window: args.window,
                    },
                    resident: false,
                    spawner: args.spawner,
                })?;
                out.line(spawned_line(&spawned))
            }
            "zooid_goal" => {
                let args: Goal = decode_arguments(arguments)?;
                let provider = provider(args.provider.as_deref())?;
                let launched = self.operations()?.goal(&GoalRequest {
                    goal: args.goal,
                    extra: args.extra,
                    workdir: PathBuf::from(args.workdir),
                    effort: args.effort.unwrap_or_else(|| "high".to_owned()),
                    spawner: args.spawner,
                    provider,
                    cover: CoverWish {
                        percent: args.cover_percent,
                        window: args.window,
                    },
                    zooid: ZooidWish {
                        declare: Some(DeclareWish::default()),
                        ..Default::default()
                    },
                })?;
                out.line(launched_line(&launched))
            }
            "zooid_brief" => {
                let args: Rebrief = decode_arguments(arguments)?;
                if args.brief.trim().is_empty() {
                    return Err(invalid_arguments("brief is empty"));
                }
                let briefing = self.operations()?.rebrief(&BriefRequest {
                    name: args.name.clone(),
                    brief: args.brief,
                    reason: args.why,
                    persona: args.persona,
                })?;
                out.line(briefing.line(&args.name))
            }
            "zooid_despawn" => {
                let args: Despawn = decode_arguments(arguments)?;
                let despawning = self.operations()?.despawn(&DespawnRequest {
                    name: args.name.clone(),
                    persona: args.persona,
                    report: args.report,
                    reason: args.why,
                })?;
                out.line(despawning.line(&args.name))
            }
            "zooid_list" => {
                let Empty {} = decode_arguments(arguments)?;
                let spawns = self.operations()?.list_read()?;
                for note in &spawns.notes {
                    out.note(note.clone())?;
                }
                out.text(render_list(&spawns))
            }
            "zooid_show" => {
                let args: Show = decode_arguments(arguments)?;
                let shown = shown_runs(args.all, args.run.as_deref())?;
                let view = self.operations()?.show_read(&args.name)?;
                let text = render_show_runs(&view, args.brief, shown)?;
                for note in &view.notes {
                    out.note(note.clone())?;
                }
                out.text(text)
            }
            _ => bail!("Zooid MCP has no tool {name:?}"),
        }
    }
}
