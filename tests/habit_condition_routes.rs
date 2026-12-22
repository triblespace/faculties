//! A Habit condition runs in the collections the evaluating storage selected,
//! never in whatever collection variables the evaluating process inherited.
//!
//! Two workspaces route Habit, Compass and Relations to roots with
//! workspace-qualified names (as a NodeStore creates them, not the canonical
//! faculty names an environment override must carry), and the evaluating
//! process inherits a conflicting ambient environment. Each selected
//! workspace's condition is due only when its child receives that workspace's
//! exact `FACULTIES_WORKSPACE`, `TRIBLESPACE_KEY`, and routed collection
//! handles (and never the ambient conflicting values).
use std::path::PathBuf;
use std::process::Command;

use faculties::habits::mcp::Habits;
use faculties::mcp::Faculty;
use faculties::out::{Out, Part};
use faculties::schemas::{config::config, workspace as attrs};
use faculties::storage::{initialize_signer, Storage};
use serde_json::json;
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::prelude::*;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

struct Selected {
    revision: Id,
    habit: String,
    compass: String,
    relations: String,
}

#[test]
fn habit_condition_routes_child_helper() {
    let Ok(pile) = std::env::var("FACULTIES_HABIT_ROUTES_PILE") else {
        return;
    };
    let key = std::env::var("FACULTIES_HABIT_ROUTES_KEY").unwrap();
    let workspace = std::env::var("FACULTIES_HABIT_ROUTES_WS").unwrap();
    let revision = Id::from_hex(&workspace).unwrap();
    let storage = faculties::cli_workspace::WorkspaceArgs {
        workspace: Some(revision),
    }
    .storage(PathBuf::from(pile), Some(PathBuf::from(key)))
    .unwrap();
    let adapter = Habits::with_storage(storage);
    let mut out = String::new();
    if let Err(error) = adapter.call(
        "habit_due",
        b"{}".to_vec().into(),
        &mut Out::new(&mut |part| {
            if let Part::Text { text } = part {
                out.push_str(&text);
            }
            Ok(())
        }),
    ) {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
    print!("{out}");
}

#[test]
fn a_condition_child_reads_the_selected_workspace_never_the_ambient_routes() {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("node.pile");
    let key = directory.path().join("node.key");
    std::fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();

    // Two workspaces, each routing Habit, Compass and Relations to roots of
    // its own whose names are qualified by the workspace; and the ambient,
    // canonical Compass and Relations roots this node would open by default.
    let (selected, ambient_compass, ambient_relations) =
        Storage::new(pile.clone(), Some(key.clone()))
            .with_pile(|pile, signer| {
                let policy = faculties::collection_names::private_policy(signer.verifying_key());
                let mut selected = Vec::new();
                let mut fragment = Fragment::default();
                for name in ["workspace-a", "workspace-b"] {
                    let revision = genid();
                    let mut route = |scope: Id, role: &str| -> anyhow::Result<String> {
                        let root = pile.collection(&format!("{name}/{role}"), policy.clone())?;
                        fragment += entity! { &revision @ attrs::workspace_route*:
                        entity! { config::anchor: scope, config::selects: root.handle() } };
                        Ok(hex::encode(root.handle().raw))
                    };
                    let habit = route(faculties::schemas::habit::DEFAULT_SCOPE_ID, "habit")?;
                    let compass = route(faculties::schemas::compass::DEFAULT_SCOPE_ID, "compass")?;
                    let relations =
                        route(faculties::schemas::relations::DEFAULT_SCOPE_ID, "relations")?;
                    fragment += entity! { &revision @
                        metadata::tag: attrs::WORKSPACE, config::anchor: genid().id,
                        attrs::enrolled: true, metadata::name: name,
                    };
                    selected.push(Selected {
                        revision: revision.id,
                        habit,
                        compass,
                        relations,
                    });
                }
                let config = pile.collection(faculties::config::COLLECTION_NAME, policy)?;
                pile.commit(config, signer, fragment)?;
                let compass = faculties::collection_names::open(
                    pile,
                    faculties::schemas::compass::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                let relations = faculties::collection_names::open(
                    pile,
                    faculties::schemas::relations::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                Ok((
                    selected,
                    hex::encode(compass.handle().raw),
                    hex::encode(relations.handle().raw),
                ))
            })
            .unwrap();

    for (index, workspace) in selected.iter().enumerate() {
        let revision = format!("{:X}", workspace.revision);
        let condition = format!(
            "when test \"$FACULTIES_WORKSPACE\" = {revision} \
             && test \"$TRIBLESPACE_KEY\" = '{}' \
             && test \"$TRIBLESPACE_COLLECTION_HABIT\" = {} \
             && test \"$TRIBLESPACE_COLLECTION_COMPASS\" = {} \
             && test \"$TRIBLESPACE_COLLECTION_RELATIONS\" = {} \
             && test -z \"${{TRIBLESPACE_COLLECTION_ARCHIVE+set}}\"",
            key.display(),
            workspace.habit,
            workspace.compass,
            workspace.relations,
        );
        let nudge = format!("workspace {index} is due");
        let storage = faculties::cli_workspace::WorkspaceArgs {
            workspace: Some(workspace.revision),
        }
        .storage(pile.clone(), Some(key.clone()))
        .unwrap();
        let adapter = Habits::with_storage(storage);
        adapter
            .call(
                "habit_add",
                serde_json::to_vec(&json!({
                    "label": format!("routes-{index}"),
                    "when": condition,
                    "nudge": nudge,
                }))
                .unwrap()
                .into(),
                &mut Out::new(&mut |_| Ok(())),
            )
            .unwrap();

        // Evaluate under an ambient environment naming the other roots,
        // another workspace and a key that does not exist.
        let other = format!("{:X}", selected[1 - index].revision);
        let mut due = Command::new(std::env::current_exe().unwrap());
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy().into_owned();
            if name.starts_with("TRIBLESPACE_") || name == "FACULTIES_WORKSPACE" || name == "PILE" {
                due.env_remove(name);
            }
        }
        let output = due
            .args(["--exact", "habit_condition_routes_child_helper", "--nocapture"])
            .env("FACULTIES_HABIT_ROUTES_PILE", &pile)
            .env("FACULTIES_HABIT_ROUTES_KEY", &key)
            .env("FACULTIES_HABIT_ROUTES_WS", &revision)
            .env("FACULTIES_WORKSPACE", &other)
            .env("TRIBLESPACE_COLLECTION_COMPASS", &ambient_compass)
            .env("TRIBLESPACE_COLLECTION_RELATIONS", &ambient_relations)
            .env("TRIBLESPACE_COLLECTION_HABIT", "cd".repeat(32))
            .env("TRIBLESPACE_COLLECTION_ARCHIVE", "ab".repeat(32))
            .env(
                "TRIBLESPACE_KEY",
                directory.path().join("ambient-absent.key"),
            )
            .output()
            .unwrap();
        let shown = format!("{}\n{}", text(&output.stdout), text(&output.stderr));
        assert!(output.status.success(), "{shown}");
        assert!(shown.contains(&nudge), "{shown}");
        let other_nudge = format!("workspace {} is due", 1 - index);
        assert!(!shown.contains(&other_nudge), "{shown}");
    }
}
