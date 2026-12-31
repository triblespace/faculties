use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use anybytes::Bytes;
use clap::Parser;
use faculties::mcp::{Faculty, InvalidArguments, Server};
use faculties::memory::operations::{parse_tai_timestamp, parse_time_range};
use faculties::memory::{cli, mcp, CoverOpts, Memory};
use faculties::out::{Out, Part};
use faculties::storage::initialize_signer;
use serde_json::{json, Value};

struct Fixture {
    directory: tempfile::TempDir,
    pile: PathBuf,
    key: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("memory.pile");
        let key = directory.path().join("explicit.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            directory,
            pile,
            key,
        }
    }
    fn memory(&self) -> Memory {
        Memory::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn adapter(&self) -> mcp::Memory {
        mcp::Memory::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn cli_result(&self, args: &[&str]) -> anyhow::Result<Vec<Part>> {
        let mut argv = vec![
            "memory".to_owned(),
            "--pile".into(),
            self.pile.to_str().unwrap().into(),
            "--key".into(),
            self.key.to_str().unwrap().into(),
        ];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        let cli = cli::Cli::try_parse_from(argv)?;
        let mut parts = Vec::new();
        let code = cli::execute(
            cli,
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )?;
        assert_eq!(code, 0);
        Ok(parts)
    }
    fn cli(&self, args: &[&str]) -> Vec<Part> {
        self.cli_result(args).unwrap()
    }
    fn call(&self, name: &str, args: Value) -> Vec<Part> {
        let mut parts = Vec::new();
        self.adapter()
            .call(
                name,
                serde_json::to_vec(&args).unwrap().into(),
                &mut Out::new(&mut |part| {
                    parts.push(part);
                    Ok(())
                }),
            )
            .unwrap();
        parts
    }
}
fn text(parts: &[Part]) -> String {
    parts
        .iter()
        .map(|part| match part {
            Part::Text { text } => text.as_str(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect()
}
/// A `memory_meta` output with its `written_at:` lines removed: the time a
/// pile recorded its write is that pile's own observation.
fn meta_without_written_at(parts: &[Part]) -> Vec<String> {
    parts
        .iter()
        .map(|part| match part {
            Part::Text { text } => text
                .lines()
                .filter(|line| !line.starts_with("written_at: "))
                .collect::<Vec<_>>()
                .join("\n"),
            other => format!("{other:?}"),
        })
        .collect()
}
/// The answer of an output whose other parts are notes about it.
fn answer(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text } => Some(text.as_str()),
            Part::Note { .. } => None,
            other => panic!("expected text or a note, got {other:?}"),
        })
        .collect()
}
fn receipt_id(parts: &[Part]) -> String {
    text(parts)
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .unwrap()
        .to_owned()
}
const RANGE: &str = "2026-09-01T00:00:00..2026-09-02T00:00:00";

#[test]
fn distinct_reader_child_helper() {
    let Ok(pile) = std::env::var("FACULTIES_MEMORY_DR_PILE") else {
        return;
    };
    let key = std::env::var("FACULTIES_MEMORY_DR_KEY").unwrap();
    let selector = std::env::var("FACULTIES_MEMORY_DR_SELECTOR").unwrap();
    let adapter = mcp::Memory::new(PathBuf::from(pile), Some(PathBuf::from(key)));
    let mut stdout = String::new();
    let mut notes = String::new();
    match adapter.call(
        "memory_show",
        serde_json::to_vec(&json!({"selector": selector}))
            .unwrap()
            .into(),
        &mut Out::new(&mut |part| {
            match part {
                Part::Text { text } => stdout.push_str(&text),
                Part::Note { text } => {
                    notes.push_str(&text);
                    notes.push('\n');
                }
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        }),
    ) {
        Ok(()) => {
            print!("{stdout}");
            eprint!("{notes}");
        }
        Err(error) => {
            eprint!("{notes}{error:#}");
            std::process::exit(1);
        }
    }
}

#[test]
fn distinct_reader_writes_nothing_fetches_no_cold_root_and_names_what_it_cannot_believe() {
    use std::collections::BTreeSet;
    use std::process::Command;

    use faculties::collection_names::{open, override_env_name};
    use faculties::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
    use faculties::schemas::memory::DEFAULT_SCOPE_ID;
    use faculties::storage::Storage;

    use triblespace::core::collection::{
        CollectionRead, CollectionRecord, CollectionSnapshotExt, CollectionStore,
        CollectionStoreExt,
    };
    use triblespace::core::metadata;
    use triblespace::core::repo::memoryrepo::MemoryRepo;
    use triblespace::core::repo::{BlobStoreList, WantRead};
    use triblespace::prelude::inlineencodings::Handle;
    use triblespace::prelude::*;

    let fixture = Fixture::new();
    let reader_key = fixture.directory.path().join("reader.key");
    let reader = initialize_signer(&fixture.pile, Some(&reader_key)).unwrap();
    let storage = Storage::new(fixture.pile.clone(), Some(fixture.key.clone()));
    let (source, warm, cold, before, warm_id) = storage
        .with_pile(|pile, owner| {
            assert_ne!(reader.verifying_key(), owner.verifying_key());
            let source = open(pile, DEFAULT_SCOPE_ID, owner.verifying_key())?;
            let (start, end) = parse_time_range(RANGE)?;
            let start_at = (start, start).try_to_inline().unwrap();
            let end_at = (end, end).try_to_inline().unwrap();
            let (fragment, warm_id) = chunk_fragment(ChunkDraft {
                content: ChunkDraftContent::Text("already resident history".to_owned()),
                start_at,
                end_at,
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([end_at]),
                aliases: BTreeSet::new(),
                corrects: None,
            })?;
            let warm = pile.commit(source, owner, fragment)?;
            let warm = Handle::<blobencodings::SimpleArchive>::from_hash(warm.data());
            let succinct = pile.attach(source, simple_to_succinct())?;
            let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
            drop(pollster::block_on(pile.maintain_attached(succinct, owner))?);
            drop(pollster::block_on(pile.maintain_attached(rank9, owner))?);

            let mut remote = MemoryRepo::default();
            let cold_record = remote.commit(
                source,
                owner,
                entity! { metadata::name: "unavailable historical member" },
            )?;
            let cold = Handle::<blobencodings::SimpleArchive>::from_hash(cold_record.data());
            pile.insert(CollectionRecord::Commit(cold_record))?;
            let snapshot = pile.snapshot()?;
            assert!(source.admitted(&snapshot)?.contains(cold));
            assert!(!snapshot.contains_blob(cold)?);
            // Both collections attached the resident commit; the cold one
            // is their residual, its bytes not here.
            let root = snapshot.collection(source)?;
            assert!(root.support().unwrap().contains(warm));
            for residual in [
                snapshot.attached(succinct)?.residual().clone(),
                snapshot.attached(rank9)?.residual().clone(),
            ] {
                assert_eq!(residual.len(), 1);
                assert!(residual.contains(cold));
            }
            drop(root);
            assert!(!source.writer_is_admitted(&snapshot, reader.verifying_key())?);
            assert_eq!(snapshot.wants()?.count(), 0);
            let before = snapshot.records()?.collect::<Result<Vec<_>, _>>()?;
            Ok((source, warm, cold, before, warm_id))
        })
        .unwrap();

    // The override belongs only to this child. Both keys address exactly the
    // same resident descriptors, without a process-global environment change.
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "distinct_reader_child_helper", "--nocapture"])
        .env("FACULTIES_MEMORY_DR_PILE", &fixture.pile)
        .env("FACULTIES_MEMORY_DR_KEY", &reader_key)
        .env("FACULTIES_MEMORY_DR_SELECTOR", format!("{warm_id:x}"))
        .env(
            override_env_name(DEFAULT_SCOPE_ID),
            hex::encode(source.handle().raw),
        )
        .env_remove("DRIVE_ENDPOINT")
        .output()
        .unwrap();
    // Reads do no upkeep, and a store believes only the ATTACHes its own key
    // signed: the owner's index is not this reader's, and the reader no
    // longer attaches one for itself. The read answers over nothing it can
    // believe and names both foundations as unread, the warm one included.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    for unread in [warm, cold] {
        assert!(stderr.contains(&hex::encode(unread.raw)), "{stderr}");
    }
    storage
        .with_pile(|pile, _| {
            let after = pile.snapshot()?;
            // Compare all native records, not just this collection's COMMITs:
            // the read wrote nothing at all, not even ATTACHes under its own key,
            // registered no want, and never fetched the cold root.
            let before: BTreeSet<_> = before.into_iter().collect();
            let added: Vec<CollectionRecord> = after
                .records()?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|record| !before.contains(record))
                .collect();
            assert!(added.is_empty(), "{added:?}");
            assert_eq!(after.wants()?.count(), 0);
            assert!(!after.contains_blob(cold)?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn library_cli_and_mcp_agree_on_resident_reads_and_exact_cover_text() {
    let fixture = Fixture::new();
    let memory = fixture.memory();
    let created = memory
        .create(
            "Grüße, this memory has texture.  \n",
            Some(parse_time_range(RANGE).unwrap()),
            &[],
        )
        .unwrap();
    let id = format!("{:x}", created.id);
    assert_eq!(
        fixture.cli(&[&id]),
        fixture.call("memory_show", json!({"selector":id}))
    );
    assert_eq!(
        text(&fixture.cli(&[RANGE])),
        "Grüße, this memory has texture.\n"
    );
    for (verb, tool, arguments) in [
        ("meta", "memory_meta", json!({"selector":id})),
        ("provenance", "memory_provenance", json!({"id":id})),
    ] {
        assert_eq!(fixture.cli(&[verb, &id]), fixture.call(tool, arguments));
    }
    assert_eq!(
        fixture.cli(&["search", "texture"]),
        fixture.call("memory_search", json!({"query":"texture"}))
    );
    assert_eq!(
        fixture.cli(&["list", "1d"]),
        fixture.call("memory_list", json!({"grain":"1d"}))
    );
    assert_eq!(
        fixture.cli(&["check", "1d"]),
        fixture.call("memory_check", json!({"grain":"1d"}))
    );
    assert_eq!(
        fixture.cli(&["density", "1d"]),
        fixture.call("memory_density", json!({"grain":"1d"}))
    );
    let mut options = CoverOpts::plain(1000);
    options.chunk_overhead = 17;
    let report = memory.context(&options).unwrap();
    // The cover is the answer and each diagnostic is a note beside it, the
    // same on the CLI and on MCP.
    let cli = fixture.cli(&["context", "--chars", "1000", "--chunk-overhead", "17"]);
    let mcp = fixture.call(
        "memory_context",
        json!({"budget_chars":1000,"chunk_overhead":17}),
    );
    assert_eq!(cli, mcp);
    assert_eq!(
        mcp,
        std::iter::once(Part::Text {
            text: report.text.clone()
        })
        .chain(
            report
                .diagnostics
                .iter()
                .map(|text| Part::Note { text: text.clone() })
        )
        .collect::<Vec<_>>()
    );
    assert!(!report.text.contains("memory context —"));
    assert!(report
        .diagnostics
        .iter()
        .any(|value| value.contains("oldest first")));
}

#[test]
fn mcp_text_is_literal_and_only_cli_expands_host_input() {
    let fixture = Fixture::new();
    let path = fixture.directory.path().join("summary.txt");
    fs::write(&path, "loaded from a CLI file").unwrap();
    let argument = format!("@{}", path.display());
    let literal =
        receipt_id(&fixture.call("memory_create", json!({"range":RANGE,"summary":argument})));
    assert_eq!(
        text(&fixture.call("memory_show", json!({"selector":literal}))),
        format!("{argument}\n")
    );
    let expanded = receipt_id(&fixture.cli(&["create", RANGE, &argument]));
    assert_eq!(text(&fixture.cli(&[&expanded])), "loaded from a CLI file\n");
    let escaped = receipt_id(&fixture.cli(&["create", RANGE, "@@literal"]));
    assert_eq!(text(&fixture.cli(&[&escaped])), "@literal\n");
    let help = fixture.cli(&["create", "--help"]);
    assert!(text(&help).starts_with("usage: memory create"));
    let help_memory =
        receipt_id(&fixture.call("memory_create", json!({"range":RANGE,"summary":"--help"})));
    assert_eq!(text(&fixture.cli(&[&help_memory])), "--help\n");
}

#[test]
fn correct_agrees_across_cli_and_mcp_and_the_original_stays_readable() {
    let fixture = Fixture::new();
    let first = receipt_id(&fixture.call(
        "memory_create",
        json!({"range":RANGE,"summary":"a scene composed awake"}),
    ));
    let second = receipt_id(&fixture.call(
        "memory_create",
        json!({"range":"2026-09-03T00:00:00..2026-09-04T00:00:00","summary":"another scene composed awake"}),
    ));
    let cli = text(&fixture.cli(&["correct", &first, "I", "wrote", "an", "imagined", "scene"]));
    let mcp = text(&fixture.call(
        "memory_correct",
        json!({"id":second,"text":"I wrote another imagined scene"}),
    ));
    for (receipt, original) in [(&cli, &first), (&mcp, &second)] {
        assert!(
            receipt.contains(&format!("stands in the place of {original}")),
            "{receipt}"
        );
    }
    let cover = fixture
        .memory()
        .context(&CoverOpts::plain(10_000))
        .unwrap()
        .text;
    assert!(!cover.contains("scene composed awake"), "{cover}");
    assert!(cover.contains("I wrote an imagined scene"), "{cover}");
    assert!(cover.contains("I wrote another imagined scene"), "{cover}");

    let withdrew = text(&fixture.cli(&["correct", &first, "--withdraw"]));
    assert!(
        withdrew.starts_with(&format!("withdrew {first} ")),
        "{withdrew}"
    );
    let restored = text(&fixture.call("memory_correct", json!({"id":first,"restore":true})));
    assert!(
        restored.starts_with(&format!("restored {first} ")),
        "{restored}"
    );
    let cover = fixture
        .memory()
        .context(&CoverOpts::plain(10_000))
        .unwrap()
        .text;
    assert!(cover.contains("a scene composed awake"), "{cover}");
    assert_eq!(
        text(&fixture.cli(&["raw", &second])),
        "another scene composed awake"
    );

    // One action at a time, and a correction needs its words.
    assert!(fixture
        .adapter()
        .call(
            "memory_correct",
            serde_json::to_vec(&json!({"id":first,"text":"both","withdraw":true}))
                .unwrap()
                .into(),
            &mut Out::new(&mut |_| Ok(())),
        )
        .is_err());
    let mut argv: Vec<String> = vec![
        "memory".into(),
        "--pile".into(),
        fixture.pile.to_str().unwrap().into(),
        "--key".into(),
        fixture.key.to_str().unwrap().into(),
    ];
    argv.extend(["correct".to_owned(), first.clone()]);
    let error = cli::execute(
        cli::Cli::try_parse_from(argv).unwrap(),
        &mut Out::new(&mut |_| Ok(())),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("usage: memory correct"),
        "{error:#}"
    );
}

#[test]
fn create_tag_is_repeatable_and_tag_lists_agree_across_cli_and_mcp() {
    let fixture = Fixture::new();
    let cli = receipt_id(&fixture.cli(&[
        "create",
        "--tag",
        "us",
        "--tag",
        "Becoming-Self",
        "2026-09-03T00:00:00..2026-09-04T00:00:00",
        "tagged by the cli",
    ]));
    let mcp = receipt_id(&fixture.call(
        "memory_create",
        json!({"range":RANGE,"summary":"tagged by mcp","tags":["us"]}),
    ));
    fixture.call("memory_create", json!({"range":RANGE,"summary":"untagged"}));
    assert_eq!(text(&fixture.cli(&["tag"])), "becoming-self  1\nus  2\n");
    assert_eq!(fixture.cli(&["tag"]), fixture.call("memory_tag", json!({})));
    let us = text(&fixture.cli(&["tag", "us"]));
    assert_eq!(us, text(&fixture.call("memory_tag", json!({"tag":"us"}))));
    assert!(us.contains(&format!("({cli})  tagged by the cli")), "{us}");
    assert!(us.contains(&format!("({mcp})  tagged by mcp")), "{us}");
    assert!(!us.contains("untagged"));
    // Tagged memories are in the timeline.
    let cover = fixture.memory().context(&CoverOpts::plain(10_000)).unwrap();
    assert!(cover.text.contains("tagged by the cli"), "{}", cover.text);

    // The retired option is refused, never stored as the memory's first word.
    let argv = |args: &[&str]| {
        let mut argv = vec![
            "memory".to_owned(),
            "--pile".into(),
            fixture.pile.to_str().unwrap().into(),
            "--key".into(),
            fixture.key.to_str().unwrap().into(),
        ];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        cli::Cli::try_parse_from(argv).unwrap()
    };
    let error = cli::execute(
        argv(&["create", "--lens", "us", RANGE, "a theme"]),
        &mut Out::new(&mut |_| Ok(())),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("unknown option --lens"),
        "{error:#}"
    );
    assert!(!text(&fixture.cli(&["search", "theme"])).contains("a theme"));
}

#[test]
fn context_tag_filters_agree_across_library_cli_and_mcp() {
    let fixture = Fixture::new();
    fixture.cli(&[
        "create",
        "--tag",
        "Design",
        "--tag",
        "bullet",
        "2026-09-01T00:00:00..2026-09-01T06:00:00",
        "a tagged design bullet",
    ]);
    fixture.call(
        "memory_create",
        json!({"range":"2026-09-02T00:00:00..2026-09-02T06:00:00","summary":"a design note","tags":["design"]}),
    );
    fixture.cli(&[
        "create",
        "2026-09-03T00:00:00..2026-09-03T06:00:00",
        "an untagged memory",
    ]);
    let shown = |cover: &str| -> Vec<&'static str> {
        [
            "a tagged design bullet",
            "a design note",
            "an untagged memory",
        ]
        .into_iter()
        .filter(|summary| cover.contains(summary))
        .collect()
    };
    let cases: [(&[&str], &[&str], &[&str], Value, &[&str]); 4] = [
        (
            &["--tag", "design"],
            &["design"],
            &[],
            json!({"budget_chars":10_000,"tags":["design"]}),
            &["a tagged design bullet", "a design note"],
        ),
        (
            &["--tag", "DESIGN", "--tag", "bullet"],
            &["design", "bullet"],
            &[],
            json!({"budget_chars":10_000,"tags":["DESIGN","bullet"]}),
            &["a tagged design bullet"],
        ),
        (
            &["--without-tag", "design"],
            &[],
            &["design"],
            json!({"budget_chars":10_000,"without_tags":["design"]}),
            &["an untagged memory"],
        ),
        (
            &["--tag", "design", "--without-tag", "bullet"],
            &["design"],
            &["bullet"],
            json!({"budget_chars":10_000,"tags":["design"],"without_tags":["bullet"]}),
            &["a design note"],
        ),
    ];
    for (argv, tags, without, arguments, expected) in cases {
        let mut options = CoverOpts::plain(10_000);
        options.tags = tags.iter().map(|tag| (*tag).to_owned()).collect();
        options.without_tags = without.iter().map(|tag| (*tag).to_owned()).collect();
        let report = fixture.memory().context(&options).unwrap();
        assert_eq!(shown(&report.text), expected, "{argv:?}: {}", report.text);
        let mut cli_argv = vec!["context", "--chars", "10000"];
        cli_argv.extend_from_slice(argv);
        assert_eq!(answer(&fixture.cli(&cli_argv)), report.text, "{argv:?}");
        let mcp = fixture.call("memory_context", arguments);
        assert_eq!(
            mcp[0],
            Part::Text {
                text: report.text.clone()
            },
            "{argv:?}"
        );
    }
    // A multi-word `--about` query stops at `--tag`, which takes one argument.
    assert_eq!(
        answer(&fixture.cli(&["context", "--about", "design", "work", "--tag", "bullet", "10000"])),
        answer(&fixture.cli(&["context", "10000", "--tag", "bullet"]))
    );
}

#[test]
fn respan_moves_coordinates_without_changing_the_episode_or_its_hard_references() {
    let fixture = Fixture::new();
    let original = fixture
        .memory()
        .create(
            "immutable recollection",
            Some(parse_time_range(RANGE).unwrap()),
            &[],
        )
        .unwrap();
    let original_id = format!("{:x}", original.id);
    let moved_range = "2026-09-03T00:00:00..2026-09-04T00:00:00";
    let moved = receipt_id(&fixture.call(
        "memory_respan",
        json!({"id":original_id,"range":moved_range}),
    ));
    assert_eq!(
        text(&fixture.cli(&[&original_id])),
        "immutable recollection\n"
    );
    assert_eq!(fixture.cli(&[&original_id]), fixture.cli(&[&moved]));
    let cover = fixture.memory().context(&CoverOpts::plain(2000)).unwrap();
    assert!(cover.text.contains(moved_range));
    assert!(!cover.text.contains(RANGE));
    let linked = receipt_id(&fixture.call(
        "memory_create",
        json!({"range":RANGE,"summary":format!("[why](memory:{original_id})")}),
    ));
    assert!(text(&fixture.call("memory_meta", json!({"selector":linked}))).contains(&original_id));
}

#[test]
fn image_memory_returns_native_validated_bytes_but_cover_placeholder_is_unchanged() {
    let fixture = Fixture::new();
    let mut encoded = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        2,
        3,
        image::Rgba([12, 90, 34, 255]),
    ))
    .write_to(&mut encoded, image::ImageFormat::Png)
    .unwrap();
    let bytes = encoded.into_inner();
    let created = fixture
        .memory()
        .image(&bytes, parse_time_range(RANGE).unwrap())
        .unwrap();
    let id = format!("{:x}", created.id);
    let displayed = fixture.call("memory_show", json!({"selector":id}));
    assert_eq!(displayed, fixture.cli(&[&id]));
    assert!(
        matches!(&displayed[1], Part::Image { bytes: actual, mime_type } if actual.as_ref() == bytes && mime_type == "image/png")
    );
    let expected = format!("\n{RANGE}\n[image memory @ {RANGE}]\n");
    assert_eq!(
        fixture
            .memory()
            .context(&CoverOpts::plain(2000))
            .unwrap()
            .text,
        expected
    );
    let corrupt = fixture
        .memory()
        .image(b"not an image", parse_time_range(RANGE).unwrap())
        .unwrap();
    let error = fixture
        .adapter()
        .call(
            "memory_show",
            Bytes::from(format!(r#"{{"selector":"{:x}"}}"#, corrupt.id)),
            &mut Out::new(&mut |_| Ok(())),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("recognized format"));
}

#[test]
fn replay_personas_are_explicit_and_a_failed_batch_output_does_not_advance() {
    let fixture = Fixture::new();
    let memory = fixture.memory();
    for summary in ["same-coordinate amber", "same-coordinate cobalt"] {
        memory
            .create(summary, Some(parse_time_range(RANGE).unwrap()), &[])
            .unwrap();
    }
    fixture.call(
        "memory_replay_start",
        json!({"persona":"reader-a","grain":"1d","from":"2026-09-01T00:00:00"}),
    );
    fixture.call(
        "memory_replay_start",
        json!({"persona":"reader-b","grain":"1d","from":"2026-09-01T00:00:00"}),
    );
    let error = memory
        .replay(
            "reader-a",
            1,
            &mut Out::new(&mut |_| anyhow::bail!("receiver rejected output")),
        )
        .unwrap_err();
    assert!(error.to_string().contains("receiver rejected"));
    let first = fixture.call("memory_replay", json!({"persona":"reader-a","count":1}));
    assert!(text(&first).contains("same-coordinate amber"));
    assert!(text(&first).contains("same-coordinate cobalt"));
    assert!(text(&first).contains("batch: 2 chunk(s)"));
    assert_eq!(
        first,
        fixture.call("memory_replay", json!({"persona":"reader-b","count":1}))
    );
    assert!(
        text(&fixture.call("memory_replay", json!({"persona":"reader-a"})))
            .contains("nothing after the cursor")
    );
    fixture.call("memory_replay_stop", json!({"persona":"reader-a"}));
    assert!(memory
        .replay("reader-a", 1, &mut Out::new(&mut |_| Ok(())))
        .is_err());
}

#[test]
fn explicit_consolidation_publishes_a_memory_and_advances_only_that_persona() {
    let fixture = Fixture::new();
    fixture.call(
        "memory_consolidate_start",
        json!({"persona":"writer-a","timestamp":"2026-09-01T00:00:00"}),
    );
    let id = receipt_id(&fixture.call(
        "memory_consolidate",
        json!({"persona":"writer-a","until":"2026-09-02T00:00:00","summary":"@- stays literal"}),
    ));
    assert_eq!(text(&fixture.cli(&[&id])), "@- stays literal\n");
    assert!(fixture
        .memory()
        .consolidate(
            "writer-b",
            parse_tai_timestamp("2026-09-03T00:00:00").unwrap(),
            "no edge"
        )
        .is_err());
    fixture.call("memory_consolidate_stop", json!({"persona":"writer-a"}));
}

#[test]
fn mcp_has_only_explicit_resident_tools_and_rejects_argv_paths_and_duplicates() {
    let directory = tempfile::tempdir().unwrap();
    let adapter = mcp::Memory::new(directory.path().join("absent.pile"), None);
    let names: Vec<_> = adapter.tools().iter().map(|tool| tool.name).collect();
    assert_eq!(names.len(), 25);
    assert!(!names.iter().any(|name| name.contains("cover_")));
    Server::new(&[&adapter]).unwrap();
    for (tool, arguments) in [
        ("memory_create", r#"{"summary":"one","summary":"two"}"#),
        (
            "memory_create",
            r#"{"summary":"literal","pile":"/host/pile"}"#,
        ),
        (
            "memory_image",
            r#"{"when":"2026-09-01T00:00:00","path":"/no/such/image"}"#,
        ),
        (
            "memory_image",
            r#"{"when":"2026-09-01T00:00:00","data":"AA=="}"#,
        ),
        (
            "memory_image",
            r#"{"when":"2026-09-01T00:00:00","path":"/a","file_id":"0123456789abcdef0123456789abcdef"}"#,
        ),
        ("memory_context", r#"{"argv":["--remove","secret"]}"#),
        ("memory_context", r#"{"budget_chars":-1}"#),
        ("memory_replay", r#"{"count":1}"#),
        ("memory_replay", r#"{"persona":"reader","key":"/host/key"}"#),
    ] {
        let mut emitted = 0;
        let error = adapter
            .call(
                tool,
                Bytes::from(arguments),
                &mut Out::new(&mut |_| {
                    emitted += 1;
                    Ok(())
                }),
            )
            .unwrap_err();
        assert!(
            error.downcast_ref::<InvalidArguments>().is_some(),
            "{tool}: {error:#}"
        );
        assert_eq!(emitted, 0);
    }
}

#[test]
fn malformed_calendar_grain_and_threshold_inputs_are_fallible_not_panics() {
    for timestamp in [
        "2026-99-01T00:00:00",
        "2026-02-30T00:00:00",
        "2026-09-01T99:00:00",
    ] {
        assert!(parse_tai_timestamp(timestamp).is_err());
    }
    let directory = tempfile::tempdir().unwrap();
    let memory = Memory::new(directory.path().join("absent.pile"), None);
    for grain in [
        "",
        "é",
        "1é",
        "0h",
        "-1h",
        "170141183460469231731687303715884105727w",
    ] {
        let error = memory.replay_start("reader", grain, None).unwrap_err();
        assert!(format!("{error:#}").contains("grain"), "{error:#}");
    }
    let mut options = CoverOpts::plain(1000);
    options.sim_threshold = f32::NAN;
    assert!(memory
        .context(&options)
        .unwrap_err()
        .to_string()
        .contains("sim_threshold"));
}

/// files_add a host path through its MCP tool on this fixture's pile and
/// return the Import id it reports.
fn files_add(fixture: &Fixture, path: &std::path::Path) -> String {
    let files = faculties::files::mcp::Files::new(fixture.pile.clone(), Some(fixture.key.clone()));
    let mut report = String::new();
    files
        .call(
            "files_add",
            serde_json::to_vec(&json!({ "path": path })).unwrap().into(),
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    report.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
    report
        .lines()
        .find_map(|line| line.strip_prefix("Import: "))
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn image_by_file_id_and_by_path_store_what_the_byte_api_stores() {
    let mut encoded = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        3,
        2,
        image::Rgba([200, 10, 70, 255]),
    ))
    .write_to(&mut encoded, image::ImageFormat::Png)
    .unwrap();
    let bytes = encoded.into_inner();
    let host = tempfile::tempdir().unwrap();
    let image_path = host.path().join("frame.png");
    fs::write(&image_path, &bytes).unwrap();

    // Three scratch piles, one per route, so no route can see another's write.
    let by_id = Fixture::new();
    let file_id = files_add(&by_id, &image_path);
    let created = by_id.call("memory_image", json!({"when": RANGE, "file_id": file_id}));
    let by_path = Fixture::new();
    let created_by_path = by_path.call("memory_image", json!({"when": RANGE, "path": image_path}));
    let by_bytes = Fixture::new();
    let direct = by_bytes
        .memory()
        .image(&bytes, parse_time_range(RANGE).unwrap())
        .unwrap();
    let id = format!("{:x}", direct.id);
    assert_eq!(receipt_id(&created), id, "file_id route");
    assert_eq!(receipt_id(&created_by_path), id, "path route");
    let shown = by_bytes.call("memory_show", json!({"selector": id}));
    assert!(
        matches!(&shown[1], Part::Image { bytes: actual, mime_type } if actual.as_ref() == bytes.as_slice() && mime_type == "image/png")
    );
    assert_eq!(by_id.call("memory_show", json!({"selector": id})), shown);
    assert_eq!(by_path.call("memory_show", json!({"selector": id})), shown);
    // Each pile records when its own write happened, so written_at may fall
    // on different seconds; everything else in the meta must agree.
    assert_eq!(
        meta_without_written_at(&by_id.call("memory_meta", json!({"selector": id}))),
        meta_without_written_at(&by_bytes.call("memory_meta", json!({"selector": id})))
    );
    // On one pile, the second route stores the same memory, not a new one.
    let again = by_id.call("memory_image", json!({"when": RANGE, "path": image_path}));
    assert_eq!(receipt_id(&again), id);

    // A folder import id names a tree, not an image: refused, nothing stored.
    let folder = host.path().join("frames");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("frame.png"), &bytes).unwrap();
    let folder_id = files_add(&by_id, &folder);
    let listed = by_id.call("memory_list", json!({}));
    let context = by_id
        .memory()
        .context(&CoverOpts::plain(2000))
        .unwrap()
        .text;
    let error = by_id
        .adapter()
        .call(
            "memory_image",
            serde_json::to_vec(&json!({"when": "2026-09-03T00:00:00", "file_id": folder_id}))
                .unwrap()
                .into(),
            &mut Out::new(&mut |_| panic!("a refused image emits nothing")),
        )
        .unwrap_err();
    assert!(
        error.chain().any(|cause| cause
            .downcast_ref::<faculties::mcp::input::NotAFile>()
            .is_some()),
        "{error:#}"
    );
    assert_eq!(by_id.call("memory_list", json!({})), listed);
    assert_eq!(
        by_id
            .memory()
            .context(&CoverOpts::plain(2000))
            .unwrap()
            .text,
        context
    );
}


#[test]
fn memory_search_reports_truncation_and_treats_zero_limit_as_unlimited() {
    let fixture = Fixture::new();
    for i in 0..12 {
        let range = format!("2026-09-04T{i:02}:00:00..2026-09-04T{i:02}:05:00");
        fixture.call(
            "memory_create",
            json!({"range": range, "summary": format!("lantern marker entry {i:02}")}),
        );
    }
    // Also add one chunk whose text looks like a CLI flag (`--limit`) and a
    // dashless decoy (`literal limit`) to verify `--` passthrough is truly literal.
    fixture.call(
        "memory_create",
        json!({"range": "2026-09-04T20:00:00..2026-09-04T20:05:00", "summary": "literal --limit flag text"}),
    );
    fixture.call(
        "memory_create",
        json!({"range": "2026-09-04T21:00:00..2026-09-04T21:05:00", "summary": "literal limit decoy"}),
    );

    // Default limit (10) truncates 12 matches in both BM25 and literal modes,
    // and CLI + MCP agree byte-for-byte.
    let bm25_default_cli = fixture.cli(&["search", "lantern"]);
    let bm25_default_mcp = fixture.call("memory_search", json!({"query": "lantern"}));
    assert_eq!(bm25_default_cli, bm25_default_mcp);
    let bm25_default = text(&bm25_default_mcp);
    assert!(
        bm25_default.contains(
            "(showing top 10 of 12 matching memories; pass a larger limit or limit=0 for all)"
        ),
        "{bm25_default}"
    );
    assert_eq!(
        bm25_default
            .lines()
            .filter(|line| line.contains("lantern marker entry"))
            .count(),
        10,
        "{bm25_default}"
    );

    let lit_default_cli = fixture.cli(&["search", "--literal", "lantern"]);
    let lit_default_mcp = fixture.call(
        "memory_search",
        json!({"query": "lantern", "literal": true}),
    );
    assert_eq!(lit_default_cli, lit_default_mcp);
    let lit_default = text(&lit_default_mcp);
    assert!(
        lit_default.contains(
            "(showing 10 of 12 matching memories; pass a larger limit or limit=0 for all)"
        ),
        "{lit_default}"
    );
    assert_eq!(
        lit_default
            .lines()
            .filter(|line| line.contains("lantern marker entry"))
            .count(),
        10,
        "{lit_default}"
    );

    // Explicit smaller cap (`--limit=3` and `--limit 3`).
    let bm25_three_cli = fixture.cli(&["search", "--limit=3", "lantern"]);
    let bm25_three_mcp = fixture.call("memory_search", json!({"query": "lantern", "limit": 3}));
    assert_eq!(bm25_three_cli, bm25_three_mcp);
    assert!(
        text(&bm25_three_mcp).contains(
            "(showing top 3 of 12 matching memories; pass a larger limit or limit=0 for all)"
        )
    );

    let lit_three_cli = fixture.cli(&["search", "--literal", "--limit", "3", "lantern"]);
    let lit_three_mcp = fixture.call(
        "memory_search",
        json!({"query": "lantern", "literal": true, "limit": 3}),
    );
    assert_eq!(lit_three_cli, lit_three_mcp);
    assert!(
        text(&lit_three_mcp).contains(
            "(showing 3 of 12 matching memories; pass a larger limit or limit=0 for all)"
        )
    );

    // Exact fit (`limit: 12`) and unlimited (`limit: 0`): all 12 rows, NO truncation footer.
    for lim in [12usize, 0usize] {
        let lim_s = lim.to_string();
        for literal in [false, true] {
            let cli = if literal {
                fixture.cli(&["search", "--literal", "--limit", &lim_s, "lantern"])
            } else {
                fixture.cli(&["search", "--limit", &lim_s, "lantern"])
            };
            let mcp = fixture.call(
                "memory_search",
                json!({"query": "lantern", "literal": literal, "limit": lim}),
            );
            assert_eq!(cli, mcp, "literal={literal} limit={lim}");
            let rendered = text(&mcp);
            assert!(!rendered.contains("(showing "), "literal={literal} limit={lim}: {rendered}");
            assert_eq!(
                rendered
                    .lines()
                    .filter(|line| line.contains("lantern marker entry"))
                    .count(),
                12,
                "literal={literal} limit={lim}: {rendered}"
            );
        }
    }

    // Zero matches with limit=0 prints plain "no matches." with no footer.
    let none = text(&fixture.call(
        "memory_search",
        json!({"query": "unmatched-needle-xyz", "literal": true, "limit": 0}),
    ));
    assert_eq!(none, "no matches.\n");

    // `--` stops option parsing at the exact boundary: flags before `--` still
    // apply, flag-like tokens after `--` stay literal, and `--limit -- 3` does
    // not consume the literal `3` as `--limit`'s value.
    let dash_cli = fixture.cli(&["search", "--literal", "--", "--limit"]);
    let dash_mcp = fixture.call("memory_search", json!({"query": "--limit", "literal": true}));
    assert_eq!(dash_cli, dash_mcp);
    let dash = text(&dash_cli);
    assert!(dash.contains("literal --limit flag text"), "{dash}");
    assert!(!dash.contains("literal limit decoy"), "{dash}");

    assert_eq!(
        fixture.cli(&["search", "--limit=3", "--", "lantern"]),
        bm25_three_mcp
    );
    assert_eq!(
        fixture.cli(&["search", "--limit", "3", "--", "lantern"]),
        bm25_three_mcp
    );

    let missing_limit = fixture.cli_result(&["search", "--limit", "--", "3", "lantern"]);
    assert!(
        missing_limit.is_err(),
        "`--limit -- 3 lantern` must not consume literal `3` as `--limit` value: {missing_limit:?}"
    );
}


#[test]
fn memory_search_counts_two_spans_with_identical_summary_as_two_matches() {
    let fixture = Fixture::new();
    let shared = "identical twilight summary text";
    fixture.call(
        "memory_create",
        json!({"range": "2026-09-05T08:00:00..2026-09-05T08:05:00", "summary": shared}),
    );
    fixture.call(
        "memory_create",
        json!({"range": "2026-09-05T09:00:00..2026-09-05T09:05:00", "summary": shared}),
    );
    // Index so both `literal_chunks` (trigram) and `score_attached_word` (BM25)
    // run through their attached covers over the single shared summary handle.
    fixture.cli(&["index"]);

    let bm25_one = text(&fixture.call(
        "memory_search",
        json!({"query": "twilight", "limit": 1}),
    ));
    assert!(
        bm25_one.contains(
            "(showing top 1 of 2 matching memories; pass a larger limit or limit=0 for all)"
        ),
        "{bm25_one}"
    );
    let lit_one = text(&fixture.call(
        "memory_search",
        json!({"query": "twilight", "literal": true, "limit": 1}),
    ));
    assert!(
        lit_one.contains(
            "(showing 1 of 2 matching memories; pass a larger limit or limit=0 for all)"
        ),
        "{lit_one}"
    );

    for lim in [2usize, 0usize] {
        let bm25_all = text(&fixture.call(
            "memory_search",
            json!({"query": "twilight", "limit": lim}),
        ));
        assert!(!bm25_all.contains("(showing "), "bm25 limit={lim}: {bm25_all}");
        assert_eq!(
            bm25_all.lines().filter(|l| l.contains(shared)).count(),
            2,
            "bm25 limit={lim}: {bm25_all}"
        );
        let lit_all = text(&fixture.call(
            "memory_search",
            json!({"query": "twilight", "literal": true, "limit": lim}),
        ));
        assert!(!lit_all.contains("(showing "), "lit limit={lim}: {lit_all}");
        assert_eq!(
            lit_all.lines().filter(|l| l.contains(shared)).count(),
            2,
            "lit limit={lim}: {lit_all}"
        );
    }
}
