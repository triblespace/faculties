//! One shared composition for the dashboard, focused CLI wrappers and MCP.

use super::{Target, Viewer};
use crate::widgets::{
    BranchTimeline, CodeViewer, ColonyViewer, DecisionsPanel, DiagnosticsViewer, DiscordViewer, EventsViewer,
    FilesViewer, GoalsBoard, KnowledgeHealthViewer, KnowledgeViewer, MailViewer,
    MemoryViewer, MessagesPanel, ProfilesViewer, RelationsViewer, RulesViewer,
    SchemasViewer, SourceKey, StorageState, TeamsViewer, TimelineSource, WidgetContext,
};
use triblespace::prelude::Id;
use GORBIE::prelude::*;
use GORBIE::state::StateId;

impl Target {
    pub(crate) fn sources(self) -> &'static [SourceKey] {
        match self {
            Self::Dashboard => &SourceKey::ALL,
            Self::Schemas => &[SourceKey::Schemas],
            Self::Colony => &crate::widgets::colony::SOURCES,
            Self::Discord => &[SourceKey::Discord],
            Self::Files => &[SourceKey::Files],
            Self::Code => &[SourceKey::Code],
            Self::KnowledgeHealth => &[SourceKey::Knowledge],
            Self::Profiles => &[SourceKey::Profiles],
            Self::Memory => &[SourceKey::Memory],
            Self::Messages => &[SourceKey::Messages],
            Self::Events => &[SourceKey::Events],
            Self::Teams => &[SourceKey::Teams],
            Self::Diagnostics => &[SourceKey::Diagnostics],
            Self::Rules => &crate::widgets::rules::INPUTS,
            Self::Quota => &[SourceKey::Quota],
        }
    }
}

/// Add the original ordered cards against the same shared lazy storage state.
/// Arguments are native values; no argv, environment or process exit is read
/// here. Storage retains its frozen observation and dependency closure rules.
pub fn compose(nb: &mut NotebookCtx, viewer: &Viewer, target: Target) {
    let storage = nb.state(
        "storage",
        || StorageState::with_storage(viewer.storage.clone(), target.sources().iter().copied()),
        move |ctx, st| {
            if target == Target::Dashboard {
                ctx.set_default_section_open(false);
            }
            st.top_bar(ctx);
        },
    );

    compose_hosted(nb, target, Standalone { storage });
}

/// File navigation against the exact observation clicked in the viewer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostAction {
    KnowledgeLink(String),
    Entity(Id),
}

impl HostAction {
    /// Resolve an export without access to the host's writer. Embedded hosts
    /// revalidate the workspace before writing a preview or invoking the OS.
    pub fn open_with(
        self,
        sources: WidgetContext<'_>,
        before_export: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let files = sources
            .dataset(SourceKey::Files)
            .ok_or_else(|| "Files are unavailable.".to_owned())?;
        match self {
            Self::KnowledgeLink(selector) => {
                KnowledgeViewer::open_file_with(files, &selector, before_export)
            }
            Self::Entity(entity) => FilesViewer::open_entity_with(files, entity, before_export),
        }
    }
}

/// Supplies one frozen render boundary and its selection generation. App hosts
/// perform storage observation and actions on their own worker. This
/// interface never chooses a pile, workspace, identity or service.
pub trait Host: Clone + 'static {
    fn with_context(
        &self,
        ctx: &mut CardCtx<'_>,
        render: impl FnOnce(
            &mut CardCtx<'_>,
            WidgetContext<'_>,
            u64,
            &mut dyn FnMut(HostAction) -> Result<(), String>,
        ),
    );
}

#[derive(Clone)]
struct Standalone {
    storage: StateId<StorageState>,
}

impl Host for Standalone {
    fn with_context(
        &self,
        ctx: &mut CardCtx<'_>,
        render: impl FnOnce(
            &mut CardCtx<'_>,
            WidgetContext<'_>,
            u64,
            &mut dyn FnMut(HostAction) -> Result<(), String>,
        ),
    ) {
        let mut state = self.storage.read_mut(ctx);
        let sources = state.context();
        render(ctx, sources, 0, &mut |action| action.open_with(sources, || Ok(())));
    }
}

struct Selected<T> {
    generation: Option<u64>,
    value: T,
}

impl<T> Selected<T> {
    fn for_generation(&mut self, generation: u64, init: impl FnOnce() -> T) -> &mut T {
        if self.generation != Some(generation) {
            self.value = init();
            self.generation = Some(generation);
        }
        &mut self.value
    }
}

