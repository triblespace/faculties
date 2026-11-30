// Included in wemm::tests to exercise the ordinary faculty paths with the
// same scratch fixture and a separate resident-side Storage owner.
struct ScoreServer {
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    scores: Arc<std::sync::atomic::AtomicUsize>,
    embeddings: Arc<std::sync::atomic::AtomicUsize>,
}
impl Drop for ScoreServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.worker.take().unwrap().join().unwrap();
    }
}
fn score_server(fixture: &Fixture) -> ScoreServer {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let stop = Arc::new(AtomicBool::new(false));
    let scores = Arc::new(AtomicUsize::new(0));
    let embeddings = Arc::new(AtomicUsize::new(0));
    let storage =
        crate::storage::Storage::shared_local(fixture.pile.clone(), Some(fixture.key.clone()));
    let (s, n, e) = (stop.clone(), scores.clone(), embeddings.clone());
    let worker = std::thread::spawn(move || {
        while !s.load(Ordering::SeqCst) {
            storage
                .with_store(|store, signer, runtime| {
                    resident::serve_scoring(
                        store,
                        signer,
                        runtime,
                        |_| true,
                        |_, input| {
                            e.fetch_add(1, Ordering::SeqCst);
                            Ok(Some(stand_in_embedding(input)))
                        },
                        |_, index, query| {
                            n.fetch_add(1, Ordering::SeqCst);
                            Ok(Some(index.reconstructed_cosines(query)?))
                        },
                    )
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        storage.close().unwrap();
    });
    ScoreServer {
        stop,
        worker: Some(worker),
        scores,
        embeddings,
    }
}
fn no_cpu_score<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            FORBID_CPU_SCORE.with(|v| v.set(self.0));
        }
    }
    let _reset = Reset(FORBID_CPU_SCORE.with(|v| v.replace(true)));
    f()
}
fn keyed(scores: &ReconstructedCosines) -> Vec<([u8; 32], f64)> {
    use triblespace::prelude::blobencodings::RawBytes;
    use triblespace::prelude::inlineencodings::Handle;
    find!(key: Inline<Handle<RawBytes>>, scores.similar_to::<Handle<RawBytes>>(key, f64::NEG_INFINITY))
        .map(|key| (key.raw, scores.cosine(&key).unwrap())).collect()
}
fn file_scores(fixture: &Fixture, asked: &Asked, remote: bool) -> ReconstructedCosines {
    fixture
        .storage
        .with_store(|store, signer, runtime| {
            let source = fixture.storage.open_collection_local(
                store,
                crate::schemas::files::DEFAULT_SCOPE_ID,
                signer.verifying_key(),
            )?;
            let attrs = [crate::schemas::files::file::content.id()];
            if remote {
                return Ok(asked.cosines(store, source, &attrs, runtime)?.cosines);
            }
            let reader = store.snapshot()?;
            let target = register_index(store, source, &attrs, fixture.identity, &reader)?.1;
            let index = store
                .snapshot()?
                .collection(target)?
                .view::<NvFp4CosineIndex<Embedding>>()?;
            asked.score(&index)
        })
        .unwrap()
}

