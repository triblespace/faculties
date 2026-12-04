//! A Habit condition runs in the collections the evaluating storage selected,
//! never in whatever collection variables the evaluating process inherited.
//!
//! Two workspaces route Habit, Compass and Relations to roots with
//! workspace-qualified names (as a NodeStore creates them, not the canonical
//! faculty names an environment override must carry), and the evaluating
//! `habit` process inherits a conflicting ambient environment. Each selected
//! workspace's condition is due only when its child reaches that workspace:
//! through a real faculty CLI (`goals`, `relations`) and through the raw route
//! values a script reads itself. Were the child left with the ambient routes,
//! `goals list` would show the ambient Compass and the habit would be covered.
use std::path::Path;
use std::process::Command;

use faculties::schemas::{config::config, workspace as attrs};
use faculties::storage::{initialize_signer, Storage};
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::prelude::*;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A faculty CLI with only what the test gives it.
fn faculty(program: &str, pile: &Path, key: &Path) -> Command {
    let mut command = Command::new(program);
    command.arg("--pile").arg(pile).arg("--key").arg(key);
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if name.starts_with("TRIBLESPACE_") || name == "FACULTIES_WORKSPACE" || name == "PILE" {
            command.env_remove(name);
        }
    }
    command.env_remove("PERSONA").env_remove("DRIVE_ENDPOINT");
    command
}

fn run(mut command: Command) -> String {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        text(&output.stdout),
        text(&output.stderr)
    );
    text(&output.stdout)
}

struct Selected {
    revision: Id,
    habit: String,
    compass: String,
    relations: String,
}

#[test]
fn a_condition_child_reads_the_selected_workspace_never_the_ambient_routes() {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("node.pile");
    let key = directory.path().join("node.key");
    std::fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    let goals = env!("CARGO_BIN_EXE_goals");
    let relations = env!("CARGO_BIN_EXE_relations");
    let habit = env!("CARGO_BIN_EXE_habit");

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

    // The ambient Compass holds only the ambient goal.
    let mut ambient = faculty(goals, &pile, &key);
    ambient.args(["add", "ambient-goal"]);
    run(ambient);

    let path = format!(
        "{}:{}",
        Path::new(goals).parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    for (index, workspace) in selected.iter().enumerate() {
        let revision = format!("{:X}", workspace.revision);
        let marker = format!("selected-goal-{index}");
        let person = format!("selected-person-{index}");
        let mut add = faculty(goals, &pile, &key);
        add.args(["--workspace", &revision, "add", &marker]);
        run(add);
        let mut add = faculty(relations, &pile, &key);
        add.args(["--workspace", &revision, "add", &person]);
        run(add);

        // Exit 2 (an evaluation error, shown by `habit due`) when a faculty
        // read fails; 1 (covered) when a read succeeds in the wrong place.
        let condition = format!(
            "when out=$(goals list) || exit 2; printf '%s' \"$out\" | grep -q {marker} || exit 1; \
             out=$(relations list) || exit 2; printf '%s' \"$out\" | grep -q {person} || exit 1; \
             test \"$FACULTIES_WORKSPACE\" = {revision} \
             && test \"$TRIBLESPACE_COLLECTION_HABIT\" = {} \
             && test \"$TRIBLESPACE_COLLECTION_COMPASS\" = {} \
             && test \"$TRIBLESPACE_COLLECTION_RELATIONS\" = {} \
             && test -z \"${{TRIBLESPACE_COLLECTION_ARCHIVE+set}}\"",
            workspace.habit, workspace.compass, workspace.relations,
        );
        let nudge = format!("workspace {index} is due");
        let mut add = faculty(habit, &pile, &key);
        add.args([
            "--workspace",
            &revision,
            "add",
            &format!("routes-{index}"),
            "--when",
            &condition,
            "--nudge",
            &nudge,
        ]);
        run(add);

        // Evaluate with the selection by flag, then by FACULTIES_WORKSPACE,
        // under an ambient environment naming the other roots, another
        // workspace and a key that does not exist.
        let other = format!("{:X}", selected[1 - index].revision);
        for by_flag in [true, false] {
            let mut due = faculty(habit, &pile, &key);
            if by_flag {
                due.args(["--workspace", &revision]);
                due.env("FACULTIES_WORKSPACE", &other);
            } else {
                due.env("FACULTIES_WORKSPACE", &revision);
            }
            due.arg("due")
                .env("PATH", &path)
                .env("TRIBLESPACE_COLLECTION_COMPASS", &ambient_compass)
                .env("TRIBLESPACE_COLLECTION_RELATIONS", &ambient_relations)
                .env("TRIBLESPACE_COLLECTION_HABIT", "cd".repeat(32))
                .env("TRIBLESPACE_COLLECTION_ARCHIVE", "ab".repeat(32))
                .env(
                    "TRIBLESPACE_KEY",
                    directory.path().join("ambient-absent.key"),
                );
            let output = due.output().unwrap();
            let shown = format!("{}\n{}", text(&output.stdout), text(&output.stderr));
            assert!(output.status.success(), "by_flag={by_flag}: {shown}");
            assert!(shown.contains(&nudge), "by_flag={by_flag}: {shown}");
            let other_nudge = format!("workspace {} is due", 1 - index);
            assert!(!shown.contains(&other_nudge), "by_flag={by_flag}: {shown}");
        }
    }
}