/// One card over the host's context. `inputs` are the sources the card
/// reads: a read of one that could not load every foundation is said above
/// the card, so a partial answer is never taken for the whole one.
fn card<H, T, I, F>(
    nb: &mut NotebookCtx,
    host: H,
    key: &str,
    inputs: &'static [SourceKey],
    init: I,
    mut render: F,
) where
    H: Host,
    T: Send + Sync + 'static,
    I: Fn() -> T + Copy + 'static,
    F: FnMut(
            &mut CardCtx<'_>,
            &mut T,
            WidgetContext<'_>,
            &mut dyn FnMut(HostAction) -> Result<(), String>,
        ) + 'static,
{
    nb.state(
        key,
        || Selected {
            generation: None,
            value: init(),
        },
        move |ctx, state| {
            host.with_context(ctx, |ctx, sources, generation, open| {
                // egui keeps presses, focus and edit history outside the panel.
                // Give them the same lifetime, including a return between paints.
                ctx.push_id(generation, |ctx| {
                    partial_inputs(ctx, sources, inputs);
                    render(ctx, state.for_generation(generation, init), sources, open);
                });
            });
        },
    );
}

/// Each distinct note of the inputs' reads, as one small line.
fn partial_inputs(ctx: &mut CardCtx<'_>, sources: WidgetContext<'_>, inputs: &[SourceKey]) {
    let mut seen = std::collections::BTreeSet::new();
    for note in inputs.iter().flat_map(|key| sources.notes(*key)) {
        if seen.insert(note.as_str()) {
            ctx.ui_mut().small(format!("Showing what is here: {note}"));
        }
    }
}