#[test]
fn resident_scores_preserve_tag_filter_before_limit_and_freshness() {
    if !isolated("resident_scores_preserve_tag_filter_before_limit_and_freshness") {
        return;
    }
    let fixture = fixture();
    let _env = fixture.env();
    let tagged = fixture
        .files
        .add_bytes(
            anybytes::Bytes::from_source(NOTE.to_vec()),
            "tagged.txt",
            "text/plain",
            &[],
        )
        .unwrap();
    text_of(|out| fixture.files.tag(&format!("{tagged:x}"), "selected", out)).unwrap();
    assert_ne!(axis(NOTE), axis(TAXES));
    seed_synthetic_wemm_indexes(&fixture.storage, fixture.identity);
    let server = score_server(&fixture);
    let tags = ["selected".to_owned()];
    let options = crate::files::operations::SimilarityOptions {
        tags: &tags,
        limit: 1,
        ..files_text("tax receipts")
    };
    let text = no_cpu_score(|| text_of(|out| fixture.files.similar(&options, out)).unwrap());
    assert!(
        text.contains("tagged.txt") && !text.contains("taxes.txt"),
        "{text}"
    );
    let asked = Asked::text_as(
        &fixture.storage,
        fixture.identity,
        "tax receipts",
        resident::SIMILAR_WAIT,
    )
    .unwrap();
    let first = no_cpu_score(|| file_scores(&fixture, &asked, true));
    assert_eq!(keyed(&first), keyed(&file_scores(&fixture, &asked, false)));
    let embeddings = server.embeddings.load(std::sync::atomic::Ordering::SeqCst);
    fixture
        .files
        .add_bytes(
            anybytes::Bytes::from_source(b"a newly indexed document".to_vec()),
            "new.txt",
            "text/plain",
            &[],
        )
        .unwrap();
    seed_synthetic_wemm_indexes(&fixture.storage, fixture.identity);
    let second = no_cpu_score(|| file_scores(&fixture, &asked, true));
    assert_eq!(second.len(), first.len() + 1);
    assert_eq!(keyed(&second), keyed(&file_scores(&fixture, &asked, false)));
    assert_eq!(
        server.embeddings.load(std::sync::atomic::Ordering::SeqCst),
        embeddings
    );
    assert!(server.scores.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    drop(server);
    fixture.storage.close().unwrap();
}

#[test]
fn resident_scores_preserve_memory_grouping_knowledge_archives_and_wake() {
    if !isolated("resident_scores_preserve_memory_grouping_knowledge_archives_and_wake") {
        return;
    }
    let fixture = fixture();
    let _env = fixture.env();
    let extra = fixture
        .knowledge
        .create("Other live page", "A different live document", &[], false)
        .unwrap();
    let _ = extra;
    assert_ne!(
        axis(BORROWING.as_bytes()),
        axis(b"A different live document")
    );
    // Archive the globally matching page through the ordinary operation.
    let selector = fixture.storage.with_store(|store, signer, runtime| {
        let source = fixture.storage.open_collection_read(store, crate::schemas::wiki::DEFAULT_SCOPE_ID, signer.verifying_key(), runtime)?;
        let facts = store.snapshot()?.collection(source)?.view::<TribleSet>()?;
        let title = "Borrowing".to_owned().to_blob().get_handle();
        Ok(find!(id: Id, pattern!(&facts, [{ ?id @ crate::schemas::wiki::attrs::title: title }])).next().unwrap())
    }).unwrap();
    fixture.knowledge.archive(&format!("{selector:X}")).unwrap();
    let image_bytes = (0..=255)
        .find_map(|n| {
            let mut out = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                1,
                1,
                image::Rgb([n, 0, 0]),
            ))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
            let bytes = out.into_inner();
            let a = axis(&bytes);
            (a != 0 && a != axis(SOURDOUGH.as_bytes()) && a != axis(BICYCLE.as_bytes()))
                .then_some(bytes)
        })
        .unwrap();
    let image_query = "x".repeat(axis(&image_bytes));
    // Add a second content to an existing chunk: its summary is not the best
    // match, but its image payload is, and it must appear only once.
    fixture.storage.with_store(|store, signer, _| {
        let source = fixture.storage.open_collection_local(store, crate::schemas::memory::DEFAULT_SCOPE_ID, signer.verifying_key())?;
        let facts = store.snapshot()?.collection(source)?.view::<TribleSet>()?;
        let summary = BICYCLE.to_owned().to_blob().get_handle();
        let chunk = find!(id: Id, pattern!(&facts, [{ ?id @ crate::schemas::memory::ctx::summary: summary }])).next().unwrap();
        let mut fragment = Fragment::empty();
        let image = fragment.put::<triblespace::prelude::blobencodings::RawBytes, _>(anybytes::Bytes::from_source(image_bytes.clone()));
        fragment += entity! { ExclusiveId::force_ref(&chunk) @ crate::schemas::memory::ctx::image: image };
        store.commit(source, signer, fragment)?;
        Ok(())
    }).unwrap();
    seed_synthetic_wemm_indexes(&fixture.storage, fixture.identity);
    let server = score_server(&fixture);
    no_cpu_score(|| {
        let memory = text_of(|out| fixture.memory.similar(&image_query, out)).unwrap();
        assert!(memory.trim_start().starts_with("1.000"), "{memory}");
        assert!(
            memory.find("bicycle").unwrap() < memory.find("Sourdough").unwrap(),
            "{memory}"
        );
        assert_eq!(memory.matches("bicycle").count(), 1, "{memory}");
        let knowledge = format!("{:?}", fixture.knowledge.similar("ownership").unwrap());
        assert!(
            knowledge.contains("Other live page") && !knowledge.contains("Borrowing"),
            "{knowledge}"
        );
        let tint = crate::orient::Orient::with_storage(fixture.storage.clone())
            .topic("baking bread", 4000);
        assert!(
            tint.memory_contents.is_some() && tint.knowledge_contents.is_some(),
            "{:?}",
            tint.diagnostics
        );
    });
    assert!(server.scores.load(std::sync::atomic::Ordering::SeqCst) >= 3);
    drop(server);
    fixture.storage.close().unwrap();
}

