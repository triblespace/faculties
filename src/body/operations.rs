//! Resident capture and intent operations. Device access lives in `device`;
//! publication, selected reads and returned bytes need no output or transport.

use super::{CaptureRow, IntervalValue, RawHandle, TextHandle};
use crate::clock;
#[cfg(test)]
use crate::collection_names::open_configured;
use crate::files::presentation::{present, ViewOptions};
use crate::out::Part;
use crate::schemas::body::{capture, DEFAULT_SCOPE_ID, KIND_CAPTURE, KIND_INTENT};
#[cfg(test)]
use crate::storage::FactRead;
use crate::storage::{AcquiringReader, FacultySnapshot};
use crate::storage::{FactArchive, Noted, Storage};
use anybytes::Bytes;
use anyhow::{bail, Context, Result};
use hifitime::Epoch;
use std::path::PathBuf;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};
use triblespace::core::collection::CollectionSnapshotExt;
#[cfg(test)]
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::*;

/// Already acquired signals. Bytes are archived exactly, never decoded or
/// normalized by capture. A subsequent bounded view may validate/convert them.
#[derive(Clone, Debug)]
pub enum Signal {
    Vision {
        bytes: Bytes,
        mime: String,
        width: u64,
        height: u64,
    },
    Audio {
        bytes: Bytes,
        mime: String,
    },
    Touch,
}

#[derive(Clone, Debug)]
pub struct CaptureInput {
    pub signal: Signal,
    /// Literal proprioception or touch signature; no path or JSON interpretation.
    pub pose: String,
    pub note: Option<String>,
}