/// The same ordered cards for standalone notebooks and workspace hosts.
/// The host renders its own selector before these cards.
pub fn compose_hosted(nb: &mut NotebookCtx, target: Target, host: impl Host) {
    if target == Target::Dashboard || target == Target::Profiles {
        card(
            nb,
            host.clone(),
            "profiles",
            &[SourceKey::Profiles],
            ProfilesViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(profiles) = sources.dataset(SourceKey::Profiles) else {
                    return;
                };
                let Some(secrets) = sources.secrets() else {
                    return;
                };
                panel.render(ctx, profiles, secrets);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Colony {
        card(
            nb,
            host.clone(),
            "colony",
            &crate::widgets::colony::SOURCES,
            ColonyViewer::default,
            |ctx, panel, sources, _| {
                panel.render(ctx, sources);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Rules {
        card(
            nb,
            host.clone(),
            "rules",
            &crate::widgets::rules::INPUTS,
            RulesViewer::default,
            |ctx, panel, sources, _| {
                panel.render(ctx, sources);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Quota {
        card(
            nb,
            host.clone(),
            "quota",
            &[],
            crate::widgets::QuotaViewer::default,
            |ctx, panel, sources, _| panel.render(ctx, sources),
        );
    }

    if target == Target::Dashboard {
        card(
            nb,
            host.clone(),
            "timeline",
            &[
                SourceKey::Goals,
                SourceKey::Messages,
                SourceKey::Knowledge,
                SourceKey::Reason,
                SourceKey::Archive,
            ],
            || {
                BranchTimeline::multi(vec![
                    TimelineSource::Goals {
                        key: SourceKey::Goals,
                        label: "goals".to_owned(),
                    },
                    TimelineSource::LocalMessages {
                        key: SourceKey::Messages,
                        label: "local".to_owned(),
                    },
                    TimelineSource::Knowledge {
                        key: SourceKey::Knowledge,
                        label: "knowledge".to_owned(),
                    },
                    TimelineSource::Reason {
                        key: SourceKey::Reason,
                        label: "reason".to_owned(),
                    },
                    TimelineSource::Archive {
                        key: SourceKey::Archive,
                        label: "archive".to_owned(),
                    },
                ])
            },
            move |ctx, tl, sources, _open| {
                tl.render(ctx, &sources);
            },
        );
    }

    if target == Target::Dashboard || target == Target::KnowledgeHealth {
        card(
            nb,
            host.clone(),
            "knowledge-health",
            &[SourceKey::Knowledge],
            KnowledgeHealthViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Knowledge) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard {
        card(
            nb,
            host.clone(),
            "knowledge",
            &[SourceKey::Knowledge],
            KnowledgeViewer::default,
            move |ctx, knowledge, sources, open| {
                let Some(view) = sources.dataset(SourceKey::Knowledge) else {
                    return;
                };
                knowledge.render_with_file_action(
                    ctx,
                    view,
                    sources.dataset(SourceKey::Files),
                    |selector| open(HostAction::KnowledgeLink(selector.to_owned())),
                );
            },
        );
    }

    if target == Target::Dashboard {
        card(
            nb,
            host.clone(),
            "goals",
            &[SourceKey::Goals],
            GoalsBoard::default,
            move |ctx, goals, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Goals) else {
                    return;
                };
                goals.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard {
        card(
            nb,
            host.clone(),
            "decisions",
            &[SourceKey::Decisions],
            DecisionsPanel::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Decisions) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard {
        card(
            nb,
            host.clone(),
            "mail",
            &[SourceKey::Mail],
            MailViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Mail) else {
                    return;
                };
                panel.render(ctx, view, sources.dataset(SourceKey::Relations));
            },
        );
    }

    if target == Target::Dashboard || target == Target::Events {
        card(
            nb,
            host.clone(),
            "events",
            &[SourceKey::Events],
            EventsViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Events) else {
                    return;
                };
                panel.render(ctx, view, sources.dataset(SourceKey::Relations));
            },
        );
    }

    if target == Target::Dashboard || target == Target::Messages {
        card(
            nb,
            host.clone(),
            "messages",
            &[SourceKey::Messages],
            MessagesPanel::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Messages) else {
                    return;
                };
                panel.render(ctx, view, sources.dataset(SourceKey::Relations));
            },
        );
    }

    if target == Target::Dashboard || target == Target::Discord {
        card(
            nb,
            host.clone(),
            "discord",
            &[SourceKey::Discord],
            DiscordViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Discord) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Teams {
        card(
            nb,
            host.clone(),
            "teams",
            &[SourceKey::Teams],
            TeamsViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Teams) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard {
        card(
            nb,
            host.clone(),
            "relations",
            &[SourceKey::Relations],
            RelationsViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Relations) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Memory {
        card(
            nb,
            host.clone(),
            "memory",
            &[SourceKey::Memory],
            MemoryViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Memory) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Files {
        card(
            nb,
            host.clone(),
            "files",
            &[SourceKey::Files],
            FilesViewer::default,
            move |ctx, panel, sources, open| {
                let Some(view) = sources.dataset(SourceKey::Files) else {
                    return;
                };
                panel.render_with_file_action(ctx, view, |entity| open(HostAction::Entity(entity)));
            },
        );
    }

    if target == Target::Dashboard || target == Target::Code {
        card(
            nb,
            host.clone(),
            "code",
            &[SourceKey::Code],
            CodeViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Code) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Diagnostics {
        card(
            nb,
            host.clone(),
            "diagnostics",
            &[SourceKey::Diagnostics],
            DiagnosticsViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(cognition) = sources.dataset(SourceKey::Diagnostics) else {
                    return;
                };
                let Some(profiles) = sources.dataset(SourceKey::Profiles) else {
                    return;
                };
                let Some(secrets) = sources.secrets() else {
                    return;
                };
                let Some(relations) = sources.dataset(SourceKey::Relations) else {
                    return;
                };
                let Some(messages) = sources.dataset(SourceKey::Messages) else {
                    return;
                };
                panel.render(ctx, cognition, profiles, secrets, relations, messages);
            },
        );
    }

    if target == Target::Dashboard || target == Target::Schemas {
        card(
            nb,
            host.clone(),
            "schemas",
            &[SourceKey::Schemas],
            SchemasViewer::default,
            move |ctx, panel, sources, _open| {
                let Some(view) = sources.dataset(SourceKey::Schemas) else {
                    return;
                };
                panel.render(ctx, view);
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_actions_require_the_clicked_files_view_before_export() {
        let state = StorageState::for_sources("unused.pile", [SourceKey::Goals]);
        for action in [
            HostAction::Entity(triblespace::prelude::genid().id),
            HostAction::KnowledgeLink("missing".into()),
        ] {
            let error = action
                .open_with(state.loaded_context(), || panic!("export without a Files view"))
                .unwrap_err();
            assert_eq!(error, "Files are unavailable.");
        }
    }

    #[test]
    fn selection_generation_resets_navigation_even_when_returning_to_same_workspace() {
        let mut selected = Selected {
            generation: None,
            value: vec![99],
        };
        selected.for_generation(1, Vec::new).push(10);
        assert_eq!(selected.for_generation(1, Vec::new), &[10]);
        assert!(selected.for_generation(2, Vec::new).is_empty());
        selected.value.push(20);
        assert!(selected.for_generation(3, Vec::new).is_empty());
    }

    #[test]
    fn focused_inputs_keep_the_original_roots_and_storage_owns_dependencies() {
        assert_eq!(Target::Dashboard.sources(), &SourceKey::ALL);
        assert_eq!(Target::Colony.sources(), &crate::widgets::colony::SOURCES);
        assert_eq!(Target::Rules.sources(), &crate::widgets::rules::INPUTS);
        for (target, source) in [
            (Target::Schemas, SourceKey::Schemas),
            (Target::Discord, SourceKey::Discord),
            (Target::Files, SourceKey::Files),
            (Target::Code, SourceKey::Code),
            (Target::KnowledgeHealth, SourceKey::Knowledge),
            (Target::Profiles, SourceKey::Profiles),
            (Target::Memory, SourceKey::Memory),
            (Target::Messages, SourceKey::Messages),
            (Target::Events, SourceKey::Events),
            (Target::Teams, SourceKey::Teams),
            (Target::Diagnostics, SourceKey::Diagnostics),
            (Target::Quota, SourceKey::Quota),
        ] {
            assert_eq!(target.sources(), &[source]);
        }
    }
}