#[test]
fn embed_only_resident_selects_cpu_without_a_score_wait() {
    let fixture = fixture();
    assert!(
        resident::text_embedding(
            &fixture.storage,
            fixture.identity,
            "tax receipts",
            Duration::ZERO
        )
        .is_err()
    );
    assert_eq!(serve_once(&fixture.storage), 1);
    let asked = Asked::text_as(
        &fixture.storage,
        fixture.identity,
        "tax receipts",
        Duration::ZERO,
    )
    .unwrap();
    let started = Instant::now();
    let remote = file_scores(&fixture, &asked, true);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(keyed(&remote), keyed(&file_scores(&fixture, &asked, false)));
    // A new service accepts the old embed-only request unchanged.
    assert!(
        resident::text_embedding(
            &fixture.storage,
            fixture.identity,
            "another embedding",
            Duration::ZERO
        )
        .is_err()
    );
    let server = score_server(&fixture);
    let vector = resident::text_embedding(
        &fixture.storage,
        fixture.identity,
        "another embedding",
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(vector, unit("another embedding".len()));
    assert_eq!(server.scores.load(std::sync::atomic::Ordering::SeqCst), 0);
    drop(server);
    fixture.storage.close().unwrap();
}

/// Synthetic benchmark source: a small declaration generates a realistic
/// number of physical rows, without copying or publishing any live content.
struct BenchIndex(Index);
impl DeriveMapping for BenchIndex {
    type Source = SimpleArchive;
    type Target = NvFp4CosineSet<Embedding>;
    fn fragment(&self) -> Fragment {
        self.0.fragment()
    }
    fn bind(source: &Fragment, target: &Fragment) -> Result<Self, CollectionOperationError> {
        Index::bind(source, target).map(Self)
    }
    fn computable_here(&self) -> bool {
        true
    }
    fn map<R: StoreRead>(
        &self,
        source: &Blob<SimpleArchive>,
        reader: &R,
    ) -> Result<Blob<Self::Target>, CollectionOperationError> {
        use triblespace::core::{blob::TryFromBlob, metadata, repo::BlobStoreGet};
        let facts = TribleSet::try_from_blob(source.clone())
            .map_err(|e| CollectionOperationError::Fatal(e.to_string()))?;
        let spec = find!(spec: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(&facts, [{ _?id @ metadata::name: ?spec }]))
        .next()
        .unwrap();
        let spec: anybytes::View<str> = reader
            .get(spec)
            .map_err(|e| CollectionOperationError::Fatal(e.to_string()))?;
        let numbers: Vec<usize> = spec.split(',').map(|n| n.parse().unwrap()).collect();
        let (rows, keys) = (numbers[0], numbers[1]);
        let patterns: Vec<_> = (0..16 + rows.div_ceil(keys))
            .map(|i| mary::nn::nvfp4_cosine::QuantizedRow::quantize(&unit(i), 4096).unwrap())
            .collect();
        NvFp4CosineSet::from_quantized_rows_4096((0..rows).map(|i| {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&(i % keys).to_be_bytes());
            (key, patterns[i / keys + (i % keys) % 16].clone())
        }))
        .map_err(|e| CollectionOperationError::Fatal(e.to_string()))
    }
}

