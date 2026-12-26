//! The aggregate native faculty catalogue, independent of its transport.
//!
//! A launcher supplies trusted configuration explicitly. Construction and tool
//! discovery do not read environment variables, open a pile or signing key,
//! load a model, or contact an external service.

use anyhow::{bail, Result};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use super::Faculty;
use crate::storage::Storage;
use crate::{
    alarm, archive, body, bootstrap, care, code, cognition, decisions, diagnostics, discord,
    duplex, events, feed, files, goals, habits, hear, home, imagine, knowledge, linkedin, mail,
    memory, message, orient, patience, posture, profiles, quota, reason, relations, rules,
    schema_catalog, search, secrets, spawn, teams, viewer, voice, web, world,
};

/// Trusted launcher configuration, never supplied as MCP tool arguments.
/// Credentials are deliberately not included in a derived debug formatter.
pub struct Config {
    pub pile: PathBuf,
    pub key: Option<PathBuf>,
    pub linkedin_token: Option<String>,
    pub duplex_session: Option<PathBuf>,
    pub hear: Option<hear::ModelConfig>,
    /// World server base URL; the world faculty's default when unset.
    pub world_url: Option<String>,
    /// Session file shared with the `world` CLI; in memory when unset.
    pub world_session: Option<PathBuf>,
    /// Where alarm rungs go; every target unset when not configured.
    pub alarm: alarm::rungs::Settings,
    /// The collection routes an alarm follower inherits.
    pub alarm_routes: Vec<(String, String)>,
}

impl Config {
    /// Configure one pile, leaving optional credentials and model assets unset.
    /// Neither defaults nor construction consult the process environment.
    pub fn new(pile: impl Into<PathBuf>) -> Self {
        Self {
            pile: pile.into(),
            key: None,
            linkedin_token: None,
            duplex_session: None,
            hear: None,
            world_url: None,
            world_session: None,
            alarm: alarm::rungs::Settings::default(),
            alarm_routes: Vec::new(),
        }
    }
}

/// Workspace tools supplied by the embedding node. Presentation is fixed
/// for the prepared prompt. Dispatch resolves the current implementation on
/// the worker, using the authenticated storage passed at call time.
pub trait NativeTools: Send + Sync {
    /// Include unavailable names for historical replay. A selected tool
    /// shadows its built-in even when this run cannot invoke the guest.
    fn definitions(&self) -> &[(super::DynamicTool, bool)];

    /// Return None only when no override is selected, before emitting any
    /// output or performing effects. A failed selected call must never retry.
    fn try_call(
        &self,
        storage: &Storage,
        name: &str,
        arguments: &super::Bytes,
        out: &mut crate::out::Out<'_>,
    ) -> Result<Option<()>>;
}

/// A borrowed presentation of either a registered or a workspace tool.
pub struct ToolView<'a> {
    pub name: &'a str,
    pub description: &'a str,
}

/// Owned native adapters in the aggregate's stable registration order.
/// Protocol/session state belongs to a transport's [`super::Server`], not here.
pub struct Catalog {
    faculties: Vec<Box<dyn Faculty + Send + Sync>>,
    native_tools: Option<Arc<dyn NativeTools>>,
    native_filter: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
    storage: Storage,
    orient: Arc<orient::mcp::Orient>,
}

impl Catalog {
    pub fn new(config: Config) -> Self {
        let storage = Storage::shared(config.pile.clone(), config.key.clone());
        Self::with_storage(config, storage)
    }

    /// Use a launcher-owned shared storage context, including its explicit
    /// network routes. The supplied owner is also the one closed at shutdown.
    pub fn with_storage(config: Config, storage: Storage) -> Self {
        let orient = orient::mcp::Orient::with_storage(storage.clone());
        Self::with_orient(config, storage, orient)
    }

    /// Native model delivery accepts complete results after publication, not
    /// at the generic adapter's output buffer. Select non-consuming Orient
    /// overview/wake/poll schemas on the same registered adapter; next retains
    /// its explicit prepared acceptance. Baseline remains explicit discard.
    pub fn with_native_storage(config: Config, storage: Storage) -> Self {
        let orient = orient::mcp::Orient::with_native_storage(storage.clone());
        Self::with_orient(config, storage, orient)
    }

