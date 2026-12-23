//! Canonical Body records and maintained collection views.
//!
//! Body is an immutable log of deliberate captures and sparse VLA intents.
//! Writers construct intrinsically identified records. Ordinary readers query
//! the decodable rows they need from a shard-preserving Succinct view.

use crate::storage::FactRead;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

pub mod device;
pub mod gaze;
pub mod gaze_wire;
pub mod host;
pub mod mcp;
mod operations;
pub mod presentation;
pub mod soma;
pub use operations::*;

use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::SigningKey;
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::pile::{Pile, PileSnapshot};
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;

use crate::collection_names::open_configured;
use crate::schemas::body::{capture, intent, DEFAULT_SCOPE_ID, KIND_CAPTURE, KIND_INTENT};
use crate::storage::FactArchive;

pub type IntervalValue = Inline<inlineencodings::NsTAIInterval>;
pub type RawHandle = Inline<inlineencodings::Handle<blobencodings::RawBytes>>;
pub type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;
pub type DimensionValue = Inline<inlineencodings::U256BE>;

/// One exact deliberate capture projected from the Body collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureRow {
    pub id: Id,
    pub created_at: IntervalValue,
    pub frame: Option<RawHandle>,
    pub mime: Option<TextHandle>,
    pub width: Option<DimensionValue>,
    pub height: Option<DimensionValue>,
    pub modality: TextHandle,
    pub note: Option<TextHandle>,
    pub pose: TextHandle,
}

/// One exact sparse VLA intent projected from the Body collection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntentRow {
    pub id: Id,
    pub created_at: IntervalValue,
    pub text: TextHandle,
}

/// Body facts and the reader for their payloads from one frozen snapshot.
pub struct BodySnapshot<R = PileSnapshot> {
    facts: FactArchive,
    store_snapshot: R,
}

impl<R> BodySnapshot<R> {
    /// Shard-preserving facts from the resident target collection.
    pub fn facts(&self) -> &FactArchive {
        &self.facts
    }

    /// Store snapshot for the selected facts.
    pub fn store_snapshot(&self) -> &R {
        &self.store_snapshot
    }

    /// Consume the snapshot into facts and their reader.
    pub fn into_parts(self) -> (FactArchive, R) {
        (self.facts, self.store_snapshot)
    }
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn validate_point(field: &str, interval: IntervalValue) -> Result<()> {
    let (start, end): (i128, i128) = interval
        .try_from_inline()
        .map_err(|error| anyhow!("decode {field}: {error:?}"))?;
    if start != end {
        bail!("{field} must be a point interval");
    }
    Ok(())
}

/// Build the canonical intrinsic record around already-stored capture
/// payload handles.
pub fn capture_record(row: &CaptureRow) -> Fragment {
    entity! {
        metadata::tag: &KIND_CAPTURE,
        metadata::created_at: row.created_at,
        capture::frame?: row.frame.as_ref(),
        capture::mime?: row.mime.as_ref(),
        capture::width?: row.width.as_ref(),
        capture::height?: row.height.as_ref(),
        capture::modality: row.modality,
        capture::note?: row.note.as_ref(),
        capture::pose: row.pose,
    }
}

/// Build the canonical intrinsic record around an already-stored intent text.
pub fn intent_record(row: &IntentRow) -> Fragment {
    entity! {
        metadata::tag: &KIND_INTENT,
        metadata::created_at: row.created_at,
        intent::text: row.text,
    }
}

/// The content handle of `value` as text, which is how a closed word is
/// compared against a stored one without reading the stored blob.
pub fn text_handle(value: &str) -> TextHandle {
    value.to_owned().to_blob().get_handle()
}

/// The capture modality word whose text has this handle, if it is one of the
/// three this faculty knows.
pub fn modality_name(handle: TextHandle) -> Option<&'static str> {
    ["vision", "audio", "touch"]
        .into_iter()
        .find(|name| text_handle(name) == handle)
}

