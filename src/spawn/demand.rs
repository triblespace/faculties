//! Start or contact the zooid of a fixed brief. The ordinary Message is the
//! durable input. Its observed placement is the precondition for retrying
//! the second collection publication after an interrupted write.

use anyhow::{ensure, Context, Result};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::*;

use super::declaration::{declaration_fragment, declared_view, DeclarationFacts};
use super::occurrence::{occurrence_fragment, occurrences_of, Disposition, OccurrenceFacts};
use super::operations::{observe_scope, scope_facts};
use super::{CoverWish, HostKey, IntervalValue, LaunchWish, Place, Spawn};
use crate::message::{message_fragment, Recipient};
use crate::relations::{ProfileInput, Relations};
use crate::schemas::{
    message::{local, DEFAULT_SCOPE_ID as MESSAGE, KIND_MESSAGE_ID},
    spawn::{spawn as attrs, DEFAULT_SCOPE_ID as SPAWN, KIND_RUN},
};

/// A Message names the same zooid and event before placement is committed.
/// Only a declaration witnesses that the second publication happened.
pub(crate) fn applied_declarations(
    facts: &impl TriblePattern,
    zooid: Id,
    event: Id,
) -> impl Iterator<Item = Id> + '_ {
    find!(d: Id, pattern!(facts, [{ ?d @
        metadata::tag: crate::schemas::spawn::KIND_DECLARATION,
        attrs::zooid: zooid,
        attrs::demand_event: event,
    }]))
}

/// Parameters for one idempotent Message-first demand (`Spawn::demand_with`).
pub(crate) struct DemandOptions<'a> {
    /// Pre-resolved zooid identity (required when targeting an existing named
    /// zooid without a brief; otherwise derived from `brief`).
    pub zooid: Option<Id>,
    /// Explicit zooid or persona name, if any.
    pub name: Option<&'a str>,
    /// Brief text for a brief-named or newly declared zooid.
    pub brief: Option<&'a str>,
    pub author: Id,
    pub host: HostKey,
    pub event: Id,
    pub body: &'a str,
    pub now: IntervalValue,
    pub previous_policy: &'a [Id],
    /// Launch wish applied when creating a fresh declaration (birth or waking
    /// from `Place::Rest`, or replacing a legacy scheduled policy).
    pub launch: LaunchWish,
    pub reason: Option<&'a str>,
}

impl Spawn {
    pub(crate) fn demand(
        &self,
        brief: &str,
        author: Id,
        host: HostKey,
        event: Id,
        body: &str,
        now: IntervalValue,
        previous_policy: &[Id],
    ) -> Result<()> {
        self.demand_with(&DemandOptions {
            zooid: None,
            name: None,
            brief: Some(brief),
            author,
            host,
            event,
            body,
            now,
            previous_policy,
            launch: LaunchWish {
                rights: None,
                scheduled: false,
                addressed_only: true,
                provider: Some(super::Provider::Auto),
                effort: None,
                relative_workdir: None,
            },
            reason: None,
        })
    }