    fn with_orient(config: Config, storage: Storage, orient: orient::mcp::Orient) -> Self {
        let Config {
            pile: _,
            key: _,
            linkedin_token,
            duplex_session,
            hear: hear_config,
            world_url,
            world_session,
            alarm: alarm_settings,
            alarm_routes,
        } = config;
        let discord = discord::mcp::Discord::with_storage(storage.clone());
        let linkedin = linkedin::mcp::LinkedIn::with_storage(storage.clone());
        let linkedin = match linkedin_token {
            Some(token) => linkedin.with_token(token),
            None => linkedin,
        };
        let orient = Arc::new(orient);
        let faculties: Vec<Box<dyn Faculty + Send + Sync>> = vec![
            Box::new(
                alarm::mcp::Alarm::with_settings(storage.clone(), alarm_settings)
                    .with_follower_routes(alarm_routes),
            ),
            Box::new(archive::mcp::Archive::with_storage(storage.clone())),
            Box::new(body::mcp::Body::with_storage(storage.clone())),
            Box::new(bootstrap::mcp::Bootstrap::with_storage(storage.clone())),
            Box::new(care::mcp::Care::with_storage(storage.clone())),
            Box::new(code::mcp::Code::with_storage(storage.clone())),
            Box::new(cognition::mcp::Cognition::with_storage(storage.clone())),
            Box::new(decisions::mcp::Decisions::with_storage(storage.clone())),
            Box::new(diagnostics::mcp::Diagnostics::with_storage(storage.clone())),
            Box::new(discord),
            Box::new(duplex::mcp::Duplex::new(duplex_session)),
            Box::new(events::mcp::Events::with_storage(storage.clone())),
            Box::new(feed::mcp::FeedMcp::with_storage(storage.clone())),
            Box::new(files::mcp::Files::with_storage(storage.clone())),
            Box::new(goals::mcp::Goals::with_storage(storage.clone())),
            Box::new(habits::mcp::Habits::with_storage(storage.clone())),
            Box::new(hear::mcp::Hear::with_storage(storage.clone(), hear_config)),
            Box::new(home::mcp::Home::with_storage(storage.clone())),
            Box::new(imagine::mcp::Imagine::with_storage(storage.clone())),
            Box::new(knowledge::mcp::Knowledge::with_storage(storage.clone())),
            Box::new(knowledge::health::mcp::KnowledgeHealth::with_storage(
                storage.clone(),
            )),
            Box::new(linkedin),
            Box::new(mail::mcp::Mail::with_storage(storage.clone())),
            Box::new(memory::mcp::Memory::with_storage(storage.clone())),
            Box::new(message::mcp::Message::with_storage(storage.clone())),
            Box::new(orient.clone()),
            Box::new(patience::mcp::Patience::with_storage(storage.clone())),
            Box::new(posture::mcp::Posture::with_storage(storage.clone())),
            Box::new(profiles::mcp::Profiles::with_storage(storage.clone())),
            Box::new(quota::mcp::Quota::with_storage(storage.clone())),
            Box::new(reason::mcp::Reason::with_storage(storage.clone())),
            Box::new(relations::mcp::Relations::with_storage(storage.clone())),
            Box::new(rules::mcp::Rules::with_storage(storage.clone())),
            Box::new(schema_catalog::mcp::Schemas::with_storage(storage.clone())),
            Box::new(search::mcp::Search::with_storage(storage.clone())),
            Box::new(secrets::mcp::Secrets::with_storage(storage.clone())),
            Box::new(teams::mcp::Teams::with_storage(storage.clone())),
            Box::new(viewer::mcp::Viewer::with_storage(storage.clone())),
            Box::new(voice::mcp::Voice::with_storage(storage.clone())),
            Box::new(web::mcp::Web::with_storage(storage.clone())),
            Box::new(world::mcp::WorldTools::new(world_url, world_session)),
            Box::new(spawn::mcp::Spawn::with_storage(storage.clone())),
        ];
        Self {
            faculties,
            native_tools: None,
            native_filter: None,
            storage,
            orient,
        }
    }