fn validate_capture_shape(row: &CaptureRow) -> Result<()> {
    validate_point("capture creation time", row.created_at)?;
    match modality_name(row.modality) {
        Some("vision") => {
            if row.frame.is_none()
                || row.mime.is_none()
                || row.width.is_none()
                || row.height.is_none()
            {
                bail!(
                    "vision capture {} requires frame, MIME, width, and height",
                    fmt_id(row.id)
                );
            }
        }
        Some("audio") => {
            if row.frame.is_none() || row.mime.is_none() {
                bail!("audio capture {} requires frame and MIME", fmt_id(row.id));
            }
            if row.width.is_some() || row.height.is_some() {
                bail!(
                    "audio capture {} cannot carry image dimensions",
                    fmt_id(row.id)
                );
            }
        }
        Some("touch") => {
            if row.frame.is_some()
                || row.mime.is_some()
                || row.width.is_some()
                || row.height.is_some()
            {
                bail!(
                    "touch capture {} cannot carry frame, MIME, or image dimensions",
                    fmt_id(row.id)
                );
            }
        }
        _ => bail!("capture {} has unknown modality", fmt_id(row.id)),
    }
    Ok(())
}

/// Decode one capture open-world: a capture lacking a required field is not
/// one (`None`), and a field with several values yields the byte-smallest one
/// (the smallest tuple for the required fields).
pub fn decode_capture<P: TriblePattern>(space: &P, id: Id) -> Result<Option<CaptureRow>> {
    let Some((created_at, modality, pose)) = find!(
        (created_at: IntervalValue, modality: TextHandle, pose: TextHandle),
        pattern!(space, [{ id @
            metadata::created_at: ?created_at,
            capture::modality: ?modality,
            capture::pose: ?pose,
        }])
    )
    .min() else {
        return Ok(None);
    };
    let row = CaptureRow {
        id,
        created_at,
        frame: find!(
            value: RawHandle,
            pattern!(space, [{ id @ capture::frame: ?value }])
        )
        .min(),
        mime: find!(
            value: TextHandle,
            pattern!(space, [{ id @ capture::mime: ?value }])
        )
        .min(),
        width: find!(
            value: DimensionValue,
            pattern!(space, [{ id @ capture::width: ?value }])
        )
        .min(),
        height: find!(
            value: DimensionValue,
            pattern!(space, [{ id @ capture::height: ?value }])
        )
        .min(),
        modality,
        note: find!(
            value: TextHandle,
            pattern!(space, [{ id @ capture::note: ?value }])
        )
        .min(),
        pose,
    };
    validate_capture_shape(&row)?;
    Ok(Some(row))
}

/// Decode one intent with the same open-world reading as [`decode_capture`].
pub fn decode_intent<P: TriblePattern>(space: &P, id: Id) -> Result<Option<IntentRow>> {
    let Some((created_at, text)) = find!(
        (created_at: IntervalValue, text: TextHandle),
        pattern!(space, [{ id @
            metadata::created_at: ?created_at,
            intent::text: ?text,
        }])
    )
    .min() else {
        return Ok(None);
    };
    let row = IntentRow {
        id,
        created_at,
        text,
    };
    validate_point("intent creation time", row.created_at)?;
    Ok(Some(row))
}

/// Read one intent from the same fact cover as the rest of Body.
pub fn latest_intent<P: TriblePattern>(facts: &P) -> Option<IntentRow> {
    intent::latest(facts).map(|(id, created_at, text)| IntentRow {
        id,
        created_at,
        text,
    })
}

/// Attach the resident facts without advancing maintenance.
pub async fn materialize_indexed_collection(
    pile: &mut Pile,
    signer: &SigningKey,
) -> Result<BodySnapshot> {
    let source = open_configured(pile, DEFAULT_SCOPE_ID, signer.verifying_key())?;
    let succinct = pile.attach(source, simple_to_succinct())?;
    let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
    let store_snapshot = pile.snapshot().context("freeze resident Body targets")?;
    let facts = store_snapshot
        .read_facts(rank9)
        .context("read maintained Body fact collection")?;
    Ok(BodySnapshot {
        facts,
        store_snapshot,
    })
}

