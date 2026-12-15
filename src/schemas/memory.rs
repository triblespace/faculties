//! Memory schema: immutable episodic journal chunks with time spans and
//! provenance links back to exec results or archived messages. Cover trees are
//! derived from temporal containment rather than stored as revision state.
//!
//! Used by `memory.rs` (the faculty CLI) and by any downstream consumer
//! that wants to read memory chunks from a pile.

use triblespace::macros::id_hex;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{GenId, Handle, NsTAIInterval};
use triblespace::prelude::*;

/// Stable extrinsic scope of the immutable episodic Memory journal.
///
/// Minted with `trible genid` on 2026-08-28:
/// `E2C3B4C4BE14218DE4B3EAC63EC1DEB5`.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("E2C3B4C4BE14218DE4B3EAC63EC1DEB5");

/// Retired native Memory revision-DAG scope. Its named collection is read only
/// by the explicit journal-epoch migration; ordinary faculties never open it.
///
/// Minted with `trible genid` on 2026-08-09:
/// `E12E0AF29345CA6D9C58A32B50BAC9D8`.
pub const LEGACY_DAG_SCOPE_ID: Id = id_hex!("E12E0AF29345CA6D9C58A32B50BAC9D8");

/// Stable extrinsic scope of persona-scoped Comb cursor state.
///
/// Minted with `trible genid` on 2026-08-08 in the canonical Memory/Comb
/// collection lineage. Archive replay shares this scope; Archive facts never
/// enter it.
pub const DEFAULT_COMB_SCOPE_ID: Id = id_hex!("6CB9F473105A56504531486F14382F78");

pub const KIND_CHUNK_ID: Id = id_hex!("40E6004417F9B767AFF1F138DE3D3AAC");

/// Historical Memory retraction marker, retained only so migrations can decode
/// the retired revision-DAG collection. The episodic journal never emits or
/// interprets it.
pub const KIND_RETRACTION: Id = id_hex!("89ACC4C9A8B961A529CC5DB19C2D393B");

/// A correction record: what recall presents in place of a faulty memory.
///
/// The journal keeps every memory, the faulty one included, readable by id.
/// A record says, for one original (`correction::of`), which chunk recall
/// shows instead (`correction::presents`; none withdraws it from recall, the
/// original itself restores it), and which earlier records of the same
/// original it follows (`correction::after`). Readers present the heads: the
/// records no later record follows. Concurrent heads all stand, as a conflict
/// a reader names rather than settles. This is new vocabulary on purpose: the
/// retired revision DAG above (`LEGACY_DAG_SCOPE_ID`, `KIND_RETRACTION`,
/// `ctx::supersedes`) stays inert, because old chunks carry those edges in
/// their identity cores and giving them meaning would retract history.
///
/// Minted with `trible genid` on 2026-12-15: `E7EF9C470527CF6A4F1CD90ACECCF12F`.
pub const KIND_CORRECTION: Id = id_hex!("E7EF9C470527CF6A4F1CD90ACECCF12F");

/// Attributes of a correction record ([`KIND_CORRECTION`]), all in its
/// intrinsic identity: the same correction written twice is one record.
///
/// Anchors minted with `trible genid` on 2026-12-15.
pub mod correction {
    use super::*;
    attributes! {
        /// The original memory chunk this record corrects: its immutable id,
        /// never a span, since equal-looking spans can differ below a second.
        "D7763445FF279DB2521AB19028F9166E" as of: GenId;
        /// The chunk recall presents in the original's place: a new chunk
        /// written at the original's span, or the original itself (a
        /// restore). Absent: the original is withdrawn from recall.
        "A8705428581783F8D371CA7F0774123F" as presents: GenId;
        /// An earlier record of the same original that this one follows.
        "8B84F6851DFAD44D9BBE48DBA5A5DD49" as after: GenId;
    }
}

pub const KIND_EXEC_RESULT: Id = id_hex!("DF7165210F066E84D93E9A430BB0D4BD");

pub const KIND_ARCHIVE_MESSAGE: Id = id_hex!("1A0841C92BBDA0A26EA9A8252D6ECD9B");