impl CaptureInput {
    pub fn validate(&self) -> Result<()> {
        let (mime, kind) = match &self.signal {
            Signal::Vision {
                mime,
                width,
                height,
                ..
            } => {
                if *width == 0 || *height == 0 {
                    bail!("vision dimensions must be positive");
                }
                (mime, "image")
            }
            Signal::Audio { mime, .. } => (mime, "audio"),
            Signal::Touch => return Ok(()),
        };
        // Body's published MIME field is text, not the Files MIME model.
        if mime.contains('\0') {
            bail!("Body MIME must contain no NUL");
        }
        let parsed: mime::Mime = mime.parse().context("invalid capture MIME type")?;
        if parsed.type_().as_str() != kind || parsed.essence_str().contains('*') {
            bail!("{kind} capture requires a concrete {kind} MIME type");
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct CaptureReceipt {
    pub id: Id,
    pub modality: String,
    pub bytes: usize,
    pub dimensions: Option<(u64, u64)>,
    pub note: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CaptureSummary {
    pub id: Id,
    pub tai_ns: i128,
    pub modality: String,
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct CaptureExport {
    pub id: Id,
    pub bytes: Bytes,
    pub mime: Option<String>,
}
impl CaptureExport {
    pub fn uri(&self) -> String {
        format!("body:{:x}", self.id)
    }
}

#[derive(Clone, Debug)]
pub struct IntentObservation {
    pub id: Id,
    pub tai_ns: i128,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Body {
    storage: Storage,
}
impl Body {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }
    pub fn with_storage(storage: Storage) -> Self {
        Self { storage }
    }
    fn storage(&self) -> BodyStorage<'_> {
        BodyStorage {
            storage: &self.storage,
        }
    }

    /// One complete immutable capture and all its resident attachments.
    pub fn capture(&self, input: &CaptureInput) -> Result<CaptureReceipt> {
        let fragment = capture_fragment(input, clock::point_now()?)?;
        let id = fragment.root().expect("capture has one intrinsic root");
        let (modality, bytes, dimensions) = match &input.signal {
            Signal::Vision {
                bytes,
                width,
                height,
                ..
            } => ("vision", bytes.len(), Some((*width, *height))),
            Signal::Audio { bytes, .. } => ("audio", bytes.len(), None),
            Signal::Touch => ("touch", 0, None),
        };
        self.storage().publish(fragment)?;
        Ok(CaptureReceipt {
            id,
            modality: modality.to_owned(),
            bytes,
            dimensions,
            note: input.note.clone(),
        })
    }

    /// Publish a fragment built by a sibling verb (the gaze) through the same
    /// admission and derived-view upkeep as a capture.
    pub(super) fn publish_fragment(&self, fragment: Fragment) -> Result<()> {
        self.storage().publish(fragment)
    }

    /// Open storage, load the signing key, and verify WRITE admission on the
    /// Body collection without committing any facts. Called before hardware
    /// motion so a known-at-start storage or authority refusal ends with zero
    /// moves.
    pub(super) fn verify_write_ready(&self) -> Result<()> {
        self.storage().verify_write_ready()
    }

    /// Run `operation` against a single scoped store so multi-step verbs open
    /// and close the pile once.
    pub(super) fn scope_storage<T>(
        &self,
        operation: impl FnOnce(&Storage) -> Result<T>,
    ) -> Result<T> {
        self.storage.scope(operation)
    }

    pub fn set_intent(&self, text: &str) -> Result<IntentObservation> {
        let created = clock::point_now()?;
        let fragment = intent_fragment(text, created);
        let id = fragment.root().expect("intent has one intrinsic root");
        self.storage().publish(fragment)?;
        Ok(IntentObservation {
            id,
            tai_ns: interval_key(created),
            text: text.to_owned(),
        })
    }

    /// The current intent, read completely: it is the instruction a
    /// controller acts on, and a newer one held in a foundation that is away
    /// would leave a superseded instruction standing.
    pub fn intent(&self) -> Result<Option<IntentObservation>> {
        self.storage().with_indexed_view(latest_intent)
    }

    /// Notes only: this does not acquire frame or pose payloads. Read over
    /// what is here; the notes name each foundation that could not be loaded.
    pub fn list(&self) -> Result<Noted<Vec<CaptureSummary>>> {
        self.storage().with_view(|space, reader| {
            let mut rows = Vec::new();
            for (id, modality, created) in find!(
                (c: Id, m: TextHandle, t: IntervalValue),
                pattern!(space, [{ ?c @ metadata::tag: KIND_CAPTURE, capture::modality: ?m, metadata::created_at: ?t }])
            ) {
                let note = find!(h: TextHandle, pattern!(space, [{ id @ capture::note: ?h }]))
                    .next().map(|handle| reader.get::<View<str>, _>(handle)
                        .map(|text| text.to_string())
                        .map_err(|error| anyhow::anyhow!("read note for capture {id:X}: {error}")))
                    .transpose()?.unwrap_or_default();
                // A closed word: named by its handle, read only if unknown.
                let modality = match super::modality_name(modality) {
                    Some(name) => name.to_owned(),
                    None => reader.get::<View<str>, _>(modality)
                        .map(|text| text.to_string())
                        .map_err(|error| anyhow::anyhow!("read modality for capture {id:X}: {error}"))?,
                };
                rows.push(CaptureSummary { id, tai_ns: interval_key(created), modality, note });
            }
            rows.sort_by(|a, b| (b.tai_ns, b.id).cmp(&(a.tai_ns, a.id)));
            Ok(rows)
        })
    }

    /// Exact original bytes, never a perception. A touch has no file payload.
    /// The selected capture/frame and reader stay in one frozen observation.
    /// Read over what is here: a capture not found may be in a foundation the
    /// notes name.
    pub fn get(&self, id: &str) -> Result<Noted<CaptureExport>> {
        validate_selector(id)?;
        self.storage().with_view(|space, reader| {
            let ids = find!(c: Id, pattern!(space, [{ ?c @ metadata::tag: KIND_CAPTURE }]));
            let needle = id.to_ascii_lowercase();
            let mut matches = ids.filter(|candidate| format!("{candidate:x}").starts_with(&needle));
            let id = matches
                .next()
                .with_context(|| format!("no capture matching '{id}'"))?;
            if matches.next().is_some() {
                bail!("ambiguous capture prefix '{needle}'");
            }
            let handle = find!(h: RawHandle, pattern!(space, [{ id @ capture::frame: ?h }]))
                .next()
                .context("capture has no frame payload (a touch capture has no file)")?;
            let mime = find!(m: TextHandle, pattern!(space, [{ id @ capture::mime: ?m }]))
                .next()
                .map(|handle| {
                    reader
                        .get::<View<str>, _>(handle)
                        .map(|text| text.to_string())
                        .map_err(|error| anyhow::anyhow!("read MIME for capture {id:X}: {error}"))
                })
                .transpose()?;
            let bytes = reader
                .get(handle)
                .map_err(|error| anyhow::anyhow!("read frame for capture {id:X}: {error}"))?;
            Ok(CaptureExport { id, bytes, mime })
        })
    }

    /// Bounded derived perception through the shared Files presenter. Original
    /// bytes remain unchanged; unsupported media returns an explicit error.
    pub fn view(&self, id: &str, options: &ViewOptions) -> Result<Noted<Part>> {
        options.validate()?;
        let Noted {
            value: export,
            notes,
        } = self.get(id)?;
        let mime = export
            .mime
            .as_deref()
            .context("capture has no MIME type; use get for original bytes")
            .map_err(|error| crate::storage::with_unread_notes(error, &notes))?;
        Ok(Noted {
            value: present(export.bytes, mime, options)?,
            notes,
        })
    }
}

pub fn validate_selector(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "capture selector must be a nonempty hexadecimal ID or prefix, at most 32 characters"
        );
    }
    Ok(())
}

/// Build the same canonical record used by the device path, without a store.
pub fn capture_fragment(input: &CaptureInput, created: IntervalValue) -> Result<Fragment> {
    input.validate()?;
    super::validate_point("capture creation time", created)?;
    let mut fragment = Fragment::empty();
    let (modality, frame, mime, width, height) = match &input.signal {
        Signal::Vision {
            bytes,
            mime,
            width,
            height,
        } => (
            "vision",
            Some(fragment.put::<blobencodings::RawBytes, _>(bytes.clone())),
            Some(fragment.put::<blobencodings::UTF8String, _>(mime.clone())),
            Some((*width).to_inline()),
            Some((*height).to_inline()),
        ),
        Signal::Audio { bytes, mime } => (
            "audio",
            Some(fragment.put::<blobencodings::RawBytes, _>(bytes.clone())),
            Some(fragment.put::<blobencodings::UTF8String, _>(mime.clone())),
            None,
            None,
        ),
        Signal::Touch => ("touch", None, None, None, None),
    };
    let modality = fragment.put::<blobencodings::UTF8String, _>(modality.to_owned());
    let pose = fragment.put::<blobencodings::UTF8String, _>(input.pose.clone());
    let note = input
        .note
        .as_ref()
        .map(|note| fragment.put::<blobencodings::UTF8String, _>(note.clone()));
    fragment += super::capture_record(&CaptureRow {
        id: KIND_CAPTURE,
        created_at: created,
        frame,
        mime,
        width,
        height,
        modality,
        note,
        pose,
    });
    Ok(fragment)
}

fn intent_fragment(text: &str, created: IntervalValue) -> Fragment {
    let mut fragment = Fragment::empty();
    let text = fragment.put::<blobencodings::UTF8String, _>(text.to_owned());
    fragment += super::intent_record(&super::IntentRow {
        id: KIND_INTENT,
        created_at: created,
        text,
    });
    fragment
}

pub(super) fn interval_key(interval: IntervalValue) -> i128 {
    let (lower, _): (Epoch, Epoch) = interval.try_from_inline().expect("valid TAI interval");
    lower.to_tai_duration().total_nanoseconds()
}

fn latest_intent<R: BlobStoreGet>(
    snapshot: &super::BodySnapshot<R>,
) -> Result<Option<IntentObservation>> {
    let Some(row) = super::latest_intent(snapshot.facts(), snapshot.intent_register())? else {
        return Ok(None);
    };
    let text: View<str> = snapshot
        .store_snapshot()
        .get(row.text)
        .map_err(|error| anyhow::anyhow!("read latest intent {:X}: {error}", row.id))?;
    Ok(Some(IntentObservation {
        id: row.id,
        tai_ns: interval_key(row.created_at),
        text: text.to_string(),
    }))
}

#[derive(Clone, Copy)]
struct BodyStorage<'a> {
    storage: &'a Storage,
}

impl BodyStorage<'_> {
    fn verify_write_ready(&self) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = self.storage.open_collection_write_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer.preflight_command(collection, "Body", "body show", runtime)
        })
    }

    fn publish(&self, fragment: Fragment) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = self.storage.open_collection_write_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer
                .commit_command(collection, fragment, "Body", "body show", runtime)
                .context("publish native Body collection fragment")?;
            runtime
                .block_on(async {
                    let intents = super::intent_register_for_source(writer.store(), collection)?;
                    writer.ensure_downstream_with(collection, intents).await
                })
                .context("Body facts were committed, but ensuring its derived views failed")
        })
    }

    /// One read over what is here: the answer, with notes naming each
    /// foundation that could not be loaded; a failure carries them too.
    fn with_view<T>(
        &self,
        f: impl FnOnce(&FactArchive, &AcquiringReader<FacultySnapshot>) -> Result<T>,
    ) -> Result<Noted<T>> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let source =
                self.storage
                    .open_collection_read_as(pile, DEFAULT_SCOPE_ID, &node, runtime)?;
            let (_, collection_rank9) = crate::storage::attach_fact_indexes(pile, source)?;
            let store_snapshot = AcquiringReader::new(
                pile.snapshot().context("freeze Body fact collection")?,
                runtime.clone(),
            );
            let mut notes = Vec::new();
            let facts = crate::storage::acquire_facts_noted(
                &store_snapshot,
                collection_rank9,
                "Body",
                &mut notes,
            )
            .context("read maintained Body fact collection")?;
            let value = f(&facts, &store_snapshot)
                .map_err(|error| crate::storage::with_unread_notes(error, &notes))?;
            Ok(Noted { value, notes })
        })
    }

    fn with_indexed_view<T>(
        &self,
        f: impl FnOnce(&super::BodySnapshot<AcquiringReader<FacultySnapshot>>) -> Result<T>,
    ) -> Result<T> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let source =
                self.storage
                    .open_collection_read_as(pile, DEFAULT_SCOPE_ID, &node, runtime)?;
            let (_, rank9) = crate::storage::attach_fact_indexes(pile, source)?;
            let target = super::intent_register_for_source(pile, source)?;
            let store_snapshot = AcquiringReader::new(pile.snapshot()?, runtime.clone());
            let facts = crate::storage::acquire_facts(&store_snapshot, rank9)?;
            let selected = store_snapshot.attached_acquiring(target)?;
            let intents =
                selected.view::<triblespace::core::collection::lww_register::LwwIndex>()?;
            if !selected.residual().is_empty() {
                bail!(
                    "Body intent register has {} unread foundations",
                    selected.residual().len()
                );
            }
            let intents = intents.query()?;
            f(&super::BodySnapshot {
                facts,
                store_snapshot,
                intents,
            })
        })
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::storage::{initialize_signer, load_signer, open_pile_strict_as};
    use triblespace::core::collection::lww_register::LwwIndex;

    #[test]
    fn typed_body_checks_motion_authority_and_reopens_capture_and_intent() -> Result<()> {
        use crate::storage::{Author, KeyedWriteRefused};
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("body.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        let other = dir.path().join("other.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        signing_key_file::init_typed(&other, SCHEME_ML_DSA_44)?;
        let storage = Storage::shared_local(path.clone(), Some(key));
        let root = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            Ok(storage
                .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?
                .handle())
        })?;
        let storage = storage.with_collections([(DEFAULT_SCOPE_ID, root)].into());
        let body = Body::with_storage(storage.clone());
        body.verify_write_ready()?;
        let intent = body.set_intent("look at the thyme")?;
        let capture = body.capture(&CaptureInput {
            signal: Signal::Audio {
                bytes: Bytes::from_source(b"thyme".to_vec()),
                mime: "audio/wav".into(),
            },
            pose: "{}".into(),
            note: None,
        })?;
        storage.close()?;

        let denied = Body::with_storage(
            Storage::new(path, Some(other)).with_collections([(DEFAULT_SCOPE_ID, root)].into()),
        );
        for error in [
            denied.verify_write_ready().unwrap_err(),
            denied.set_intent("elsewhere").unwrap_err(),
        ] {
            assert_eq!(
                error
                    .downcast_ref::<KeyedWriteRefused>()
                    .context("expected WRITE refusal")?
                    .collection,
                root
            );
        }
        assert_eq!(body.intent()?.unwrap().id, intent.id);
        assert_eq!(body.list()?.value.len(), 1);
        assert_eq!(
            &body.get(&format!("{:x}", capture.id))?.value.bytes[..],
            b"thyme"
        );
        storage.with_authored(|writer, _| {
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;
        storage.close()
    }

    #[test]
    fn body_publication_reaches_facts_and_intent_for_a_preparing_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("body.pile");
        let key = directory.path().join("body.key");
        std::fs::File::create(&path).unwrap();
        initialize_signer(&path, Some(&key)).unwrap();
        let body = Body::new(path.clone(), Some(key.clone()));
        let intent = body.set_intent("observe the completed write").unwrap();
        let capture = body
            .capture(&CaptureInput {
                signal: Signal::Touch,
                pose: "{}".to_owned(),
                note: None,
            })
            .unwrap();
        let intent_id = intent.id;
        let capture_id = capture.id;
        let signer = load_signer(&path, Some(&key)).unwrap();
        let mut pile = open_pile_strict_as(&path, signer.verifying_key()).unwrap();
        let source = open_configured(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key()).unwrap();
        let succinct = pile.attach(source, simple_to_succinct()).unwrap();
        let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
        let intents =
            crate::body::intent_register_collection(&mut pile, signer.verifying_key()).unwrap();
        // Maintenance is the reader's job: prepare facts and the intent
        // register, then observe what publication committed.
        let snapshot = pollster::block_on(async {
            drop(pile.maintain_attached(succinct, &signer).await?);
            drop(pile.maintain_attached(rank9, &signer).await?);
            pile.maintain_attached(intents, &signer).await
        })
        .unwrap();
        let facts = snapshot.read_facts(rank9).unwrap();
        assert!(exists!(
            pattern!(&facts, [{ intent_id @ metadata::tag: &KIND_INTENT }])
        ));
        assert!(exists!(
            pattern!(&facts, [{ capture_id @ metadata::tag: &KIND_CAPTURE }])
        ));
        let winners = snapshot
            .attached(intents)
            .unwrap()
            .view::<LwwIndex>()
            .unwrap()
            .query()
            .unwrap();
        assert_eq!(winners.winner(KIND_INTENT), Some(intent.id));
        pile.close().unwrap();
    }
}

