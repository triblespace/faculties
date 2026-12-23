//! Body schema: the Reachy Mini body — perception in, action out — and the
//! deliberate sensory/touch captures it keeps in the pile.
//!
//! Renamed from `senses` (2026-06-16): the faculty is both afferent
//! (perception: look/listen/pose/feel) and efferent (action: gesture/move),
//! the whole embodied loop a vision-language-action model closes. "Body" is
//! the honest name for that loop.
//!
//! Only DELIBERATE captures land here — "I choose to remember this". The
//! continuous perception stream (live camera/mic/encoders) stays ephemeral
//! and is never minted into facts (periphery principle): there is no
//! continuous-capture command, so the ephemerality is structural.
//!
//! Each capture entity carries the raw payload (for vision: a PNG frame; for
//! touch: no payload, the signature lives in `pose`), the modality, optional
//! geometry, an optional deliberate note ("why I kept this"), and the
//! proprioceptive context at capture time (JSON state / touch signature) so a
//! future VLA model can ground the moment in the body state that produced it.

use triblespace::macros::id_hex;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, U256BE};
use triblespace::prelude::*;

/// Stable extrinsic scope for deliberate body captures and intents.
///
/// Minted with `trible genid` on 2026-08-07:
/// `7CF255AAA8D79CA997F991183611C6A5`.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("7CF255AAA8D79CA997F991183611C6A5");

/// Tag for a deliberate capture (a frame, an audio clip, or a felt touch).
pub const KIND_CAPTURE: Id = id_hex!("9C26C6EFD09EB2A401EF009FE9229E16");

// Speech moved OUT of `body` into the dedicated `voice` faculty (2026-06-30):
// speaking is its own organ. Utterances now live on the pile's `voice` branch
// (see `schemas::voice`). The body is the physical Reachy loop only.

/// Tag for an INTENT — a reasoned instruction (the perceive-then-reason model output): gemma's
/// perceive+reason output, the language the VLA is conditioned on. Unlike the
/// raw perception stream (ephemeral, periphery principle), intent is DELIBERATE
/// and kept — it fires only on salience (a handful a minute, never per-frame),
/// so the log is sparse and worth keeping: an auditable, replayable
/// train of thought. The VLA reads the LATEST intent by canonical
/// `metadata::created_at`, then intrinsic event ID for equal-time ties. There
/// is no shared mutable state; selection over the immutable event set is
/// deterministic and monotonic in storage.
pub const KIND_INTENT: Id = id_hex!("285A12E316AD15C9A6EA45969AB85A5C");

pub mod intent {
    use super::*;
    attributes! {
        /// The language instruction gemma emits and the VLA acts on
        /// ("someone's stroking your head — lean in, perk the antennas").
        /// The time coordinate is the canonical `metadata::created_at`.
        "C81A15C5C436CABC9328599858FA1B33" unsafe as pub text: Handle<UTF8String>;
    }

    /// Only tagged intent events compete. Other records in a shared workspace
    /// can have several tags and must never be treated as register states.
    /// Pick the event before looking for text so a missing payload cannot
    /// silently reactivate an older instruction.
    pub fn latest<P: triblespace::core::query::TriblePattern>(
        facts: &P,
    ) -> Option<(
        Id,
        Inline<inlineencodings::NsTAIInterval>,
        Inline<Handle<UTF8String>>,
    )> {
        use triblespace::core::metadata;
        let (id, created) = find!(
            (id: Id, created: Inline<inlineencodings::NsTAIInterval>),
            pattern!(facts, [{ ?id @
                metadata::tag: &KIND_INTENT,
                metadata::created_at: ?created,
            }])
        )
        .max_by_key(|(id, created)| (created.raw, *id))?;
        let body = find!(body: Inline<Handle<UTF8String>>, pattern!(facts, [{ id @ text: ?body }]))
            .min()?;
        Some((id, created, body))
    }
}

