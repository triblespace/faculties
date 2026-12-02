//! A unit script carries exactly the signer its launch signs with, and a
//! launch refuses when that signer cannot write the Spawn and Message
//! collections its settlement records into (1 Dec 2026). On sky
//! the home pile is a symlink into custody/; the launch signed with
//! the key beside it and wrote custody/self.key, which the colony does not
//! admit, into two zooids' scripts. Both ran for hours, and only their
//! settlement found out.
use std::collections::BTreeMap;

use super::*;
use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};

/// Spawn and Message readable by anyone and writable only by the given
/// keys; every other collection open.
fn routed(
    f: &Fixture,
    spawn_writer: ed25519_dalek::VerifyingKey,
    message_writer: ed25519_dalek::VerifyingKey,
) -> Spawn {
    let routes: crate::storage::CollectionRoutes = f
        .storage
        .with_store(|store, _, _| {
            crate::collection_names::table()
                .into_iter()
                .map(|(scope, name)| {
                    let write = if scope == DEFAULT_SCOPE_ID {
                        AdmissionPolicy::direct(spawn_writer)
                    } else if scope == crate::schemas::message::DEFAULT_SCOPE_ID {
                        AdmissionPolicy::direct(message_writer)
                    } else {
                        AdmissionPolicy::Open
                    };
                    let policy = CollectionPolicy::new(AdmissionPolicy::Open, write);
                    Ok((scope, store.collection(name, policy)?.handle()))
                })
                .collect::<Result<BTreeMap<_, _>>>()
        })
        .unwrap();
    let storage = f.storage.clone().with_collections(routes);
    Relations::with_storage(storage.clone())
        .add(
            ProfileInput {
                label: "agent-cc".to_owned(),
                affinities: vec!["zooid".to_owned()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap();
    Spawn::new(storage, f.spawn.launch.clone())
        .with_launcher(f.launcher.clone())
        .with_renderer(Arc::new(StubRenderer::default()))
}

fn own_key(f: &Fixture) -> ed25519_dalek::VerifyingKey {
    f.storage
        .with_store(|_, signer, _| Ok(signer.verifying_key()))
        .unwrap()
}

fn outsider() -> ed25519_dalek::VerifyingKey {
    ed25519_dalek::SigningKey::from_bytes(&[77; 32]).verifying_key()
}

/// Everything a launch leaves in its state directory: lock, script, prompt.
fn state_files(f: &Fixture) -> Vec<PathBuf> {
    match std::fs::read_dir(&f.spawn.launch.state_dir) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("read the state directory: {error}"),
    }
}

/// Launch `brief` and check it was refused before anything existed.
fn refused(f: &Fixture, spawn: &Spawn, brief: &str, faculty: &str) {
    let key = std::fs::canonicalize(f.storage.key_path().unwrap()).unwrap();
    let signer = crate::storage::load_signer(f.storage.path(), Some(&key)).unwrap();
    let error = spawn
        .run(&f.request(brief))
        .expect_err("a run its settlement cannot record must not start");
    let message = format!("{error:#}");

    assert!(
        f.launcher.started.lock().unwrap().is_empty(),
        "no unit was started: {message}"
    );
    assert_eq!(
        state_files(f),
        Vec::<PathBuf>::new(),
        "no lock, script or prompt was written: {message}"
    );
    let (_, _, handle) = crate::spawn::spawn_core(brief).unwrap();
    let name = crate::spawn::name_for(handle);
    assert!(
        Relations::with_storage(spawn.storage.clone())
            .person_state(&name)
            .unwrap()
            .is_none(),
        "no persona {name} was made: {message}"
    );
    // The route's opener or the command guard refuses, depending on how
    // the collection is routed; both say the key is not admitted, and the
    // launch says which collection it checked.
    assert!(message.contains("not admitted to"), "{message}");
    assert!(
        message.contains(&format!("WRITE on the {faculty} collection")),
        "the refusal names the collection: {message}"
    );
    assert!(
        message.contains(&hex::encode_upper(signer.verifying_key().to_bytes())),
        "the refusal names the key: {message}"
    );
    assert!(
        message.contains(&key.display().to_string()),
        "the refusal names the key's path: {message}"
    );
    assert!(
        message.contains("TRIBLESPACE_KEY"),
        "and the remedy: {message}"
    );
}

#[test]
fn a_launch_whose_signer_cannot_write_spawn_starts_nothing_and_names_the_key() {
    let f = fixture();
    let spawn = routed(&f, outsider(), own_key(&f));
    refused(&f, &spawn, "A task whose run nobody could record.", "Spawn");
}

#[test]
fn a_launch_whose_signer_cannot_write_message_starts_nothing_and_names_the_key() {
    let f = fixture();
    let spawn = routed(&f, own_key(&f), outsider());
    refused(&f, &spawn, "A task whose end nobody could hear.", "Message");
}

#[test]
fn a_launch_whose_signer_can_write_both_starts_as_before() {
    let f = fixture();
    let own = own_key(&f);
    let spawn = routed(&f, own, own);
    spawn
        .run(&f.request("A task its own key records."))
        .expect("an admitted signer launches");
    let started = f.launcher.started.lock().unwrap();
    assert_eq!(started.len(), 1);
    assert!(state_files(&f).contains(&started[0].script));
}

/// sky's layout: the pile the launch is given is a symlink into another
/// directory, and each directory holds its own `self.key`. The script must
/// carry the key beside the pile as given, the one the launch signs with.
#[test]
fn a_symlinked_pile_puts_the_launchs_own_key_in_the_script() {
    assert!(
        std::env::var_os("TRIBLESPACE_KEY").is_none(),
        "this test resolves the key beside the pile; run it with TRIBLESPACE_KEY unset"
    );
    let f = fixture();
    let root = f.directory.path();
    let custody = root.join("custody");
    let home = root.join("home");
    std::fs::create_dir(&custody).unwrap();
    std::fs::create_dir(&home).unwrap();
    File::create(custody.join("self.pile")).unwrap();
    std::os::unix::fs::symlink(custody.join("self.pile"), home.join("self.pile")).unwrap();
    let foreign = initialize_signer(&custody.join("self.pile"), None).unwrap();
    let own = initialize_signer(&home.join("self.pile"), None).unwrap();
    assert_ne!(foreign.verifying_key(), own.verifying_key());

    let storage = Storage::new(home.join("self.pile"), None);
    Relations::with_storage(storage.clone())
        .add(
            ProfileInput {
                label: "agent-cc".to_owned(),
                affinities: vec!["zooid".to_owned()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap();
    let spawn = Spawn::new(storage, f.spawn.launch.clone())
        .with_launcher(f.launcher.clone())
        .with_renderer(Arc::new(StubRenderer::default()));
    spawn
        .run(&f.request("A task on a symlinked pile."))
        .expect("the launch's own key is admitted to its own collections");

    let script = f.script(0);
    let own_key = std::fs::canonicalize(home.join("self.key")).unwrap();
    let foreign_key = std::fs::canonicalize(custody.join("self.key")).unwrap();
    assert!(
        script.contains(&format!("TRIBLESPACE_KEY={}", own_key.display())),
        "the script signs with the launch's own key {}:\n{script}",
        own_key.display()
    );
    assert!(
        !script.contains(&foreign_key.display().to_string()),
        "never the key beside the pile's target:\n{script}"
    );
    // The pile itself is still named by its canonical path.
    let pile = std::fs::canonicalize(custody.join("self.pile")).unwrap();
    assert!(
        script.contains(&format!("PILE={}", pile.display())),
        "{script}"
    );
}