    pub fn with_native_tools(mut self, tools: Arc<dyn NativeTools>) -> Self {
        self.native_tools = Some(tools.clone());
        self.restrict_native_tools(move |name| {
            tools
                .definitions()
                .iter()
                .all(|(tool, allowed)| tool.name != name || *allowed)
        })
    }

    /// Select native tools before rendering their schemas. A filtered catalog
    /// without an authenticated storage binding is for discovery only.
    pub fn restrict_native_tools(
        mut self,
        allow: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        let prior = self.native_filter.take();
        self.native_filter = Some(Arc::new(move |name| {
            prior.as_ref().is_none_or(|f| f(name)) && allow(name)
        }));
        self
    }

    fn check_native(&self, name: &str) -> Result<()> {
        if let Some(allow) = &self.native_filter {
            anyhow::ensure!(
                allow(name),
                "tool {name:?} is outside the declared run scope"
            );
            anyhow::ensure!(
                self.storage.run_scope().is_some(),
                "native run is not bound"
            );
        }
        Ok(())
    }

    /// Flush and close the application-owned store after transport shutdown.
    /// Protocol session expiry does not close this shared owner.
    pub fn close(&self) -> Result<()> {
        self.storage.close()
    }

    /// Close storage without losing a transport's error, if it also failed.
    pub fn finish<T>(&self, result: Result<T>) -> Result<T> {
        self.storage.finish(result)
    }

    /// Project the actual registered schemas before preparing a model prompt.
    /// No second registration table or transport initialization is needed.
    pub fn tools(&self) -> impl Iterator<Item = (ToolView<'_>, &str)> {
        self.all_tools().filter(|(tool, _)| {
            self.native_filter
                .as_ref()
                .is_none_or(|allow| allow(tool.name))
        })
    }

    fn all_tools(&self) -> impl Iterator<Item = (ToolView<'_>, &str)> {
        let selected = self
            .native_tools
            .as_ref()
            .map_or(&[][..], |t| t.definitions());
        let builtin = self.faculties.iter().flat_map(|faculty| {
            faculty.tools().iter().map(move |tool| {
                (
                    ToolView {
                        name: tool.name,
                        description: tool.description,
                    },
                    faculty.input_schema(tool),
                )
            })
        });
        builtin
            .filter(move |(tool, _)| !selected.iter().any(|(t, _)| t.name == tool.name))
            .chain(selected.iter().map(|(t, _)| {
                (
                    ToolView {
                        name: &t.name,
                        description: &t.description,
                    },
                    t.input_schema.as_str(),
                )
            }))
    }

    /// Previously recorded calls must remain readable after a move to a
    /// narrower scope. Names alone grant neither discovery nor invocation.
    pub fn hidden_native_names(&self) -> impl Iterator<Item = &str> {
        self.all_tools().filter_map(|(tool, _)| {
            self.native_filter
                .as_ref()
                .is_some_and(|allow| !allow(tool.name))
                .then_some(tool.name)
        })
    }

    /// Invoke the registered adapter directly on an application-owned worker.
    /// Generic operations retain their usual side-effect/Out acceptance rules.
    pub fn invoke(
        &self,
        name: &str,
        arguments: super::Bytes,
        limits: super::Limits,
        cancelled: &AtomicBool,
    ) -> Result<super::NativeResult> {
        self.check_native(name)?;
        if name == "orient_next" {
            bail!("native orient_next requires prepare_next and acknowledgment after publication");
        }
        super::native_argument_budget(&arguments, limits)?;
        let builtin = self
            .faculties
            .iter()
            .find(|faculty| faculty.tools().iter().any(|tool| tool.name == name));
        if builtin.is_none() && !self.tools().any(|(tool, _)| tool.name == name) {
            bail!("unknown registered faculty tool {name:?}");
        }
        super::collect_native(limits.response_bytes, cancelled, |out| {
            if let Some(tools) = &self.native_tools {
                if tools
                    .try_call(&self.storage, name, &arguments, out)?
                    .is_some()
                {
                    return Ok(());
                }
            }
            builtin
                .ok_or_else(|| anyhow::anyhow!("workspace tool {name:?} is no longer selected"))?
                .call(name, arguments, out)
        })
    }