#[test]
#[ignore = "reserved CUDA; synthetic scratch-pile round trips at realistic row counts"]
fn resident_cuda_roundtrip_measurement() {
    use mary::nn::nvfp4_cosine::cuda_score::CudaReconstructedScorer4096;
    const GPU_CHILD: &str = "FACULTIES_CUDA_SCORE_CHILD";
    if let Some(paths) = std::env::var_os(GPU_CHILD) {
        let paths = PathBuf::from(paths);
        let service = crate::storage::Storage::shared_local(
            paths.join("scratch.pile"),
            Some(paths.join("scratch.key")),
        );
        let scorer = CudaReconstructedScorer4096::new(Default::default()).unwrap();
        while !paths.join("cuda-stop").exists() {
            service
                .with_store(|store, signer, runtime| {
                    resident::serve_scoring(
                        store,
                        signer,
                        runtime,
                        |_| true,
                        |_, input| {
                            let resident::Input::Text(text) = input else {
                                anyhow::bail!("benchmark uses text queries");
                            };
                            let variant = usize::from(*text.as_bytes().last().unwrap()) % 5;
                            let mut query = unit(0);
                            // Exact BF16 mixtures: each sample has distinct score
                            // bytes, so answer-blob dedup cannot erase reply cost.
                            query[1] = 0.25 + variant as f32 * 0.125;
                            Ok(Some(Ok(query)))
                        },
                        |_, index, embedding| {
                            let bytes: Vec<u8> = embedding
                                .iter()
                                .flat_map(|v| ((v.to_bits() >> 16) as u16).to_le_bytes())
                                .collect();
                            let prepared = scorer.prepare_bf16_bytes(&bytes)?;
                            let answer =
                                index.reconstructed_cosines_cuda_4096(&scorer, &prepared)?;
                            eprintln!("BENCH_CUDA rows={} keys={}", index.len(), answer.len());
                            Ok(Some(answer))
                        },
                    )
                })
                .unwrap();
            std::thread::sleep(resident::SERVE_POLL);
        }
        service.close().unwrap();
        return;
    }
    struct Child(Option<std::process::Child>);
    impl Drop for Child {
        fn drop(&mut self) {
            if let Some(child) = &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let fixture = fixture();
    let paths = fixture.pile.parent().unwrap();
    let log_path = paths.join("cuda-resident.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut server = Child(Some(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wemm::tests::resident_cuda_roundtrip_measurement",
                "--ignored",
                "--nocapture",
            ])
            .env(GPU_CHILD, paths)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    ));
    eprintln!(
        "BENCH caller_pid={} resident_pid={}",
        std::process::id(),
        server.0.as_ref().unwrap().id()
    );
    let mut expected_calls = 1; // the first tiny-index warm-up; later ones reuse it
    eprintln!(
        "BENCH host=runner_receipt device=NVIDIA_GB10 dimension=4096 n=5 units=ms cached_embedding=true model_forward=synthetic physical_segments=1 poll_ms=250"
    );
    for (name, rows, keys) in [
        ("memory", 24160, 11045),
        ("knowledge", 107591, 13194),
        ("files", 300781, 68275),
    ] {
        let target = fixture
            .storage
            .with_store(|store, signer, runtime| {
                let policy = crate::collection_names::private_policy(signer.verifying_key());
                let source = store.collection(&format!("roundtrip-{name}"), policy.clone())?;
                store.commit(
                    source,
                    signer,
                    entity! { triblespace::core::metadata::name: format!("{rows},{keys}") },
                )?;
                let mapping = BenchIndex(Index::new(
                    [triblespace::core::metadata::name.id()],
                    fixture.identity,
                    DEFAULT_WINDOW_CAP,
                )?);
                let target = store.derive_with(source, mapping, policy)?;
                runtime.block_on(store.maintain_with::<BenchIndex>(target, signer))?;
                Ok(target)
            })
            .unwrap();
        let index = fixture
            .storage
            .with_store(|store, _, _| {
                Ok(store
                    .snapshot()?
                    .collection(target)?
                    .view::<NvFp4CosineIndex<Embedding>>()?)
            })
            .unwrap();
        assert_eq!(index.len(), rows);
        // Warm kernel compilation/allocators using the small ordinary Files index.
        let warm = Asked::text_as(
            &fixture.storage,
            fixture.identity,
            "tax receipts",
            Duration::from_secs(10),
        )
        .unwrap();
        resident::with_wait(Duration::from_secs(30), || {
            no_cpu_score(|| file_scores(&fixture, &warm, true))
        });
        let mut remote_times = Vec::new();
        let mut cpu_times = Vec::new();
        let mut reply_probe = Vec::new();
        for rep in 0..5 {
            let query = format!("{name}-cached-query-{rep}");
            let _seed = Asked::text_as(
                &fixture.storage,
                fixture.identity,
                &query,
                Duration::from_secs(10),
            )
            .unwrap();
            let started = Instant::now();
            let asked = Asked::text_as(
                &fixture.storage,
                fixture.identity,
                &query,
                Duration::from_secs(10),
            )
            .unwrap();
            let remote = resident::with_wait(Duration::from_secs(30), || {
                fixture.storage.with_store(|store, _, runtime| {
                    let current = store
                        .snapshot()?
                        .collection(target)?
                        .view::<NvFp4CosineIndex<Embedding>>()?;
                    no_cpu_score(|| asked.score_in(store, runtime, target, &current))
                })
            })
            .unwrap();
            let mut remote_rank = keyed(&remote);
            remote_rank.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            let remote_ms = started.elapsed().as_secs_f64() * 1000.0;
            expected_calls += 1;
            let started = Instant::now();
            let asked = Asked::text_as(
                &fixture.storage,
                fixture.identity,
                &query,
                Duration::from_secs(10),
            )
            .unwrap();
            let cpu = fixture
                .storage
                .with_store(|store, _, _| {
                    let current = store
                        .snapshot()?
                        .collection(target)?
                        .view::<NvFp4CosineIndex<Embedding>>()?;
                    asked.score(&current)
                })
                .unwrap();
            let mut cpu_rank = keyed(&cpu);
            cpu_rank.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            let cpu_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(remote.len(), keys);
            let first_score = remote.iter().next().unwrap().1.to_bits();
            assert!(
                !reply_probe.contains(&first_score),
                "reply bytes must vary across samples"
            );
            reply_probe.push(first_score);
            let maximum_diff = keyed(&remote)
                .iter()
                .zip(keyed(&cpu))
                .map(|(a, b)| {
                    assert_eq!(a.0, b.0);
                    (a.1 - b.1).abs()
                })
                .fold(0f64, f64::max);
            let order_diff = remote_rank
                .iter()
                .zip(&cpu_rank)
                .filter(|(a, b)| a.0 != b.0)
                .count();
            assert_eq!(maximum_diff, 0.0);
            assert_eq!(order_diff, 0);
            eprintln!(
                "BENCH_SAMPLE population={name} rows={rows} keys={keys} rep={rep} remote_ms={remote_ms:.6} cpu_ms={cpu_ms:.6} max_score_diff={maximum_diff} order_diff={order_diff} exceeds_default_score_wait={}",
                remote_ms > 1000.0
            );
            remote_times.push(remote_ms);
            cpu_times.push(cpu_ms);
        }
        remote_times.sort_by(f64::total_cmp);
        cpu_times.sort_by(f64::total_cmp);
        eprintln!(
            "BENCH_RESULT population={name} remote_min={:.6} remote_median={:.6} remote_max={:.6} cpu_min={:.6} cpu_median={:.6} cpu_max={:.6}",
            remote_times[0],
            remote_times[2],
            remote_times[4],
            cpu_times[0],
            cpu_times[2],
            cpu_times[4]
        );
    }
    // The caller never creates a device: only this separate resident does.
    std::fs::write(paths.join("cuda-stop"), b"").unwrap();
    let status = server.0.as_mut().unwrap().wait().unwrap();
    server.0.take();
    let log = std::fs::read_to_string(&log_path).unwrap();
    eprintln!("{log}");
    assert!(status.success(), "resident process failed");
    let calls = log
        .lines()
        .filter(|line| line.contains("BENCH_CUDA rows="))
        .count();
    assert_eq!(
        calls, expected_calls,
        "every new request executed the CUDA callback"
    );
    fixture.storage.close().unwrap();
}

