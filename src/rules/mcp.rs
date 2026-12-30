//! Rules MCP tools: malleable, FKMP-certified Avalanche views over frozen collection snapshots.
//!
//! Exposes `rules_view_seed`, `rules_view_list`, `rules_view_show`,
//! `rules_view_publish`, and `rules_view_run` so any zooid can follow an MCP
//! result back to its editable Avalanche definition, publish a superseding
//! revision without rebuilding binaries, and compare pinned revisions against
//! the same saved observation with zero intermediate pile writes.

use std::path::PathBuf;

use anybytes::Bytes;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;

use super::view as mv;
use crate::mcp::{decode_arguments, Faculty, Tool};
use crate::out::Out;
use crate::schemas;
use crate::schemas::rules::DEFAULT_SCOPE_ID as RULES_SCOPE_ID;
use crate::storage::{stored_canonical_facts_view, Storage};

const TOOLS: &[Tool] = &[
    Tool {
        name: "rules_idle_install",
        description: "Activate the idle rule with a fixed brief and its spawner, or keep an exact legacy placement.",
        input_schema: r#"{"type":"object","properties":{"brief":{"type":"string","minLength":1},"spawner":{"type":"string","minLength":1},"zooid":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"},"declaration":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"},"host":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},"seconds":{"type":"integer","minimum":1}},"required":["host","seconds"],"oneOf":[{"required":["brief","spawner"]},{"required":["zooid","declaration"]}],"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_idle_list",
        description: "List every committed goal (goals recorded as doing included, and goals with any committed head among concurrent statuses) with no standing blocker note whose whole subtree is currently quiet for the installed interval. Recheck before acting. Returns goal IDs for goals_show.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_peer_silence_install",
        description: "Install or update this host's peer-silence Avalanche watch over swarm_health with a fixed brief, spawner, silence threshold in seconds, and explicit peer endpoints (64 hex for legacy, keyed: followed by 64 hex for signing-key handles) (empty peers disarms this host's watch).",
        input_schema: r#"{"type":"object","properties":{"brief":{"type":"string","minLength":1},"spawner":{"type":"string","minLength":1},"host":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},"seconds":{"type":"integer","minimum":1},"peers":{"type":"array","items":{"type":"string","pattern":"^(keyed:)?[0-9a-fA-F]{64}$"}}},"required":["brief","spawner","host","seconds","peers"],"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_peer_silence_list",
        description: "List every watched peer on this host whose latest swarm_health report is currently past the installed silence deadline. Recheck before acting.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_schedule_install",
        description: "Install or update a host-scoped clock-driven scheduled-occurrence Avalanche rule (cadence: \"daily HH:MM <IANA-TZ>\" or \"every <duration>\"). Places the zooid on this host with provider (default \"auto\") and submits one deterministic slot occurrence each time the schedule comes due.",
        input_schema: r#"{"type":"object","properties":{"schedule_key":{"type":"string","minLength":1},"cadence":{"type":"string","minLength":1},"host":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},"spawner":{"type":"string","minLength":1},"name":{"type":"string","minLength":1},"brief":{"type":"string","minLength":1},"provider":{"type":"string","enum":["claude","codex","mistral","agy","auto","local"],"default":"auto"},"effort":{"type":"string","enum":["low","medium","high","xhigh","max"]},"relative_workdir":{"type":"string","minLength":1},"scheduled":{"type":"boolean","default":false},"why":{"type":"string","minLength":1}},"required":["schedule_key","cadence","host","spawner"],"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_schedule_disable",
        description: "Disable (disarm) a scheduled-occurrence rule by key on this host without disturbing other schedules or rules.",
        input_schema: r#"{"type":"object","properties":{"schedule_key":{"type":"string","minLength":1},"host":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"}},"required":["schedule_key","host"],"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_schedule_list",
        description: "List every active scheduled-occurrence rule on this host with its cadence, target zooid, provider, and next due slot.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_view_seed",
        description: "Publish a built-in seed malleable Avalanche view (`quota-summary` default, or `habit-due`) into the workspace's `rules` collection and return its pinned `view_revision` ID.",
        input_schema: r#"{"type":"object","properties":{"view":{"type":"string","enum":["quota-summary","habit-due"],"default":"quota-summary"}},"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_view_list",
        description: "List stored malleable Avalanche view revisions in the workspace's `rules` collection, marking current register heads (`[head]`).",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_view_show",
        description: "Project one stored malleable view revision (`revision`, 32-hex ID) back into exact editable Avalanche `.rules` source text so it can be inspected and adapted.",
        input_schema: r#"{"type":"object","properties":{"revision":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"}},"required":["revision"],"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_view_publish",
        description: "Parse editable Avalanche `.rules` source text, statically certify FKMP WeaklyAcyclic termination (refusing PotentialAvalanche and DynamicProgram), and publish a new malleable view revision (optionally superseding an earlier revision) without rebuilding any binary.",
        input_schema: r#"{"type":"object","properties":{"name":{"type":"string","minLength":1},"source":{"type":"string","minLength":1},"supersedes":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"}},"required":["name","source"],"additionalProperties":false}"#,
    },
    Tool {
        name: "rules_view_run",
        description: "Evaluate a pinned malleable view revision ephemerally in a fresh in-memory reactive::Environment over frozen `rules` and `readings` collection snapshots plus explicit demand targets or a snapshot-boundary `seed` (`latest_quota`, `active_habits`, `open_decisions`) and `as_of` timestamp. Writes zero bytes to the pile and returns answers alongside the pinned `view_revision` ID. `collection` defaults to the seed's collection (or `quota`) and accepts `quota`, `goals`, `habits`, `decisions`, `knowledge`, `rules`, `code`, `paper_review`, or any 32-hex scope ID.",
        input_schema: r#"{"type":"object","properties":{"revision":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"},"targets":{"type":"array","items":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"},"default":[]},"seed":{"type":"string","enum":["latest_quota","active_habits","open_decisions"]},"collection":{"type":"string"},"as_of":{"type":"integer"},"budget":{"type":"integer","minimum":1,"default":1024}},"required":["revision"],"additionalProperties":false}"#,
    },
];