pub mod capture {
    use super::*;
    attributes! {
        /// The raw payload, content-addressed (PNG frame, WAV clip, …).
        /// Absent on touch captures (the signature lives in `pose`).
        "FC033C3E4E74105D83E8C44004AD8EB7" unsafe as pub frame: Handle<RawBytes>;
        /// MIME type of the payload (e.g. "image/png", "audio/wav").
        "ACB762F023B9AF391D914A4F00163192" as pub mime: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Pixel width (vision captures).
        "C5251A43428C595C36A276828ECDD232" unsafe as pub width: U256BE;
        /// Pixel height (vision captures).
        "D2CE800163450CE0A34AA164AE66E8FF" unsafe as pub height: U256BE;
        /// "vision" | "audio" | "touch" — the sense that produced this capture.
        "11487C7943FB2ED6A675A0E35477A966" as pub modality: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Optional deliberate note: why this moment was kept.
        "4E12AEBAB07830F8EEEF997957EA27D4" unsafe as pub note: Handle<UTF8String>;
        /// Proprioceptive context at capture (JSON: head pose / joints, or the
        /// touch signature), so a moment can be grounded in the body state
        /// that produced it.
        "509530F784B438714D7A6F2A236F2CFB" unsafe as pub pose: Handle<UTF8String>;
    }
}

/// Tag for a GAZE: a deliberate turn of the head toward a pixel of a frame,
/// with the frames and poses that show whether it got there. Every id of this
/// tag and the `gaze` and `gaze_step` attributes below was minted with
/// `trible genid` on 2026-12-08.
pub const KIND_GAZE: Id = id_hex!("F8026BC298568981365790167D946E00");

pub mod gaze {
    use super::*;
    use triblespace::prelude::inlineencodings::{GenId, F64};
    attributes! {
        /// The vision capture whose pixel was aimed at (its `capture::pose`
        /// is the head before the first move).
        "35A2E6E4E5867735C9E325B50305FA91" as pub aimed_in: GenId;
        /// The pixel aimed at, OpenCV convention (centre of pixel 0 at 0.0).
        "4978742E89B52D0749B49B2C09C84DC7" as pub u: F64;
        "96EA6B952DC6B90BD9A403254FED1713" as pub v: F64;
        /// The camera calibration used, as Soma served it (JSON
        /// `soma_client::camera_model::CameraCalibration`, with its source).
        "45F0C586A77007D87A4FC1404E4F64D1" as pub calibration: Handle<UTF8String>;
        /// The largest change per axis (yaw, pitch) of one move, radians.
        "9E2C912E23755A8537BC10C6802DF1F4" as pub max_step: F64;
        /// Off-centre angle under which the target counts as centred, radians.
        "5031AC998A2FF2BFE9BCCB7ADB443EBE" as pub tolerance: F64;
        /// How it ended: "centred", "lost", "stuck", "cap", "out_of_reach",
        /// "untextured" or "stopped".
        "CF80F8E29F5355EA4184F4AF2F8335CE" as pub outcome: Handle<UTF8String>;
        /// One entity per move.
        "89B18BBF3057C34BAE776ACCDE46EE4C" as pub step: GenId;
        /// With outcome "out_of_reach": the axis the head could not get
        /// there on, "yaw", "pitch" or "both". Minted 2026-12-08.
        "241719A68457D8C0336CDD3F4811E901" as pub out_of_reach_axis: Handle<UTF8String>;
        /// With outcome "stopped": where the loop stopped and why, in words
        /// (a turn whose delivery is unknown, a readback, frame or decode
        /// that failed after an accepted turn, no body yaw to check the neck
        /// against, a frame exposed before the move's boundary). Minted
        /// 2026-12-08.
        "882800D3CB1B97319AD7AEACE20D4CBE" as pub stopped: Handle<UTF8String>;
    }
}