#[cfg(unix)]
#[test]
fn stopped_scoring_resident_falls_back_then_answers_after_continue() {
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0.id() as libc::pid_t, libc::SIGCONT);
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = fixture();
    let dir = fixture.pile.parent().unwrap();
    let mut child = Child(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wemm::tests::resident_serving_child",
                "--nocapture",
            ])
            .env(CHILD_ENV, dir)
            .env("FACULTIES_RESIDENT_SCORE_CHILD", "1")
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let asked = Asked::text_as(
        &fixture.storage,
        fixture.identity,
        "tax receipts",
        Duration::from_secs(10),
    )
    .unwrap();
    let pid = child.0.id() as libc::pid_t;
    pause_outside_a_pile_lock(pid);
    let started = Instant::now();
    let fallback = file_scores(&fixture, &asked, true);
    assert!(
        started.elapsed() >= resident::SCORE_WAIT && started.elapsed() < Duration::from_secs(5)
    );
    assert_eq!(
        keyed(&fallback),
        keyed(&file_scores(&fixture, &asked, false))
    );
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    let continued = no_cpu_score(|| file_scores(&fixture, &asked, true));
    assert_eq!(keyed(&continued), keyed(&fallback));
    std::fs::write(dir.join("stop"), b"").unwrap();
    assert!(child.0.wait().unwrap().success());
    fixture.storage.close().unwrap();
}