/// Resolve a named collection or explicit 32-hex scope ID for read-only view snapshots.
pub fn resolve_collection_scope(spec: &str) -> Result<Id> {
    let trimmed = spec.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "quota" => Ok(schemas::quota::DEFAULT_SCOPE_ID),
        "goals" | "compass" => Ok(schemas::compass::DEFAULT_SCOPE_ID),
        "habits" | "habit" => Ok(schemas::habit::DEFAULT_SCOPE_ID),
        "decisions" | "decide" => Ok(schemas::decide::DEFAULT_SCOPE_ID),
        "knowledge" | "wiki" => Ok(schemas::wiki::DEFAULT_SCOPE_ID),
        "rules" => Ok(schemas::rules::DEFAULT_SCOPE_ID),
        "code" => Ok(schemas::code::DEFAULT_SCOPE_ID),
        "paper_review" | "paper-review" => Ok(schemas::paper_review::DEFAULT_SCOPE_ID),
        _ => Id::from_hex(trimmed).with_context(|| {
            format!(
                "unknown collection {spec:?}; expected quota, goals, habits, decisions, knowledge, rules, code, paper_review, or a 32-hex scope ID"
            )
        }),
    }
}

fn default_seed_view() -> String {
    "quota-summary".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedArguments {
    #[serde(default = "default_seed_view")]
    view: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArguments {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdleInstall {
    brief: Option<String>,
    spawner: Option<String>,
    zooid: Option<String>,
    declaration: Option<String>,
    host: String,
    seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerSilenceInstall {
    brief: String,
    spawner: String,
    host: String,
    seconds: u64,
    peers: Vec<String>,
}

fn default_schedule_provider() -> String {
    "auto".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleInstall {
    schedule_key: String,
    cadence: String,
    host: String,
    spawner: String,
    name: Option<String>,
    brief: Option<String>,
    #[serde(default = "default_schedule_provider")]
    provider: String,
    effort: Option<String>,
    relative_workdir: Option<String>,
    #[serde(default)]
    scheduled: bool,
    why: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleDisable {
    schedule_key: String,
    host: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowArguments {
    revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishArguments {
    name: String,
    source: String,
    supersedes: Option<String>,
}

fn default_budget() -> usize {
    1024
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArguments {
    revision: String,
    #[serde(default)]
    targets: Vec<String>,
    seed: Option<String>,
    collection: Option<String>,
    as_of: Option<i64>,
    #[serde(default = "default_budget")]
    budget: usize,
}

pub struct Rules {
    storage: Storage,
}

impl Rules {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }

    pub fn with_storage(storage: Storage) -> Self {
        Self { storage }
    }
}

fn parse_id(label: &str, raw: &str) -> Result<Id> {
    Id::from_hex(raw.trim()).with_context(|| format!("invalid 32-hex {label} id {raw:?}"))
}

impl Faculty for Rules {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::rules::DEFAULT_SCOPE_ID]
    }

    fn call(&self, name: &str, arguments: Bytes, output: &mut Out<'_>) -> Result<()> {
        match name {
            "rules_idle_install" => {
                let args: IdleInstall = decode_arguments(arguments)?;
                let host = crate::spawn::declaration::parse_host(&args.host)?;
                match (args.brief, args.spawner, args.zooid, args.declaration) {
                    (Some(brief), Some(spawner), None, None) => super::idle::install_brief(
                        &self.storage,
                        &brief,
                        &spawner,
                        host,
                        args.seconds,
                    )?,
                    (None, None, Some(zooid), Some(declaration)) => {
                        let zooid = parse_id("zooid", &zooid)?;
                        let declaration = parse_id("declaration", &declaration)?;
                        super::idle::install(
                            &self.storage,
                            zooid,
                            declaration,
                            host,
                            args.seconds,
                        )?;
                        return output.line(format!(
                            "Idle rule active for {zooid:x} under {declaration:x} after {} seconds",
                            args.seconds
                        ));
                    }
                    _ => {
                        anyhow::bail!("choose brief and spawner, or a legacy zooid and declaration")
                    }
                }
                output.line(format!(
                    "Idle rule active for the fixed brief after {} seconds",
                    args.seconds
                ))
            }
            "rules_idle_list" => {
                let _: EmptyArguments = decode_arguments(arguments)?;
                let goals = super::idle::list(&self.storage, crate::clock::now()?)?;
                if goals.is_empty() {
                    return output.line("No current quiet goals.");
                }
                for id in goals {
                    output.line(format!("{id:x}"))?;
                }
                Ok(())
            }
            "rules_peer_silence_install" => {
                let args: PeerSilenceInstall = decode_arguments(arguments)?;
                let host = crate::spawn::declaration::parse_host(&args.host)?;
                let peers: Vec<_> = args
                    .peers
                    .iter()
                    .map(|raw| raw.parse())
                    .collect::<Result<_>>()?;
                super::peer_silence::install(
                    &self.storage,
                    &args.brief,
                    &args.spawner,
                    host,
                    args.seconds,
                    &peers,
                )?;
                if peers.is_empty() {
                    output.line(format!(
                        "Peer-silence watch disarmed on {} (0 watched peers)",
                        &args.host[..12]
                    ))
                } else {
                    output.line(format!(
                        "Peer-silence watch active on {} for {} peer(s) after {} seconds",
                        &args.host[..12],
                        peers.len(),
                        args.seconds
                    ))
                }
            }
            "rules_peer_silence_list" => {
                let _: EmptyArguments = decode_arguments(arguments)?;
                let status = super::peer_silence::list(&self.storage, crate::clock::now()?)?;
                if !status.installed {
                    return output.line("No peer-silence watch installed on this host.");
                }
                if status.silent.is_empty() && status.never_reported.is_empty() {
                    return output.line("No current silent peers.");
                }
                for peer in status.silent {
                    let full = peer.peer;
                    let alert = peer
                        .open_alert
                        .map(|id| format!(" alert={id:x}"))
                        .unwrap_or_default();
                    output.line(format!(
                        "silent {full} report={:x} age={}s{alert}",
                        peer.report, peer.age_seconds
                    ))?;
                }
                for peer in status.never_reported {
                    output.line(format!("never_reported {peer}"))?;
                }
                Ok(())
            }
            "rules_schedule_install" => {
                let args: ScheduleInstall = decode_arguments(arguments)?;
                let host = crate::spawn::declaration::parse_host(&args.host)?;
                let cadence: super::schedule::Cadence = args.cadence.parse()?;
                let provider = crate::spawn::Provider::parse(&args.provider)?;
                let anchor = super::schedule::install(
                    &self.storage,
                    &super::schedule::ScheduleSpec {
                        key: args.schedule_key.clone(),
                        cadence: cadence.clone(),
                        host,
                        spawner: args.spawner,
                        name: args.name,
                        brief: args.brief,
                        provider,
                        effort: args.effort,
                        relative_workdir: args.relative_workdir,
                        scheduled: args.scheduled,
                        reason: args.why,
                    },
                )?;
                output.line(format!(
                    "Schedule {:?} active on {} (anchor={anchor:x}, cadence={cadence}, provider={})",
                    args.schedule_key.trim(),
                    &args.host[..12],
                    provider.name()
                ))
            }
            "rules_schedule_disable" => {
                let args: ScheduleDisable = decode_arguments(arguments)?;
                let host = crate::spawn::declaration::parse_host(&args.host)?;
                let disabled = super::schedule::disable(&self.storage, host, &args.schedule_key)?;
                if disabled {
                    output.line(format!(
                        "Schedule {:?} disabled on {}",
                        args.schedule_key.trim(),
                        &args.host[..12]
                    ))
                } else {
                    output.line(format!(
                        "Schedule {:?} was not active on {}",
                        args.schedule_key.trim(),
                        &args.host[..12]
                    ))
                }
            }
            "rules_schedule_list" => {
                let _: EmptyArguments = decode_arguments(arguments)?;
                let schedules = super::schedule::list(&self.storage, crate::clock::now()?)?;
                if schedules.is_empty() {
                    return output.line("No active schedules on this host.");
                }
                for item in schedules {
                    let target = item
                        .name
                        .as_deref()
                        .map(|n| format!("{n} ({:x})", item.zooid))
                        .unwrap_or_else(|| format!("{:x}", item.zooid));
                    let effort = item
                        .effort
                        .as_deref()
                        .map(|e| format!(" effort={e}"))
                        .unwrap_or_default();
                    let workdir = item
                        .relative_workdir
                        .as_deref()
                        .map(|w| format!(" workdir={w}"))
                        .unwrap_or_default();
                    let mode = if item.scheduled {
                        " scheduled=true"
                    } else {
                        ""
                    };
                    let due = item
                        .latest_due_slot
                        .as_deref()
                        .map(|slot| {
                            format!(
                                " latest_due={slot}({})",
                                if item.latest_due_submitted {
                                    "submitted"
                                } else {
                                    "pending"
                                }
                            )
                        })
                        .unwrap_or_default();
                    output.line(format!(
                        "{}  cadence=\"{}\"  zooid={target}  provider={}{effort}{workdir}{mode}{due}  next={} @ {}",
                        item.key,
                        item.cadence,
                        item.provider.name(),
                        item.next_slot,
                        item.next_due_at
                    ))?;
                }
                Ok(())
            }
            "rules_view_seed" => {
                let args: SeedArguments = decode_arguments(arguments)?;
                let (view_name, source) = match args.view.as_str() {
                    "quota-summary" => ("quota-summary", mv::quota_summary_v1_source()),
                    "habit-due" => ("habit-due", mv::habit_due_v1_source()),
                    other => {
                        bail!("unknown seed view {other:?}; expected quota-summary or habit-due")
                    }
                };
                let compiled = mv::compile_view_revision(view_name, &source, None)?;
                super::publish_view(&self.storage, compiled.fragment)?;
                output.line(format!(
                    "seeded {view_name} view_revision={:x} ({} rule(s), WeaklyAcyclic)",
                    compiled.view_revision,
                    compiled.rule_revisions.len()
                ))
            }
            "rules_view_list" => {
                let _args: EmptyArguments = decode_arguments(arguments)?;
                let views = super::read_scope(&self.storage, RULES_SCOPE_ID, |facts, snapshot| {
                    Ok(mv::list_views(&facts, Some(snapshot)))
                })?;
                if views.is_empty() {
                    output.line("no malleable views stored")
                } else {
                    for v in views {
                        let head = if v.is_head { " [head]" } else { "" };
                        let label = v.name.as_deref().unwrap_or("<unnamed>");
                        output.line(format!(
                            "{:x}  {label}  ({} rule(s)){head}",
                            v.view_revision,
                            v.rule_revisions.len()
                        ))?;
                    }
                    Ok(())
                }
            }
            "rules_view_show" => {
                let args: ShowArguments = decode_arguments(arguments)?;
                let rev = parse_id("view revision", &args.revision)?;
                let source = super::read_scope(&self.storage, RULES_SCOPE_ID, |facts, _| {
                    mv::render_view_source(&facts, rev)
                })?;
                output.text(source)
            }
            "rules_view_publish" => {
                let args: PublishArguments = decode_arguments(arguments)?;
                let supersedes = args
                    .supersedes
                    .as_deref()
                    .map(|raw| parse_id("supersedes", raw))
                    .transpose()?;
                let compiled = mv::compile_view_revision(&args.name, &args.source, supersedes)?;
                super::publish_view(&self.storage, compiled.fragment)?;
                output.line(format!(
                    "published {:?} view_revision={:x} ({} rule(s), WeaklyAcyclic)",
                    args.name,
                    compiled.view_revision,
                    compiled.rule_revisions.len()
                ))
            }
            "rules_view_run" => {
                let args: RunArguments = decode_arguments(arguments)?;
                let parsed_seed = args
                    .seed
                    .as_deref()
                    .map(mv::SnapshotSeed::parse)
                    .transpose()?;
                if args.targets.is_empty() && parsed_seed.is_none() {
                    bail!("rules_view_run requires either non-empty targets or seed");
                }
                let rev = parse_id("view revision", &args.revision)?;
                let mut target_ids: Vec<Id> = args
                    .targets
                    .iter()
                    .map(|raw| parse_id("target", raw))
                    .collect::<Result<_>>()?;
                let collection_name = args
                    .collection
                    .as_deref()
                    .unwrap_or_else(|| parsed_seed.map_or("quota", |s| s.default_collection()));
                let readings_scope = resolve_collection_scope(collection_name)?;
                let as_of = match args.as_of {
                    Some(secs) => crate::quota::unix_point(secs)?,
                    None => crate::clock::point_now()?,
                };
                let (rules_facts, readings_facts, extra_facts) =
                    self.storage.with_authored(|writer, runtime| {
                        let node = writer.key().id();
                        let store = writer.store();
                        let rules_root = self.storage.open_collection_read_as(
                            store,
                            RULES_SCOPE_ID,
                            &node,
                            runtime,
                        )?;
                        let readings_root = self.storage.open_collection_read_as(
                            store,
                            readings_scope,
                            &node,
                            runtime,
                        )?;
                        let snapshot = store.snapshot()?;
                        let rf = stored_canonical_facts_view(&snapshot, rules_root)?;
                        let df =
                            super::related_facts_read(&snapshot, readings_root, rules_root, &rf)?;
                        let mut extra = TribleSet::new();
                        if let Some(seed_kind) = parsed_seed {
                            let seeded =
                                mv::seed_snapshot_demands(seed_kind, &df, Some(&snapshot))?;
                            target_ids.extend(seeded.targets);
                            extra += seeded.extra_facts;
                        }
                        Ok((rf, df, extra))
                    })?;
                let result = mv::evaluate_view_with_extra(
                    &rules_facts,
                    rev,
                    &readings_facts,
                    &extra_facts,
                    &target_ids,
                    as_of,
                    args.budget,
                )?;
                output.text(mv::render_eval_result(&result))
            }
            other => bail!("Rules MCP has no tool {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::mcp::Quota as QuotaMcp;
    use triblespace::core::repo::pile::Pile;

    fn invoke(faculty: &dyn Faculty, tool: &str, args: serde_json::Value) -> Result<String> {
        let mut text = String::new();
        let mut collect = |part: crate::out::Part| -> Result<()> {
            if let crate::out::Part::Text { text: chunk } = part {
                text.push_str(&chunk);
            }
            Ok(())
        };
        let mut out = Out::new(&mut collect);
        faculty.call(tool, Bytes::from(args.to_string().into_bytes()), &mut out)?;
        Ok(text)
    }

    #[test]
    fn switched_views_sign_new_revisions_and_evaluate_legacy_readings() -> Result<()> {
        use crate::storage::{Author, KeyedWriteRefused};
        use serde_json::json;
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rules.pile");
        let key = dir.path().join("self.key");
        std::fs::File::create(&path)?;
        crate::storage::initialize_signer(&path, Some(&key))?;
        let storage = Storage::new(path.clone(), Some(key.clone()));
        let route = |scope| {
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                Ok(storage
                    .open_collection_read_as(writer.store(), scope, &node, runtime)?
                    .handle())
            })
        };
        let rules = Rules::with_storage(storage.clone());
        invoke(&rules, "rules_view_seed", json!({"view":"habit-due"}))?;
        let old = route(RULES_SCOPE_ID)?;
        let reading = invoke(
            &QuotaMcp::with_storage(storage.clone()),
            "quota_record",
            json!({
                "provider":"claude", "account":"test", "window_secs":1000, "used":41.0,
                "resets_at":1765501000, "observed_at":1765500330, "host":"sky"
            }),
        )?;
        let target = reading
            .split_whitespace()
            .nth(1)
            .unwrap()
            .trim_end_matches(':');
        let quota = route(schemas::quota::DEFAULT_SCOPE_ID)?;
        std::fs::rename(
            &key,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let pinned = |root| {
            Rules::with_storage(
                storage.clone().with_collections(
                    [
                        (RULES_SCOPE_ID, root),
                        (schemas::quota::DEFAULT_SCOPE_ID, quota),
                    ]
                    .into_iter()
                    .collect(),
                ),
            )
        };
        let legacy = pinned(old);
        let before = invoke(&legacy, "rules_view_list", json!({}))?;
        assert!(before.contains("habit-due"));
        let err = invoke(&legacy, "rules_view_seed", json!({})).unwrap_err();
        assert!(err.downcast_ref::<KeyedWriteRefused>().is_some(), "{err:#}");
        assert_eq!(invoke(&legacy, "rules_view_list", json!({}))?, before);

        let seeded = invoke(&rules, "rules_view_seed", json!({}))?;
        let rev = seeded
            .split_once("view_revision=")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap();
        let current = route(RULES_SCOPE_ID)?;
        assert_ne!(old, current);
        let switched = pinned(current);
        let source = invoke(&switched, "rules_view_show", json!({"revision":rev}))?;
        invoke(
            &switched,
            "rules_view_publish",
            json!({
                "name":"edited", "source":source, "supersedes":rev
            }),
        )?;
        let bytes = std::fs::metadata(&path)?.len();
        let result = invoke(
            &switched,
            "rules_view_run",
            json!({
                "revision":rev, "targets":[target], "as_of":1765500330
            }),
        )?;
        assert!(result.contains("used=41.00%"), "{result}");
        assert_eq!(std::fs::metadata(&path)?.len(), bytes);
        storage.with_authored(|writer, _| {
            let Author::Keyed(author) = writer.author() else {
                panic!("expected switched key")
            };
            let commits = writer.store().snapshot()?.keyed_commits(current)?;
            assert_eq!(commits.len(), 2);
            assert!(commits.iter().all(|commit| commit.public_key() == author));
            Ok(())
        })
    }

    #[test]
    fn mcp_two_zooid_malleable_quota_view_roundtrip_writes_zero_pile_bytes_on_run() {
        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("malleable.pile");
        let key_path = dir.path().join("malleable.key");
        {
            std::fs::File::create(&pile_path).unwrap();
            let pile = Pile::open(&pile_path).unwrap();
            pile.close().unwrap();
        }
        let _signing = triblespace::core::signing_key_file::init(&key_path).unwrap();
        let storage = Storage::new(pile_path.clone(), Some(key_path));
        let quota = QuotaMcp::with_storage(storage.clone());
        let rules = Rules::with_storage(storage);

        let t0 = 1_765_500_000i64;
        let as_of = t0 + 330;
        let resets = t0 + 1_000;

        // 1. Record saved Quota reading #1 (41% used, 33% elapsed) through Quota MCP.
        let rec1 = invoke(
            &quota,
            "quota_record",
            serde_json::json!({
                "provider": "claude",
                "account": "digest-mcp",
                "window_secs": 1000,
                "used": 41.0,
                "resets_at": resets,
                "observed_at": as_of,
                "host": "sky"
            }),
        )
        .unwrap();
        let obs1 = rec1
            .split_whitespace()
            .nth(1)
            .unwrap()
            .trim_end_matches(':')
            .to_owned();
        assert_eq!(obs1.len(), 32, "{rec1}");

        // 2. Seed v1 via Rules MCP and run it ephemerally.
        let seeded = invoke(&rules, "rules_view_seed", serde_json::json!({})).unwrap();
        let v1 = seeded
            .split("view_revision=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned();

        let bytes_before = std::fs::metadata(&pile_path).unwrap().len();
        let run_v1 = invoke(
            &rules,
            "rules_view_run",
            serde_json::json!({
                "revision": v1,
                "targets": [obs1],
                "as_of": as_of
            }),
        )
        .unwrap();
        let bytes_after = std::fs::metadata(&pile_path).unwrap().len();
        assert_eq!(
            bytes_before, bytes_after,
            "ephemeral run must write 0 bytes"
        );
        assert!(run_v1.contains(&format!("view_revision: {v1}")), "{run_v1}");
        assert!(run_v1.contains("used=41.00%"), "{run_v1}");
        assert!(!run_v1.contains("elapsed="), "{run_v1}");

        // 3. Second zooid follows view_revision from run_v1 to editable source via MCP.
        let followed_rev = run_v1
            .lines()
            .find_map(|l| l.strip_prefix("view_revision: "))
            .unwrap()
            .trim();
        let shown = invoke(
            &rules,
            "rules_view_show",
            serde_json::json!({"revision": followed_rev}),
        )
        .unwrap();
        assert!(shown.contains("operation POSITIVE;"), "{shown}");

        // 4. Publish v2 adding elapsed_percent + pace_delta via MCP (no binary rebuild).
        let [r_v2, c0, c1, c2, c3, c4, c5, c6, c7, c8, c9, c10, c11, c12, c13] =
            std::array::from_fn(|_| *genid());
        let [t_dem, t_obs, t_now, t_used, t_win, t_resets, t_rem, t_elapsed, t_frac, t_hundred, t_elapsed_pct, t_delta, t_ans] =
            std::array::from_fn(|_| *genid());
        let v2_src = format!(
            r#"
alias r_v2 = id"{r_v2:x}";
alias c0 = id"{c0:x}"; alias c1 = id"{c1:x}"; alias c2 = id"{c2:x}"; alias c3 = id"{c3:x}";
alias c4 = id"{c4:x}"; alias c5 = id"{c5:x}"; alias c6 = id"{c6:x}"; alias c7 = id"{c7:x}";
alias c8 = id"{c8:x}"; alias c9 = id"{c9:x}"; alias c10 = id"{c10:x}"; alias c11 = id"{c11:x}";
alias c12 = id"{c12:x}"; alias c13 = id"{c13:x}";
alias t_dem = id"{t_dem:x}"; alias t_obs = id"{t_obs:x}"; alias t_now = id"{t_now:x}";
alias t_used = id"{t_used:x}"; alias t_win = id"{t_win:x}"; alias t_resets = id"{t_resets:x}";
alias t_rem = id"{t_rem:x}"; alias t_elapsed = id"{t_elapsed:x}"; alias t_frac = id"{t_frac:x}";
alias t_hundred = id"{t_hundred:x}"; alias t_elapsed_pct = id"{t_elapsed_pct:x}";
alias t_delta = id"{t_delta:x}"; alias t_ans = id"{t_ans:x}";
rule @r_v2 {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_obs);
  matches @c1 (?t_dem @demand_as_of ?t_now);
  matches @c2 (?t_obs @quota_used_percent ?t_used);
  matches @c3 (?t_obs @quota_window ?t_win);
  matches @c4 (?t_obs @quota_resets_at ?t_resets);
  literal ?t_hundred f64(100.0);
  compute @c5 NS_TAI_DIFF(?t_resets, ?t_now) -> ?t_rem;
  compute @c6 NS_DURATION_SUB(?t_win, ?t_rem) -> ?t_elapsed;
  compute @c7 NS_DURATION_RATIO_F64(?t_elapsed, ?t_win) -> ?t_frac;
  compute @c8 F64_MUL(?t_frac, ?t_hundred) -> ?t_elapsed_pct;
  compute @c9 F64_SUB(?t_used, ?t_elapsed_pct) -> ?t_delta;
  core @c10 (?t_ans @answers ?t_dem);
  emits @c11 (?t_ans @quota_used_percent ?t_used);
  emits @c12 (?t_ans @elapsed_percent ?t_elapsed_pct);
  emits @c13 (?t_ans @pace_delta ?t_delta);
}}
"#
        );
        let pub_v2 = invoke(
            &rules,
            "rules_view_publish",
            serde_json::json!({
                "name": "quota-summary",
                "source": v2_src,
                "supersedes": v1
            }),
        )
        .unwrap();
        let v2 = pub_v2
            .split("view_revision=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned();

        // 5. Live quota moves to 72%; run BOTH pinned v1 and v2 on original obs1.
        let _ = invoke(
            &quota,
            "quota_record",
            serde_json::json!({
                "provider": "claude",
                "account": "digest-mcp",
                "window_secs": 1000,
                "used": 72.0,
                "resets_at": resets,
                "observed_at": t0 + 600,
                "host": "sky"
            }),
        )
        .unwrap();

        let bytes_before_cmp = std::fs::metadata(&pile_path).unwrap().len();
        let cmp_v1 = invoke(
            &rules,
            "rules_view_run",
            serde_json::json!({"revision": v1, "targets": [obs1], "as_of": as_of}),
        )
        .unwrap();
        let cmp_v2 = invoke(
            &rules,
            "rules_view_run",
            serde_json::json!({"revision": v2, "targets": [obs1], "as_of": as_of}),
        )
        .unwrap();
        let bytes_after_cmp = std::fs::metadata(&pile_path).unwrap().len();
        assert_eq!(bytes_before_cmp, bytes_after_cmp);
        assert!(
            cmp_v1.contains("used=41.00%") && !cmp_v1.contains("elapsed="),
            "{cmp_v1}"
        );
        assert!(
            cmp_v2.contains("used=41.00%")
                && cmp_v2.contains("elapsed=33.00%")
                && cmp_v2.contains("pace_delta=+8.00pp"),
            "{cmp_v2}"
        );

        // 5b. Calling rules_view_run with seed="latest_quota" needs zero manual target IDs
        //     and automatically picks the newer 72% reading!
        let seeded_latest = invoke(
            &rules,
            "rules_view_run",
            serde_json::json!({"revision": v2, "seed": "latest_quota", "as_of": t0 + 600}),
        )
        .unwrap();
        assert!(
            seeded_latest.contains("used=72.00%") && seeded_latest.contains("elapsed=60.00%"),
            "{seeded_latest}"
        );
        assert_eq!(
            std::fs::metadata(&pile_path).unwrap().len(),
            bytes_after_cmp
        );

        // 5c. Seed habit-due view via MCP too.
        let seeded_habit = invoke(
            &rules,
            "rules_view_seed",
            serde_json::json!({"view": "habit-due"}),
        )
        .unwrap();
        assert!(
            seeded_habit.contains("seeded habit-due view_revision="),
            "{seeded_habit}"
        );

        // 6. Cyclic runaway edit refused through MCP.
        let [r_bad, b0, b1, b2, bx, bn, b1lit, bnext] = std::array::from_fn(|_| *genid());
        let bad = format!(
            r#"
alias r = id"{r_bad:x}";
alias c0 = id"{b0:x}"; alias c1 = id"{b1:x}"; alias c2 = id"{b2:x}";
alias tx = id"{bx:x}"; alias tn = id"{bn:x}"; alias t1 = id"{b1lit:x}"; alias tnext = id"{bnext:x}";
rule @r {{
  operation POSITIVE;
  matches @c0 (?tx @pace_delta ?tn);
  literal ?t1 f64(1.0);
  compute @c1 F64_ADD(?tn, ?t1) -> ?tnext;
  emits @c2 (?tx @pace_delta ?tnext);
}}
"#
        );
        let err = invoke(
            &rules,
            "rules_view_publish",
            serde_json::json!({"name": "runaway", "source": bad}),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("PotentialAvalanche"), "{err:#}");
    }

    #[test]
    fn mcp_schedule_install_list_and_disable_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("sched.pile");
        let key_path = dir.path().join("sched.key");
        {
            std::fs::File::create(&pile_path).unwrap();
            Pile::open(&pile_path).unwrap().close().unwrap();
        }
        let signer = triblespace::core::signing_key_file::init(&key_path).unwrap();
        let host_hex = hex::encode(signer.verifying_key().to_bytes());
        let storage = Storage::new(pile_path, Some(key_path));
        crate::relations::Relations::with_storage(storage.clone())
            .add(
                crate::relations::ProfileInput {
                    label: "agent-owner".into(),
                    affinities: vec!["zooid".into()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
        let rules = Rules::with_storage(storage);

        let empty = invoke(&rules, "rules_schedule_list", serde_json::json!({})).unwrap();
        assert!(empty.contains("No active schedules"), "{empty}");

        let installed = invoke(
            &rules,
            "rules_schedule_install",
            serde_json::json!({
                "schedule_key": "daily-read",
                "cadence": "daily 07:30 Europe/Berlin",
                "host": host_hex,
                "spawner": "agent-owner",
                "brief": "Read today's feed and despawn.",
                "effort": "medium",
                "relative_workdir": "scratch/daily-read",
                "why": "morning digest"
            }),
        )
        .unwrap();
        assert!(installed.contains("provider=auto"), "{installed}");
        assert!(
            installed.contains("daily 07:30 Europe/Berlin"),
            "{installed}"
        );

        let listed = invoke(&rules, "rules_schedule_list", serde_json::json!({})).unwrap();
        assert!(listed.contains("daily-read"), "{listed}");
        assert!(listed.contains("provider=auto"), "{listed}");
        assert!(listed.contains("effort=medium"), "{listed}");
        assert!(listed.contains("workdir=scratch/daily-read"), "{listed}");

        let disabled = invoke(
            &rules,
            "rules_schedule_disable",
            serde_json::json!({
                "schedule_key": "daily-read",
                "host": host_hex
            }),
        )
        .unwrap();
        assert!(disabled.contains("disabled"), "{disabled}");

        let after = invoke(&rules, "rules_schedule_list", serde_json::json!({})).unwrap();
        assert!(after.contains("No active schedules"), "{after}");
    }
}