/// Tag for historical BM25 search-index entities in Memory. Each
/// `memory index` run mints a fresh entity (kind + blob handle +
/// indexed_at); readers take the latest by `indexed_at` — indexes are
/// rebuild-and-replace, the history is just exhaust.
pub const KIND_SEARCH_INDEX: Id = id_hex!("1C4A927F170DE0C99BD9723C164E17F9");

/// Tag for compact NVFP4 visual memory impressions stored beside a Memory chunk.
///
/// The payload layout is bound into this kind and its anchored attribute: raw
/// `[codes || scales]` produced by `mary::models::inkling2_loop::visual_memory`
/// (`tokens * (hidden / 2)` packed E2M1 code bytes followed by
/// `tokens * (hidden / 16)` E4M3 per-16 scale bytes; `1,296` bytes/token at
/// Mini's `hidden = 2304`). Any change to the binary layout mints a new kind
/// rather than silently misreading old observations.
///
/// Minted with `trible genid` on 2026-12-14: `3C76B5DDA13272B0E9A58460C1CABB89`.
pub const KIND_VISUAL_IMPRESSION_NVFP4: Id = id_hex!("3C76B5DDA13272B0E9A58460C1CABB89");

/// Compact model-specific NVFP4 visual impressions annotating a Memory chunk
/// (`KIND_CHUNK_ID`) without mutating its identity core. Multiple model roots
/// and extraction variants may coexist in the same Memory collection.
///
/// Anchors minted with `trible genid` on 2026-12-14.
pub mod visual_impression {
    use super::*;
    attributes! {
        /// Exact Memory chunk (`KIND_CHUNK_ID`) this visual impression belongs to.
        "951AECCC6781AE4B656A249CFF662C77" as about_chunk: GenId;
        /// Model root identity whose visual embedding space produced this payload.
        "86F761B480AF857192BB298118380225" as model_root: GenId;
        /// Raw `[codes || scales]` NVFP4 payload bytes (`1,296 B/tok` for hidden=2304).
        "E54B7FB4D31DA6B60AAC93FDC7D69DE3" as nvfp4_payload: Handle<RawBytes>;
        /// Optional lossless source image blob handle from which this impression was extracted.
        "9E29A58622C61568E8696929DD690433" as source_image: Handle<RawBytes>;
        /// Versioned extraction recipe and codec label (e.g. `nvfp4-hybrid-allvis-v1` or `nvfp4-spatial-pool-v1`).
        "2504B43D07F272949E5C287DBFCFF5A5" as codec_version: Handle<UTF8String>;
        /// Provenance distinguishing an original live impression (`live`) from a later backfill (`backfill`).
        "1957934890D329CD8D38163691CFA12F" as origin: Handle<UTF8String>;
    }
}

pub mod search_index {
    use super::*;
    use triblespace_search::succinct::SuccinctBM25Blob;
    attributes! {
        /// Exact-TF BM25 artifact. Rotated with `SuccinctBM25Blob` on
        /// 2026-08-03; retired score blobs remain inert and `memory index`
        /// rebuilds under this attribute.
        "E8AE08F96BB552892BD106E45AAB5007" unsafe as index: Handle<SuccinctBM25Blob>;
        "FD8C086B68F20AD04B2C70B9CE3C2BCC" unsafe as indexed_at: NsTAIInterval;
    }
}

pub mod archive_import_schema {
    use super::*;
    attributes! {
        "87B587A3906056038FD767F4225274F9" unsafe as source_conversation_id: Handle<UTF8String>;
    }
}

/// Comb-practice cursor state (replay positions, consolidation edge).
///
/// Cursors are PERSONA-SCOPED bookkeeping for the remembering practice —
/// the memories themselves are never persona-scoped: every reader reads all
/// of them. One being, one memory; many sessions, many cursors. A chunk may
/// say which zooid wrote it (`archive::author`, an annotation outside its
/// identity), but that is authorship, not a scope: it filters nothing.
///
/// Cursor snapshots form an intrinsic `metadata::supersedes` DAG per
/// (stream, persona). Readers expose concurrent heads until a later snapshot
/// reconciles the live frontier; observation times remain additive exhaust.
pub mod comb {
    use super::*;

    /// Tag for cursor entities (kind-filtered out of all chunk/message views).
    #[allow(non_upper_case_globals)]
    pub const kind_comb_cursor: Id = id_hex!("9CB7D5FDC1255FCB3ADC73A5BDEE7337");