    /// The registered Orient adapter, with deferred native acceptance. Its
    /// continuation shares this Catalog's store; close only after workers join
    /// and every published result has either acknowledged or reported failure.
    pub fn prepare_next(&self, arguments: super::Bytes) -> Result<orient::Next> {
        self.check_native("orient_next")?;
        super::native_argument_budget(&arguments, super::Limits::default())?;
        self.orient.prepare_next(arguments)
    }

    /// Borrow the same adapters for an HTTP listener.
    pub fn registrations(&self) -> Vec<&dyn Faculty> {
        // A raw adapter cannot enforce a per-tool native filter.
        if self.native_filter.is_some() {
            return Vec::new();
        }
        self.faculties
            .iter()
            .map(|faculty| faculty.as_ref() as &dyn Faculty)
            .collect()
    }

    /// Borrow the adapters for the stdio transport, which runs calls
    /// concurrently and so needs them shareable across threads.
    pub fn sync_registrations(&self) -> Vec<&(dyn Faculty + Sync)> {
        // A raw adapter cannot enforce a per-tool native filter.
        if self.native_filter.is_some() {
            return Vec::new();
        }
        self.faculties
            .iter()
            .map(|faculty| faculty.as_ref() as &(dyn Faculty + Sync))
            .collect()
    }
}

/// How a hosted MCP session binds an explicit caller-supplied actor field on a
/// write tool to the authenticated zooid's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerPersonaBinding {
    /// The field names a Relations person (label, alias, or 32-hex ID).
    /// Hosted MCP verifies it against the grant's typed persona `Id` and pins
    /// the argument to the canonical lowercase 32-hex `Id` before passing it
    /// onward so no later lookup can change the actor.
    RelationsId(&'static str),
    /// The field carries a literal persona name string (not a Relations hex
    /// ID, e.g. `discord_say.persona` or session cursor keys). Hosted MCP
    /// verifies it against the grant's identity and preserves the grant's
    /// persona name.
    LiteralName(&'static str),
}

impl CallerPersonaBinding {
    pub fn field(self) -> &'static str {
        match self {
            Self::RelationsId(field) | Self::LiteralName(field) => field,
        }
    }
}

