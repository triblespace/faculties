//! Explicit graphics smoke test: no model weights, live pile or audio/camera devices.
//! Run only with a reserved graphics host and an outer process deadline.
#![cfg(feature = "widgets")]

use faculties::files::operations::Files;
use faculties::storage::initialize_signer;
use faculties::viewer::{CaptureOptions, Target, Viewer};
use std::time::Duration;

#[test]
#[ignore = "requires an explicitly reserved native graphics runtime"]
fn resident_capture_renders_a_temporary_files_pile_without_export_files() {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("capture.pile");
    let key = directory.path().join("explicit.key");
    std::fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    Files::new(pile.clone(), Some(key.clone()))
        .add_bytes(
            b"Native capture is rendering".to_vec().into(),
            "capture-fixture.txt",
            "text/plain",
            &[],
        )
        .unwrap();
    let entries = || {
        let mut names = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let before = entries();
    let options = CaptureOptions {
        scale: 0.5,
        settle_timeout: Duration::from_millis(500),
        max_images: 2,
        max_bytes: 1024 * 1024,
    };
    let mut pages = Vec::new();
    let summary = Viewer::new(pile, Some(key))
        .capture_with(Target::Files, &options, |page| {
            pages.push(page);
            Ok(())
        })
        .unwrap();
    assert_eq!(summary.images, 2);
    assert_eq!(
        summary.bytes,
        pages.iter().map(|page| page.png.len()).sum::<usize>()
    );
    assert_eq!(entries(), before, "resident capture created an export file");
    for (index, page) in pages.iter().enumerate() {
        assert_eq!(page.card_index, index);
        assert_eq!((page.page_index, page.page_count), (0, 1));
        let decoded = image::load_from_memory(page.png.as_ref())
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded.dimensions(), (page.width, page.height));
        assert!(page.width > 0 && page.height > 0);
        let first = decoded.get_pixel(0, 0);
        assert!(
            decoded.pixels().any(|pixel| pixel != first),
            "flat capture page"
        );
    }
}

#[test]
#[ignore = "requires an explicitly reserved native graphics runtime"]
fn resident_capture_renders_a_temporary_code_pile_with_compiler_bindings() {
    use faculties::code::navigate::store::{CompilerResolution, CompilerSite, CompilerTarget};
    use faculties::code::operations::{Code, IngestOptions};
    use faculties::code::{bytes_handle, scan_core, text_handle, unit_core};
    use faculties::storage::Storage;

    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path().join("demo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    let caller_rs = "use crate::provider::{Boxed, Carrier};\n\npub fn invoke(b: Boxed) -> u32 {\n    let x = b.take();\n    x.play()\n}\n";
    let prov_r1 = "pub struct Alpha;\nimpl Alpha {\n    pub fn play(&self) -> u32 { 1 }\n}\npub struct Beta;\nimpl Beta {\n    pub fn play(&self) -> u32 { 2 }\n}\npub struct Boxed;\npub trait Carrier {\n    type Output;\n    fn take(&self) -> Self::Output;\n}\nimpl Carrier for Boxed {\n    type Output = Alpha;\n    fn take(&self) -> Self::Output { Alpha }\n}\n";
    std::fs::write(repo.join("src/lib.rs"), "pub mod provider;\npub mod caller;\n").unwrap();
    std::fs::write(repo.join("src/caller.rs"), caller_rs).unwrap();
    std::fs::write(repo.join("src/provider.rs"), prov_r1).unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "R1"]);
    let r1 = git(&["rev-parse", "HEAD"]);

    let pile = directory.path().join("code-capture.pile");
    let key = directory.path().join("explicit.key");
    std::fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    let code = Code::with_storage(Storage::new(pile.clone(), Some(key.clone())));
    code.ingest(
        &[repo.clone()],
        &IngestOptions {
            commit: Some(r1.clone()),
            refs: vec!["r1".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let scan = scan_core(text_handle("demo"), text_handle(&r1))
        .root()
        .unwrap();
    let caller_u = unit_core(
        text_handle("demo"),
        text_handle("src/caller.rs"),
        bytes_handle(caller_rs.as_bytes()),
    )
    .root()
    .unwrap();
    let prov_u = unit_core(
        text_handle("demo"),
        text_handle("src/provider.rs"),
        bytes_handle(prov_r1.as_bytes()),
    )
    .root()
    .unwrap();
    code.record_compiler_bindings(
        scan,
        &[CompilerResolution {
            site: CompilerSite {
                unit: caller_u,
                range: (5, 6, 5, 10),
                role: "method".into(),
                spelling: "play".into(),
            },
            target: CompilerTarget {
                unit: prov_u,
                range: (3, 11, 3, 15),
                kind: "method".into(),
                name: "play".into(),
                qualified: Some("provider::Alpha::play".into()),
            },
        }],
    )
    .unwrap();

    let options = CaptureOptions {
        scale: 1.5,
        settle_timeout: Duration::from_millis(800),
        max_images: 4,
        max_bytes: 4 * 1024 * 1024,
    };
    let mut pages = Vec::new();
    let summary = Viewer::new(pile, Some(key))
        .capture_with(Target::Code, &options, |page| {
            pages.push(page);
            Ok(())
        })
        .unwrap();
    assert!(summary.images >= 2, "expected storage + code cards, got {}", summary.images);
    if let Ok(dump_dir) = std::env::var("FACULTIES_TEST_DUMP_PNG") {
        let dump = std::path::PathBuf::from(dump_dir);
        std::fs::create_dir_all(&dump).unwrap();
        for (i, page) in pages.iter().enumerate() {
            std::fs::write(dump.join(format!("code_card_{i}.png")), page.png.as_ref()).unwrap();
        }
    }
    for page in &pages {
        let decoded = image::load_from_memory(page.png.as_ref()).unwrap().into_rgba8();
        assert_eq!(decoded.dimensions(), (page.width, page.height));
        let first = decoded.get_pixel(0, 0);
        assert!(decoded.pixels().any(|p| p != first), "flat capture page");
    }
}