    attributes! {
        /// Which practice stream this cursor belongs to:
        /// "archive-replay", "memory-replay", or "consolidate-edge".
        "E095C3752346D4FC73841BC8A975368F" as cursor_stream: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Persona label owning this cursor (from $PERSONA; never defaulted).
        "E5BB54261818A75DB8DA622450EAC97E" as cursor_persona: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Position: the timestamp up to which this stream has been consumed
        /// (exclusive); for the consolidation edge, where the next chunk opens.
        "79F4E916807654A5A8DDFAE5F402D21D" unsafe as cursor_position: NsTAIInterval;
        /// Replay granularity as typed (e.g. "2h", "1d", "30d") — stored on
        /// memory-replay cursors so a bare `memory replay` knows its zoom.
        "AEF10362CC939FA43CBED29D84CCAC13" as cursor_grain: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Exact content identity at `cursor_position`. Streams with several
        /// items at one position use this anchor to resume after one item
        /// without skipping the rest. Minted 2026-08-28 with `trible genid`.
        "C87DAFECBAA04E7B217C17877EA74839" as cursor_anchor: GenId;
    }
}

pub mod ctx {
    use super::*;
    attributes! {
        "3292CF0B3B6077991D8ECE6E2973D4B6" unsafe as summary: Handle<UTF8String>;
        "502F7D33822A90366F0F0ADA0556177F" unsafe as start_at: NsTAIInterval;
        "DF84E872EB68FBFCA63D760F27FD8A6F" unsafe as end_at: NsTAIInterval;
        /// Contextualised cross-reference to another chunk, extracted from
        /// `[why this matters here](memory:<hex>)` at create. Annotation, not
        /// structure: no span effect, no tree role — hierarchy is temporal
        /// subsumption. Soft references use `(memory:<from>..<to>)` (an
        /// address resolved at read time; no fact minted).
        ///
        /// RENAMED from `child` (2026-06-12), same id on purpose: the old
        /// design minted these edges from the same inline-reference notation
        /// and additionally treated them as tree structure (cover splitting,
        /// children-union spans). The structural role is retired; legacy
        /// edges in any pile reinterpret as what they always semantically
        /// were — contextualised references.
        "9B83D68AECD6888AA9CE95E754494768" unsafe as reference: GenId;
        "CB97C36A32DEC70E0D1149E7C5D88588" unsafe as left: GenId;
        "087D07E3D9D94F0C4E96813C7BC5E74C" unsafe as right: GenId;
        "316834CC6B0EA6F073BF5362D67AC530" unsafe as about_exec_result: GenId;
        "A4E2B712CA28AB1EED76C34DE72AFA39" unsafe as about_archive_message: GenId;
        /// Retired branch-era Memory lineage marker. Kept solely so the
        /// migration crate can decode historical rows; the episodic journal
        /// neither emits nor interprets it.
        "0381735B64BFE71EA0341B95EA42C984" unsafe as supersedes: GenId;
        /// Historical theme label from the retired lens feature (2026-06-29
        /// to 2026-10-30); the value is the theme name. It sits in the
        /// identity core of the chunks that carry it, so it stays readable,
        /// but nothing writes it any more and it no longer keeps a memory out
        /// of the timeline. Themes are tags now: `metadata::tag` edges to a
        /// named tag entity, written by `memory create --tag` (JP,
        /// 2026-10-30: "tags are ok, but let's call them that and include
        /// them in the timeline"). `memory migrate-lens-tags` gives each
        /// lens chunk the tag of the same name.
        "B53D37A3BE552B0F47E279D69AB7ECD3" unsafe as lens: Handle<UTF8String>;
        /// The raw image bytes of a WORDLESS image memory chunk. A chunk with
        /// this attribute is a memory whose content is a picture, not prose —
        /// no `ctx::summary` is required. It shares the same time-coordinate
        /// (`start_at`/`end_at`) and the same shared-space `embeddings::embedding`
        /// (via nomic-VISION-768, co-embedded with nomic-text) as text memories,
        /// so `memory similar` ranks text and image memories together by meaning.
        "1490E76164F3B523E32EDB15D949BD1C" unsafe as image: Handle<RawBytes>;
    }
}