/// Return the actor-attribution argument field that a hosted zooid session must
/// bind to the authenticated run's persona for `tool`, given its parsed JSON
/// argument object.
///
/// Returns `None` for tools without caller-attribution writes, pure read-only
/// inspection tools (`message_list.reader`, `mail_list.persona`, `orient_poll`
/// with `peek != false`), and non-actor `from` fields (timestamps, revision
/// numbers, search filters, `message_ack_all.from` sender filter).
pub fn caller_persona_binding(
    tool: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Option<CallerPersonaBinding> {
    match tool {
        "message_send" | "alarm_raise" | "alarm_ack" | "alarm_resolve" | "alarm_note" => {
            Some(CallerPersonaBinding::RelationsId("from"))
        }
        "message_ack" | "message_ack_all" | "secrets_request_decline" => {
            Some(CallerPersonaBinding::RelationsId("by"))
        }
        "secrets_request_declare" => Some(CallerPersonaBinding::RelationsId("requester")),
        "zooid_spawn" | "zooid_goal" => Some(CallerPersonaBinding::RelationsId("spawner")),
        "discord_exclusive_request"
        | "discord_exclusive_end"
        | "goals_add"
        | "goals_move"
        | "goals_note"
        | "goals_prioritize"
        | "goals_deprioritize"
        | "knowledge_create"
        | "knowledge_edit"
        | "mail_read"
        | "memory_create"
        | "memory_correct"
        | "orient_baseline"
        | "orient_next"
        | "orient_show"
        | "orient_wake"
        | "relations_tie_add"
        | "relations_tie_end"
        | "relations_tie_correct"
        | "zooid_brief"
        | "zooid_despawn" => Some(CallerPersonaBinding::RelationsId("persona")),
        "orient_poll" => {
            if arguments.get("peek").and_then(|v| v.as_bool()) == Some(false) {
                Some(CallerPersonaBinding::RelationsId("persona"))
            } else {
                None
            }
        }
        "discord_say"
        | "archive_replay_start"
        | "archive_replay_stop"
        | "archive_replay"
        | "memory_consolidate_start"
        | "memory_consolidate_stop"
        | "memory_consolidate"
        | "memory_replay_start"
        | "memory_replay_stop"
        | "memory_replay" => Some(CallerPersonaBinding::LiteralName("persona")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn caller_persona_binding_classifies_every_catalog_tool() {
        let catalog = Catalog::new(Config::new("/nonexistent/catalog-schema-check.pile"));
        let actor_like_fields: BTreeSet<&str> = [
            "from",
            "by",
            "persona",
            "reader",
            "requester",
            "spawner",
            "author",
            "actor",
        ]
        .into_iter()
        .collect();
        let non_actor_or_readonly: BTreeSet<(&str, &str)> = [
            // Read-only peer inspection (kept open across hosted zooids).
            ("mail_list", "persona"),
            ("message_list", "reader"),
            // Configured rule-template spawner (who the rule names when it later
            // fires, not necessarily the zooid installing or updating the rule).
            ("rules_idle_install", "spawner"),
            ("rules_peer_silence_install", "spawner"),
            ("rules_schedule_install", "spawner"),
            // Non-actor `from` fields (timestamps, revision indexes, filters).
            ("archive_replay_start", "from"),
            ("events_add", "from"),
            ("events_list", "from"),
            ("feed_coverage", "from"),
            ("knowledge_diff", "from"),
            ("mail_fetch", "from"),
            ("memory_replay_start", "from"),
            ("message_ack_all", "from"),
        ]
        .into_iter()
        .collect();

        let empty_args = serde_json::Map::new();
        let mut consuming_orient_args = serde_json::Map::new();
        consuming_orient_args.insert("peek".to_owned(), serde_json::Value::Bool(false));

        let mut seen_tools = BTreeSet::new();
        for (tool, schema_json) in catalog.tools() {
            seen_tools.insert(tool.name);
            let schema: serde_json::Value = serde_json::from_str(schema_json)
                .unwrap_or_else(|err| panic!("invalid JSON schema for {}: {err}", tool.name));
            let props = schema
                .get("properties")
                .and_then(|v| v.as_object())
                .unwrap_or_else(|| panic!("missing properties object for {}", tool.name));

            let binding = if tool.name == "orient_poll" {
                assert_eq!(caller_persona_binding(tool.name, &empty_args), None);
                let mut peek_true = serde_json::Map::new();
                peek_true.insert("peek".to_owned(), serde_json::Value::Bool(true));
                assert_eq!(caller_persona_binding(tool.name, &peek_true), None);
                caller_persona_binding(tool.name, &consuming_orient_args)
            } else {
                caller_persona_binding(tool.name, &empty_args)
            };

            if let Some(bound) = binding {
                assert!(
                    props.contains_key(bound.field()),
                    "caller_persona_binding({:?}) named {:?}, which is absent from its schema",
                    tool.name,
                    bound.field()
                );
            }

            for prop in props.keys() {
                if !actor_like_fields.contains(prop.as_str()) {
                    continue;
                }
                let is_bound = binding.is_some_and(|b| b.field() == prop.as_str());
                let is_explicitly_exempt =
                    non_actor_or_readonly.contains(&(tool.name, prop.as_str()));
                assert!(
                    is_bound ^ is_explicitly_exempt,
                    "tool {:?} property {:?} must be classified as either bound or explicitly non-actor/read-only (bound={is_bound}, exempt={is_explicitly_exempt})",
                    tool.name,
                    prop
                );
            }
        }

        // Every explicitly exempt entry must still correspond to a real tool.
        for (tool_name, _) in &non_actor_or_readonly {
            assert!(
                seen_tools.contains(tool_name),
                "exempt tool {tool_name:?} is no longer in Catalog"
            );
        }
    }
}