#[cfg(test)]
pub(crate) fn carry_for_tests(pile: &mut Pile, signer: &SigningKey) {
    let source = open_configured(pile, DEFAULT_SCOPE_ID, signer.verifying_key()).unwrap();
    crate::storage::carry_facts(pile, source, signer);
}

#[cfg(test)]
mod soma_tests;

#[cfg(test)]
mod tests {
    use hifitime::Epoch;
    use triblespace::core::id::ExclusiveId;
    use triblespace::core::inline::TryToInline;
    use triblespace::core::metadata;
    use triblespace::macros::entity;

    use super::*;

    fn at(seconds: f64) -> IntervalValue {
        let point = Epoch::from_tai_seconds(seconds);
        (point, point).try_to_inline().unwrap()
    }

    fn vision() -> Fragment {
        let mut fragment = Fragment::empty();
        let frame = fragment.put::<blobencodings::RawBytes, _>(vec![1, 2, 3]);
        let pose = fragment.put::<blobencodings::UTF8String, _>("{}".to_owned());
        let note = fragment.put::<blobencodings::UTF8String, _>("kept".to_owned());
        let mime = fragment.put::<blobencodings::UTF8String, _>("image/png".to_owned());
        let modality = fragment.put::<blobencodings::UTF8String, _>("vision".to_owned());
        fragment += capture_record(&CaptureRow {
            id: KIND_CAPTURE,
            created_at: at(1.0),
            frame: Some(frame),
            mime: Some(mime),
            width: Some(640_u64.to_inline()),
            height: Some(480_u64.to_inline()),
            modality,
            note: Some(note),
            pose,
        });
        fragment
    }

    #[test]
    fn unrelated_tags_cannot_select_or_hide_an_intent() {
        let first = intent_record(&IntentRow {
            id: KIND_INTENT,
            created_at: at(1.0),
            text: text_handle("first"),
        });
        let unrelated = entity! {
            metadata::tag*: [KIND_CAPTURE, *genid()],
            metadata::created_at: at(2.0),
        };
        let mut facts = first.facts().clone() + unrelated.facts().clone();
        assert_eq!(latest_intent(&facts).unwrap().id, first.root().unwrap());
        let missing = entity! { metadata::tag: &KIND_INTENT, metadata::created_at: at(3.0) };
        facts += missing.facts().clone();
        assert_eq!(latest_intent(&facts), None);
    }

    #[test]
    fn decoding_rejects_capture_shape_conflicts() {
        let pose: TextHandle = Inline::new([0xC3; 32]);
        let malformed = entity! {
            metadata::tag: &KIND_CAPTURE,
            metadata::created_at: at(1.0),
            capture::modality: "touch",
            capture::pose: pose,
            capture::mime: "image/png",
        };
        let id = malformed.root().unwrap();
        let error = decode_capture(malformed.facts(), id).unwrap_err();
        assert!(error.to_string().contains("touch capture"));
    }

    #[test]
    fn decoding_skips_a_capture_lacking_a_field_and_picks_among_repeated_values() {
        let canonical = vision();
        let id = canonical.root().unwrap();
        let bare = Id::new([0xD4; 16]).unwrap();
        let mut facts = canonical.facts().clone();
        facts += entity! { ExclusiveId::force_ref(&bare) @
            metadata::tag: &KIND_CAPTURE,
            metadata::created_at: at(2.0),
            capture::modality: "touch",
        };
        facts += entity! { ExclusiveId::force_ref(&id) @
            metadata::created_at: at(9.0),
            capture::note: "second",
        };
        assert!(decode_capture(&facts, bare).unwrap().is_none());
        let row = decode_capture(&facts, id).unwrap().unwrap();
        assert_eq!(row.created_at, at(1.0).min(at(9.0)));
        let notes: Vec<TextHandle> =
            find!(value: TextHandle, pattern!(&facts, [{ id @ capture::note: ?value }])).collect();
        assert_eq!(notes.len(), 2);
        assert_eq!(row.note, notes.into_iter().min());
    }
}