    pub(crate) fn demand_with(&self, opts: &DemandOptions<'_>) -> Result<()> {
        let author = opts.author;
        let host = opts.host;
        let event = opts.event;
        let body = opts.body;
        let now = opts.now;
        let previous_policy = opts.previous_policy;

        let (naming_facts, zooid, target_name, _lock) = match opts.brief {
            Some(brief) => {
                let (mut core_facts, brief_zooid, handle) = super::spawn_core(brief)?;
                let zooid = opts.zooid.unwrap_or(brief_zooid);
                if zooid == brief_zooid {
                    let naming = self.naming(zooid, handle, author, opts.name)?;
                    let lock = self.zooid_lock(&naming.name)?;
                    let naming = self.naming(zooid, handle, author, opts.name)?;
                    if naming.fresh {
                        core_facts += super::name_fragment(zooid, &naming.name, naming.origin);
                    }
                    (core_facts, zooid, naming.name, lock)
                } else {
                    let target_name = opts
                        .name
                        .context("existing zooid demand requires its name")?
                        .to_owned();
                    let lock = self.zooid_lock(&target_name)?;
                    (Fragment::empty(), zooid, target_name, lock)
                }
            }
            None => {
                let zooid = opts
                    .zooid
                    .context("demand requires either brief or existing zooid id")?;
                let target_name = opts
                    .name
                    .context("existing zooid demand requires its name")?
                    .to_owned();
                let lock = self.zooid_lock(&target_name)?;
                (Fragment::empty(), zooid, target_name, lock)
            }
        };
        let storage = self.storage();
        // Check both publication routes before creating anyone's inbox.
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            ensure!(
                node.place().map(|place| place.to_inline()) == Some(host),
                "demand belongs to another host"
            );
            for scope in [MESSAGE, SPAWN] {
                let root =
                    storage.open_collection_write_as(writer.store(), scope, &node, runtime)?;
                writer.preflight_write(root, runtime)?;
                storage.open_collection_read_as(writer.store(), scope, &node, runtime)?;
            }
            Ok(())
        })?;
        let slot = format!("demand/{event:x}");
        let eligible = observe_scope(storage, SPAWN, "demand placement", |facts, reader, _| {
            let heads = declared_view(facts, reader, zooid).heads;
            Ok(match heads.as_slice() {
                [] => true,
                [head] => {
                    matches!(head.single_place()?, Place::Rest)
                        || head.single_place()? == Place::Host(host)
                }
                _ => false,
            })
        })?;
        if !eligible {
            return Ok(());
        }
        let relations = Relations::with_storage(storage.clone());
        self.active_persona(&format!("{author:x}"))?;
        let person = match relations.person_state(&target_name)? {
            Some(existing) => existing.person,
            None => {
                relations
                    .add(
                        ProfileInput {
                            label: target_name.clone(),
                            affinities: vec!["zooid".into()],
                            ..Default::default()
                        },
                        None,
                        &[],
                    )?
                    .person
            }
        };
        let message = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let spawn_root =
                storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?;
            let (reader, state) = scope_facts(writer, runtime, spawn_root, "demand placement")?;
            let heads = declared_view(&state, &reader, zooid).heads;
            let expected = match heads.as_slice() {
                [] => None,
                [head] => match head.single_place()? {
                    Place::Rest => Some(head.id),
                    Place::Host(h) if h == host => Some(head.id),
                    _ => return Ok(None),
                },
                _ => return Ok(None),
            };
            let root = storage.open_collection_write_as(writer.store(), MESSAGE, &node, runtime)?;
            let (_, messages) = scope_facts(writer, runtime, root, "demand message")?;
            let mut matching = find!(id: Id, pattern!(&messages, [{ ?id @
                metadata::tag: KIND_MESSAGE_ID, attrs::demand_event: event,
                attrs::zooid: zooid, local::to: person,
            }]));
            if let Some(message) = matching.next() {
                ensure!(matching.next().is_none(), "conflicting demand messages");
                let bases = find!(base: Id, pattern!(&messages, [{message @ attrs::under: ?base}]));
                let mut applied = applied_declarations(&state, zooid, event).peekable();
                let same = if applied.peek().is_some() {
                    applied.eq(expected)
                } else {
                    bases.eq(expected)
                };
                return Ok(same.then_some((message, expected)));
            }
            let (mut fragment, message) =
                message_fragment(author, &Recipient::Person(person), body, now);
            fragment += entity! { ExclusiveId::force_ref(&message) @
                attrs::demand_event: event, attrs::zooid: zooid, attrs::under?: expected,
            };
            writer.commit(root, fragment)?;
            writer.ensure_downstream(root)?;
            writer.store().flush()?;
            Ok(Some((message, expected)))
        })?;
        let Some((message, expected)) = message else {
            return Ok(());
        };
        #[cfg(test)]
        if super::declaration::interrupt_demand_publication() {
            anyhow::bail!("interrupted after demand message");
        }
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let root = storage.open_collection_write_as(writer.store(), SPAWN, &node, runtime)?;
            let (reader, state) = scope_facts(writer, runtime, root, "demand placement")?;
            let heads = declared_view(&state, &reader, zooid).heads;
            if !heads.iter().map(|head| head.id).eq(expected) {
                return Ok(());
            }

            let presented = crate::orient::Orient::already_presented_in(
                storage, writer, runtime, person, message,
            )?;
            let applied = expected
                .is_some_and(|id| exists!(pattern!(&state, [{ id @ attrs::demand_event: event }])));
            if presented && applied {
                return Ok(());
            }
            let here = heads
                .first()
                .filter(|head| head.single_place().ok() == Some(Place::Host(host)));
            let active =
                find!(run: Id, pattern!(&state, [{ ?run @ metadata::tag: KIND_RUN, attrs::of: zooid }]))
                    .any(|run| !exists!(pattern!(&state, [{ run @ metadata::finished_at: _?end }])));
            let replace =
                here.is_some_and(|head| head.scheduled && previous_policy.contains(&head.id));
            if replace
                && (active
                    || occurrences_of(&state, &reader, zooid).iter().any(|o| {
                        o.under.iter().any(|d| Some(*d) == expected)
                            && matches!(o.disposition, Disposition::Pending)
                    }))
            {
                // Let the old rule's final submitted turn settle under its own policy.
                return Ok(());
            }
            let new_head = here.is_none() || replace;
            let mut fragment = naming_facts;
            let target = if new_head {
                if presented && here.is_none() {
                    return Ok(());
                }
                let mut launch = match here {
                    Some(head) => {
                        let mut launch = head.launch()?;
                        launch.addressed_only = opts.launch.addressed_only;
                        launch.scheduled = opts.launch.scheduled;
                        if opts.launch.provider.is_some() {
                            launch.provider = opts.launch.provider;
                        }
                        launch
                    }
                    None => opts.launch.clone(),
                };
                launch.rights = super::rights::Rights::inherit(launch.rights, &heads)?;
                if launch.rights.is_none() && storage.selected_workspace().is_some() {
                    launch.rights = Some(super::rights::Rights::primary(storage)?);
                }
                let cover = match here {
                    Some(head) => head.cover()?,
                    None => CoverWish::default(),
                };
                let (declaration, id) = declaration_fragment(&DeclarationFacts {
                    zooid,
                    place: Place::Host(host),
                    model_spec: None,
                    follows: expected.into_iter().collect(),
                    launch,
                    cover,
                    author: Some(author),
                    declared_at: Some(now),
                    host_label: None,
                    model_label: None,
                    reason: opts.reason.map(str::to_owned),
                    despawn: false,
                    report: None,
                });
                fragment += declaration;
                id
            } else {
                expected.expect("a standing declaration")
            };

            // Placement already starts a first context after birth or rest for a
            // non-scheduled declaration. A previously realised placement needs a
            // slot only when no open listener can receive the Message. A
            // scheduled one-shot declaration carries its initial slot atomically
            // in the same commit as the declaration so placement sees one start.
            let slot_handle = super::text_handle(&slot);
            let already_submitted = exists!(pattern!(&state, [{ _?submitted @
                metadata::tag: crate::schemas::spawn::KIND_OCCURRENCE,
                attrs::zooid: zooid, attrs::slot: slot_handle,
            }]));
            let mut submit = false;
            if let Some(head) = here {
                if !presented && (!active || head.scheduled) && !already_submitted {
                    let lineage = super::declaration::since_rest(&state, head.id);
                    submit = find!(d: Id, pattern!(&state, [{ _?run @ metadata::tag: KIND_RUN,
                        attrs::of: zooid, attrs::realises: ?d }]))
                    .any(|d| lineage.contains(&d));
                }
            } else if opts.launch.scheduled && !presented && !already_submitted {
                submit = true;
            }
            if submit {
                fragment += occurrence_fragment(&OccurrenceFacts {
                    zooid,
                    slot,
                    under: Some(target),
                    local: None,
                    author: Some(author),
                    submitted_at: Some(now),
                    reason: Some(body.to_owned()),
                })
                .0;
            } else if applied && !new_head {
                return Ok(());
            }
            fragment += entity! { ExclusiveId::force_ref(&target) @ attrs::demand_event: event };
            writer.commit(root, fragment)?;
            writer.ensure_downstream(root)?;
            writer.store().flush()?;
            Ok(())
        })
    }
}