#[cfg(test)]
mod residual_tests {
    use super::*;
    use crate::storage::residual_fixture::{
        is_fault, malformed_attachment_in, malformed_in, refuses_incomplete, storage, strand_in,
        unrelated_fragment,
    };

    fn touch(note: &str) -> CaptureInput {
        CaptureInput {
            signal: Signal::Touch,
            pose: "pose".to_owned(),
            note: Some(note.to_owned()),
        }
    }

    /// A foundation of the Body collection is stranded on another host:
    /// captures and intents are still written, the capture list answers over
    /// what is here and names it, a capture not found carries the note, and
    /// the current intent, the instruction a controller acts on, refuses.
    #[test]
    fn captures_go_on_while_a_body_foundation_is_away() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let body = Body::with_storage(storage.clone());
        body.capture(&touch("resident")).unwrap();
        let away = strand_in(&storage, DEFAULT_SCOPE_ID, unrelated_fragment());
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));

        body.capture(&touch("meanwhile")).unwrap();
        body.set_intent("look left").unwrap();
        let listed = body.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(named(&listed.notes), "{:?}", listed.notes);
        let error = body.get("abcdef").unwrap_err();
        assert!(format!("{error:#}").contains(&away), "{error:#}");
        let error = body.intent().unwrap_err();
        assert!(refuses_incomplete(&error, &away), "{error:#}");
        storage.close().unwrap();
    }

    #[test]
    fn body_names_raw_pending_but_rejects_malformed_selected_attachments() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let body = Body::with_storage(storage.clone());
        let pending = malformed_in(&storage, DEFAULT_SCOPE_ID);
        let listed = body.list().unwrap();
        assert!(listed.notes.iter().any(|note| note.contains(&pending)));
        malformed_attachment_in(&storage, DEFAULT_SCOPE_ID);
        let error = body.list().unwrap_err();
        assert!(is_fault(&error), "{error:#}");
        storage.close().unwrap();
    }
}
