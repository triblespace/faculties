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
    PlaceWish, Provider, RealiseRequest, Realised, SpawnRequest, Spawned,
};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;

const TOOLS: &[Tool] = &[
    Tool {
        name: "zooid_spawn",
        description: "Spawn a zooid: declare its brief and where it lives. It starts nothing, here included, and leaves a running context alone. Spawning is declaring: the declaration (place, and the model it binds when it binds one) follows every one standing for the zooid, and when the one standing already says the same nothing is written. here (the default) is the MCP server's host's own key: the same placement as naming that key with host. A host that reads declarations starts a context for a zooid placed on it with zooid_realise, which can also be called by hand (no such host runs yet). A new zooid is named by its brief (its hash as two proquints). name addresses someone already here and never names someone new: a zooid that exists, which keeps its brief when brief is omitted and records a different brief as a step in its lineage first, as zooid_brief records it; or an active persona of that label (a window) that is not a zooid yet, which becomes one under its own name with brief. Any other name is refused. Moving a zooid is spawning it again with another place; zooid_despawn puts it at rest. Returns the zooid's name.",
        input_schema: r#"{"type":"object","properties":{"brief":{"type":"string","minLength":1,"description":"The whole brief as text. Needed unless name names an existing zooid."},"name":{"type":"string","minLength":1,"description":"Someone already here, by name: a zooid, or an active persona of that label becoming one. Any other name is refused: a new zooid's name comes from its brief."},"spawner":{"type":"string","minLength":1,"description":"The spawning persona (label or id): records the declaration."},"here":{"type":"boolean","description":"Live on the MCP server's host: its signing key, the same placement as naming that key with host. The default."},"host":{"type":"string","minLength":1,"description":"Live on the host with this node key (64 hex digits)."},"any_host":{"type":"boolean","description":"Live on whichever host takes it up."},"model_spec":{"type":"string","minLength":1,"description":"Bind this model (hex id): the immutable entity a native runtime names it by in the archive. Without it the node chooses."},"model_label":{"type":"string","minLength":1,"description":"A model label to show. It binds nothing."},"why":{"type":"string","minLength":1,"description":"Why, in words: recorded on the declaration and on a brief revision it records, and on the occurrence a slot submits."},"provider":{"type":"string","enum":["claude","codex","mistral","agy","auto","local"],"description":"The provider its contexts ask for, on the declaration (auto included): the realising host supplies the login. Default: the host's (the latest run's, else claude)."},"effort":{"type":"string","enum":["low","medium","high","xhigh","max"],"description":"The effort its contexts ask for, on the declaration."},"scheduled":{"type":"boolean","description":"Run one hosted Claude or Codex turn, then leave the declaration standing for another slot. Default false."},"relative_workdir":{"type":"string","minLength":1,"description":"A portable working directory on the declaration: a relative path each realising host resolves under its own workdir root ($ZOOID_WORKDIR_ROOT, else $HOME)."},"cover_percent":{"type":"number","exclusiveMinimum":0,"maximum":100,"description":"The cover's wished share of the worker's context window, in percent, on the declaration (e.g. 75). Used when a realising host names no cover of its own."},"window":{"type":"integer","minimum":1,"description":"The worker model's context window in tokens, on the declaration, before any other source. Only used with cover_percent."},"slot":{"type":"string","minLength":1,"description":"Submit one due turn for this slot (e.g. nightly-care/wiki/2026-12-02) under the declaration standing after the spawn: an occurrence. The same slot again submits nothing; the next slot is a new occurrence, which the next context a host starts realises. Only the newest unstarted one is pending."},"slot_workdir":{"type":"string","minLength":1,"description":"With slot: an absolute directory on the MCP server's host for that occurrence's context only. Allowed only while the zooid is placed on this host."}},"required":["spawner"],"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_realise",
        description: "Start one context for a zooid whose one standing declaration places it on the MCP server's host: a headless agent session (Claude by default) in its own systemd user unit that outlives the caller, from the zooid's brief now. It wakes into the shared self plus recollection chosen for the brief; when it ends its report is recorded and the spawner is messaged by the zooid; the run records the declaration it realises. The entry point a host that reads declarations calls; callable by hand while none runs. It starts nothing, and says why, when the zooid is not placed on this host (another host, any host, several declarations standing, none), is at rest, binds a model a provider harness cannot run, or already runs here. workdir, effort, provider and cover default to the zooid's latest run's, then high, claude and the plain cover; a zooid that never ran needs workdir.",
        input_schema: r#"{"type":"object","properties":{"name":{"type":"string","minLength":1,"description":"The zooid's name."},"workdir":{"type":"string","minLength":1,"description":"Directory on the MCP server's host the context begins in."},"effort":{"type":"string","enum":["low","medium","high","xhigh","max"]},"spawner":{"type":"string","minLength":1,"description":"Who is messaged when the context ends (label or id). Default: the latest run's spawner, else the declaration's author."},"provider":{"type":"string","enum":["claude","codex","mistral","agy","auto","local"],"description":"The agent. mistral runs Mistral Large 4 through vibe and bills money per token, capped per run; it is only used when named. agy runs the Antigravity CLI headless on this host's Google login, with its own HOME per zooid and no compaction; only used when named. auto picks whichever of claude and codex the latest fresh quota readings show with the most headroom, never mistral or agy; local runs the host's own executor, configured by SPAWN_LOCAL_EXECUTOR (an argv template with {prompt}, {message}, {name}, {effort}, {script}, {runtime}, {brief} (the zooid's first input: who she is and the brief, without the wake), {spawner} (the spawning persona) and {resume}, the archived node the zooid's history ends at or empty; it reads the prompt on stdin and may write the zooid's closing message to the {message} file, which is optional), and is refused on a host without one, never falling back to a hosted model; SPAWN_LOCAL_MAX_RUNTIME (seconds) optionally bounds a local unit, and a run stopped by it settles as a failure. Default: the zooid's latest run's, else claude."},"cover_percent":{"type":"number","exclusiveMinimum":0,"maximum":100,"description":"The cover's wished share of the worker's context window, in percent, for memories, beliefs and goals together (e.g. 20). Ranked Knowledge pages have an allowance of their own beside the journal's budget. Goals render whole. Sizing is returned and recorded. Default: the latest run's, else 240,000 journal characters, and up to 40,000 of Knowledge readings."},"window":{"type":"integer","minimum":1,"description":"The worker model's context window in tokens, before any other source. Only used with cover_percent."},"declaration":{"type":"string","minLength":1,"description":"The declaration (hex id) the caller observed placing the zooid here; when another stands now, nothing starts."},"first_only":{"type":"boolean","description":"Start nothing when a run already realises the standing declaration. Not asked when an occurrence is realised."},"occurrence":{"type":"string","minLength":1,"description":"The occurrence (hex id) to realise: a due turn its schedule submitted. Nothing starts once a run names it, when a later one superseded it, or when the declaration it was submitted under no longer stands; while a context runs it stays pending. Without it, the zooid's one pending occurrence under its standing declaration, if any, is the one realised."}},"required":["name"],"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_goal",
        description: "Spawn a zooid for a goal, like zooid_spawn: it declares the zooid and where it lives and starts nothing. The brief is rendered from the goal's current revision: its title, its parent chain, its latest notes, and the zooid's authority to note, move and check off that goal itself. The zooid records the goal and the revision, the spawner notes the declaration on the goal, and each realisation (zooid_realise) notes its run there; nothing moves the goal when the zooid ends. A new note on the goal makes a new brief and so a new zooid. Returns the zooid's name.",
        input_schema: r#"{"type":"object","properties":{"goal":{"type":"string","minLength":1,"description":"The goal id or a unique prefix."},"extra":{"type":"string","description":"The spawner's own instructions, appended to the rendered brief."},"spawner":{"type":"string","minLength":1,"description":"The spawning persona (label or id): records the declaration and the goal note."},"here":{"type":"boolean","description":"Live on the MCP server's host: its signing key, the same placement as naming that key with host. The default."},"host":{"type":"string","minLength":1,"description":"Live on the host with this node key (64 hex digits)."},"any_host":{"type":"boolean","description":"Live on whichever host takes it up."},"model_spec":{"type":"string","minLength":1,"description":"Bind this model (hex id): the immutable entity a native runtime names it by in the archive. Without it the node chooses."},"model_label":{"type":"string","minLength":1,"description":"A model label to show. It binds nothing."},"why":{"type":"string","minLength":1,"description":"Why, in words: recorded on the declaration and on a brief revision it records."}},"required":["goal","spawner"],"additionalProperties":false}"#,
    },
    Tool {
        name: "zooid_brief",
        description: "Give an existing zooid another brief, as a step in its lineage. Its first brief stays its identity and stays readable; this records a brief revision following every one standing here, with persona as who recorded it, the time and why. Its next run, by zooid_spawn with that name or by its next context starting by itself, starts from it; a run already going keeps the brief it started with. Starts, stops and asks nothing: the way to change a resting zooid's brief, or to correct one before a host takes it up. zooid_spawn with name and a different brief records the same revision and then spawns. A zooid named by its first brief's hash takes another brief like any other: the name claims nothing about its brief now. When revisions recorded concurrently both stand, the one recorded latest is current, and on equal times the larger brief hash. Recording the brief it already has writes nothing.",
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

/// Where and how, as zooid_spawn and zooid_goal take it.
struct Placing {
    here: bool,
    host: Option<String>,
    any_host: bool,
    model_spec: Option<String>,
    model_label: Option<String>,
    why: Option<String>,
}

macro_rules! placing {
    ($args:expr) => {
        Placing {
            here: $args.here,
            host: $args.host,
            any_host: $args.any_host,
            model_spec: $args.model_spec,
            model_label: $args.model_label,
            why: $args.why,
        }
    };
}

impl Placing {
    fn place(&self) -> Result<PlaceWish> {
        match (self.here, self.host.as_deref(), self.any_host) {
            (_, None, false) => Ok(PlaceWish::Here),
            (false, host, any_host) => PlaceWish::one_of(false, host, any_host, false)
                .map_err(|error| invalid_arguments(format!("{error:#}"))),
            (true, _, _) => Err(invalid_arguments(
                "name at most one place: here, host or any_host",
            )),
        }
    }

    fn declare(self) -> Result<DeclareWish> {
        let model_spec = self
            .model_spec
            .map(|text| {
                Id::from_hex(text.trim()).ok_or_else(|| {
                    invalid_arguments(format!("invalid model specification id {text}"))
                })
            })
            .transpose()?;
        Ok(DeclareWish {
            model_spec,
            model_label: self.model_label,
            reason: self.why,
            launch: Default::default(),
            cover: CoverWish::default(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    #[serde(default)]
    brief: Option<String>,
    #[serde(default)]
    name: Option<String>,
    spawner: String,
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
    provider: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    relative_workdir: Option<String>,
    #[serde(default)]
    scheduled: bool,
    #[serde(default)]
    cover_percent: Option<f64>,
    #[serde(default)]
    window: Option<u64>,
    #[serde(default)]
    slot: Option<String>,
    #[serde(default)]
    slot_workdir: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Goal {
    goal: String,
    #[serde(default)]
    extra: Option<String>,
    spawner: String,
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Realise {
    name: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    spawner: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    cover_percent: Option<f64>,
    #[serde(default)]
    window: Option<u64>,
    #[serde(default)]
    declaration: Option<String>,
    #[serde(default)]
    first_only: bool,
    #[serde(default)]
    occurrence: Option<String>,
}

fn provider(name: Option<&str>) -> Result<Option<Provider>> {
    name.map(|name| Provider::parse(name).map_err(|error| invalid_arguments(format!("{error:#}"))))
        .transpose()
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
    if let Some(occurrence) = launched.occurrence {
        line.push_str(&format!("\nrealises occurrence {occurrence:x}"));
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
    let mut line = spawned.name.clone();
    if let Some(briefing) = &spawned.briefing {
        line.push_str(&format!("\n{}", briefing.line(&spawned.name)));
    }
    line.push_str(&format!("\n{}", spawned.declaring.line(&spawned.name)));
    if let Some(submitted) = &spawned.submitted {
        line.push_str(&format!("\n{}", submitted.line(&spawned.name)));
    }
    if let Some(note) = spawned.goal_note {
        line.push_str(&format!("\nnoted on its goal: {note:x}"));
    }
    for warning in &spawned.warnings {
        line.push_str(&format!("\nwarning: {warning}"));
    }
    line.push_str(&format!(
        "\nnothing started: a host it is placed on starts it (zooid_realise {})",
        spawned.name
    ));
    line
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
                let (brief, name, spawner) = (args.brief, args.name, args.spawner);
                let launch = super::LaunchWish {
                    addressed_only: false,
                    scheduled: args.scheduled,
                    provider: provider(args.provider.as_deref())?,
                    effort: args.effort,
                    relative_workdir: args.relative_workdir,
                };
                if args.window.is_some() && args.cover_percent.is_none() {
                    return Err(invalid_arguments("window needs cover_percent"));
                }
                let cover = CoverWish {
                    percent: args.cover_percent,
                    window: args.window,
                };
                let occurrence = match (args.slot, args.slot_workdir) {
                    (Some(slot), workdir) => Some(super::OccurrenceWish {
                        slot,
                        workdir: workdir.map(PathBuf::from),
                        reason: args.why.clone(),
                    }),
                    (None, Some(_)) => {
                        return Err(invalid_arguments("slot_workdir needs slot"));
                    }
                    (None, None) => None,
                };
                let placing = placing!(args);
                let place = placing.place()?;
                let mut declare = placing.declare()?;
                declare.launch = launch;
                declare.cover = cover;
                let spawned = self.operations()?.spawn(&SpawnRequest {
                    brief,
                    name,
                    place,
                    declare,
                    spawner,
                    occurrence,
                })?;
                out.line(spawned_line(&spawned))
            }
            "zooid_goal" => {
                let args: Goal = decode_arguments(arguments)?;
                let (goal, extra, spawner) = (args.goal, args.extra, args.spawner);
                let placing = placing!(args);
                let place = placing.place()?;
                let spawned = self.operations()?.goal(&GoalRequest {
                    goal,
                    extra,
                    place,
                    declare: placing.declare()?,
                    spawner,
                })?;
                out.line(spawned_line(&spawned))
            }
            "zooid_realise" => {
                let args: Realise = decode_arguments(arguments)?;
                let declaration = args
                    .declaration
                    .map(|text| {
                        Id::from_hex(text.trim()).ok_or_else(|| {
                            invalid_arguments(format!("invalid declaration id {text}"))
                        })
                    })
                    .transpose()?;
                match self.operations()?.realise(&RealiseRequest {
                    name: args.name.clone(),
                    workdir: args.workdir.map(PathBuf::from),
                    effort: args.effort,
                    provider: provider(args.provider.as_deref())?,
                    cover: CoverWish {
                        percent: args.cover_percent,
                        window: args.window,
                    },
                    resident: false,
                    spawner: args.spawner,
                    declaration,
                    first_only: args.first_only,
                    occurrence: args
                        .occurrence
                        .map(|text| {
                            Id::from_hex(text.trim()).ok_or_else(|| {
                                invalid_arguments(format!("invalid occurrence id {text}"))
                            })
                        })
                        .transpose()?,
                    workdir_root: None,
                })? {
                    Realised::Started(launched) => out.line(launched_line(&launched)),
                    Realised::Refused(refusal) => out.line(refusal.line(&args.name)),
                }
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