pub mod gaze_step {
    use super::*;
    use triblespace::prelude::inlineencodings::{GenId, F64};
    attributes! {
        /// 1 for the first move.
        "71E7DB6B4C2909FEEEF41D429A885EDF" as pub index: U256BE;
        /// The head pose commanded (JSON x, y, z, roll, pitch, yaw).
        "A0E8103A8AA301664D476252F23317F3" as pub commanded: Handle<UTF8String>;
        /// How long the move was given, seconds.
        "BB369499BC89C3CE1601BB22A887E2EE" as pub duration: F64;
        /// The body state read back before the move, verbatim: the same blob
        /// as the previous frame's `capture::pose` (the aimed-in frame's for
        /// the first move). With `commanded` and the fresh frame's pose, the
        /// command against what happened reads straight off one step.
        "DD67ED16A30880088D4393E8AF9EBA8D" as pub before: Handle<UTF8String>;
        /// The vision capture taken after the move settled (its
        /// `capture::pose` is the body state read back after the move).
        /// Absent when no fresh frame was had (the gaze then says why in
        /// `gaze::stopped`).
        "9B18E11A5DE33B671A7A6117F33F142E" as pub fresh: GenId;
        /// What became of the command: "accepted" when the head took it and
        /// returned, "unknown" when the turn failed and the command may or
        /// may not have reached the head. Minted 2026-12-08.
        "7F34F5A105FFE608B73C3A8FD684A526" as pub delivery: Handle<UTF8String>;
        /// The body state read back after the move, verbatim. Absent when the
        /// readback failed ("accepted, no readback"). Minted 2026-12-08.
        "5F64A1239B1569C62BE2C247DAC0AADA" as pub after: Handle<UTF8String>;
        /// The fresh frame's boundary: the eye's clock (Soma's
        /// `CLOCK_MONOTONIC`, the clock of `capture_mono_ns`), nanoseconds,
        /// read after the move returned and its state was read back. The
        /// fresh frame's `capture_mono_ns` is at or past it: its exposure
        /// began after the move. Minted 2026-12-08.
        "85F1DBF7B60125957E6A65D546B96B72" as pub fresh_after_mono_ns: U256BE;
        /// Where the target patch was found in the fresh frame. Absent when it
        /// was not found with confidence.
        "2ACA5C60B8BA9AD492DB6F1456888842" as pub found_u: F64;
        "39D81BFAD1336BFFCED3A30E41D9459C" as pub found_v: F64;
        /// The prediction error, found minus predicted, pixels: the
        /// prediction is where the target's bearing lands under the SETTLED
        /// pose read back after the move, so this is the geometry's error
        /// (calibration, parallax), not the head's shortfall; that is
        /// `off_centre`. Absent when not found. (Named `residual_u`/`_v`
        /// until 8 Dec 2026; same ids, same meaning.)
        "E489B45A381338BA4FCBB4CAB977EB9E" as pub prediction_error_u: F64;
        "2F47908D4F7D5A0B95C94934B61F9171" as pub prediction_error_v: F64;
        /// How far from the optical axis the target was seen in the fresh
        /// frame, radians: what is still left to turn. Absent when not
        /// found. Minted 2026-12-08.
        "BCC0FCEF2BEE4AAD930C90395AB78A1B" as pub off_centre: F64;
        /// Best normalized cross-correlation of the search, found or not.
        "3B4EB5984DB35F48F1C70A18806BB138" as pub score: F64;
    }
}

/// Where a camera frame came from in its camera's stream, as Soma's held
/// camera stamps it (`x-soma-camera-frame`). On a gaze entity they describe
/// the frame aimed in; on a gaze step, its fresh frame. Absent when the eye
/// gave no stamp.
pub mod camera_frame {
    use super::*;
    attributes! {
        /// The camera open the frame belongs to; `seq` counts within it.
        "28C2824BDE2A51D6A4E8706BB25FEC89" as pub epoch: U256BE;
        "DADEED082DCB9FE6D89B3B1C6D17237C" as pub seq: U256BE;
        /// Capture instant on the camera host's clock, Unix nanoseconds.
        "03EF38DE462956964C649E13158F95F2" as pub capture_unix_ns: U256BE;
        /// Capture instant on the camera host's monotonic clock, nanoseconds.
        "80D044800D8E046A0EE8366FA54746FB" as pub capture_mono_ns: U256BE;
        /// When the camera host served the frame, on the same monotonic
        /// clock, nanoseconds (Soma's `x-soma-served-mono-ns`): served minus
        /// capture is how old the frame was when it was handed out. Minted
        /// 2026-12-08.
        "C0C921E0AAD8E86A909A99A5A53A6138" as pub served_mono_ns: U256BE;
    }
}
