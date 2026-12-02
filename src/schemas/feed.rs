//! Feed schema: outside feeds observed into their own collection.
//!
//! `feed` is a generic feed faculty (goal ce9fc4aa; JP 2026-11-19 asked for
//! one that is "universal for arbitrary feeds"). A source is an extrinsic
//! entity ([`SOURCE_HACKER_NEWS`] is the first); each source's adapter maps
//! what it fetches into the same shapes:
//!
//! - an item ANCHOR, intrinsic over `{feed::source, feed::number}` for a
//!   numbered source (HN), else `{feed::source, feed::external_id}`, only:
//!   knowable at birth and the same for every witness, so two hosts fetching
//!   item 1 of Hacker News name one entity;
//! - item VERSIONS ([`KIND_VERSION`]), intrinsic over what the source says the
//!   item is (type, author, time, text, title, url, parent, dead/deleted) and
//!   the mapping law that read it ([`feed::mapping`]), linked to their anchor
//!   by [`feed::item`]. A refetch of an unchanged item yields the same
//!   version; an edit yields a second one beside it, never a replacement;
//! - SIGHTINGS ([`KIND_SIGHTING`]), one per fetch: when it was fetched, which
//!   version it saw, the volatile counters (score, descendants), and, when
//!   kept, the source's raw payload as a blob ([`feed::raw_json`]). Volatile
//!   state never enters a version's core;
//! - COVERAGE receipts ([`KIND_COVERAGE`]): an integer interval
//!   `(after_exclusive, through_inclusive]` of a numbered source's ids, every
//!   one of which was answered (an item, or the source's explicit "no such
//!   item"). A request that failed is never inside a receipt, so within a
//!   receipt an id with no anchor is a null, and outside every receipt it is
//!   unanswered (failed or never asked);
//! - CUTOFFS ([`KIND_CUTOFF`]): a numbered source's highest id, as observed at
//!   a moment, which a backfill takes as its end.
//!
//! Users are anchors too, `{feed::source, feed::user_handle}`, linked from a
//! version by `archive::author`; text a person reads is `archive::content`
//! and the source's own creation time is `metadata::created_at`, the canonical
//! attributes the other intake faculties use.

use triblespace::macros::id_hex;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{GenId, Handle, NsTAIInterval, U256BE};
use triblespace::prelude::*;

/// Stable extrinsic scope (workspace role) of the Feed collection.
///
/// Minted with `trible genid` on 2026-12-02:
/// `9F7458A202BA15CBF6130E28430F5431`.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("9F7458A202BA15CBF6130E28430F5431");

/// The Hacker News source (https://news.ycombinator.com, read through its
/// official Firebase API). Minted with `trible genid` on 2026-12-02.
pub const SOURCE_HACKER_NEWS: Id = id_hex!("B0CA54F9832E09C1426C075D5377FE13");

/// The Rust mapping law that reads one Hacker News API item into a version:
/// `hn-item-v1`. A changed mapping gets a new id, so versions it produces
/// stand beside those of the old one instead of silently forking.
/// Minted with `trible genid` on 2026-12-02.
pub const MAPPING_HN_ITEM_V1: Id = id_hex!("94E0CE7BC5DCCF5B8192D3EA1CC9C343");

/// The plain-text law of `hn-item-v1`, published with the mapping entity.
pub const MAPPING_HN_ITEM_V1_NAME: &str = "hn-item-v1";
pub const MAPPING_HN_ITEM_V1_LAW: &str = "Native Rust mapping (faculties src/feed/hn.rs) from one \
Hacker News API item JSON object to a feed version. type -> feed::item_type (the source's word); \
by -> archive::author (a user anchor {source, user_handle}); time (unix seconds) -> \
metadata::created_at (a point interval); title -> feed::title; url -> feed::url; text (HN's HTML) \
-> archive::content as plain text (p -> blank line, br -> newline, pre/code kept verbatim, links \
-> their href, other tags dropped, HTML entities decoded); parent and a pollopt's poll -> \
feed::parent (the parent item's anchor); a poll's parts -> feed::part; deleted / dead -> the \
version tags KIND_DELETED / KIND_DEAD. kids are not stored: a child records its parent. score and \
descendants are volatile and go to the sighting, never the version; a negative one (HN answers \
descendants -1 on some items) is no count. The raw JSON, when kept, is \
on the sighting as feed::raw_json.";

/// Version kind tag. Minted with `trible genid` on 2026-12-02.
pub const KIND_VERSION: Id = id_hex!("28C2734EAAF24FA328D5F0755A2013B3");
/// Sighting kind tag. Minted with `trible genid` on 2026-12-02.
pub const KIND_SIGHTING: Id = id_hex!("869E0767C97AF9DBAE1593EC86272C3D");
/// Coverage receipt kind tag. Minted with `trible genid` on 2026-12-02.
pub const KIND_COVERAGE: Id = id_hex!("8D6EEFB5FA114458F83D674D2DB3B484");
/// Cutoff kind tag. Minted with `trible genid` on 2026-12-02.
pub const KIND_CUTOFF: Id = id_hex!("51E9803DE74EAF73A3EA45222BB4DCD2");
/// The source marked the item deleted. Minted with `trible genid` on 2026-12-02.
pub const KIND_DELETED: Id = id_hex!("3E3230369C1240D79E355B838B359592");
/// The source marked the item dead. Minted with `trible genid` on 2026-12-02.
pub const KIND_DEAD: Id = id_hex!("D045D64871AFF550AF7877ECAAEEC25D");

pub mod feed {
    use super::*;

    attributes! {
        /// Anchor -> its source entity. Minted with `trible genid` on 2026-12-02.
        "E9BDE6FA6DF0023C247688E464A503BC" as pub source: GenId;
        /// The source's own id for an item, as text, for sources whose ids
        /// are not canonical decimals (numbered sources use `number`). Minted with `trible genid` on 2026-12-02.
        "A958D74C402711EA5DED6B7B65FFA4A8" as pub external_id: Handle<UTF8String>;
        /// An item's id as a number, for numbered sources (HN): the anchor's
        /// core in place of `external_id` (an inline value, no blob), and
        /// what coverage reads join on. Minted with
        /// `trible genid` on 2026-12-02.
        "1454E779D5C2AB122B5ADBFD89130EDD" as pub number: U256BE;
        /// The source's own handle for a user. Minted with `trible genid` on 2026-12-02.
        "87BD78F99265D9C64B9B53F831F1372A" as pub user_handle: Handle<UTF8String>;
        /// Version -> the item anchor it is a version of. Minted with `trible genid` on 2026-12-02.
        "121026CD4C3813D081AC71E74034FF68" as pub item: GenId;
        /// Version -> the anchor of the item it replies to or belongs to.
        /// Minted with `trible genid` on 2026-12-02.
        "67AD95BB66177737277FA97E5D6E1D80" as pub parent: GenId;
        /// Version of a poll -> the anchor of one of its options.
        /// Minted with `trible genid` on 2026-12-02.
        "E8CAB33470F888D17DE029212AF61EC2" as pub part: GenId;
        /// The source's word for what an item is ("story", "comment", ...).
        /// Minted with `trible genid` on 2026-12-02.
        "9DBA9CC5249F3A9A5813955FF483BF56" as pub item_type: Handle<UTF8String>;
        /// An item's title. Minted with `trible genid` on 2026-12-02.
        "B8B00DDF2E3F293288C5C828BFFE6075" as pub title: Handle<UTF8String>;
        /// The URL an item links to. Minted with `trible genid` on 2026-12-02.
        "982C9778FA1B1B5494F8317F217210D8" as pub url: Handle<UTF8String>;
        /// Version -> the mapping law that produced it. Minted with `trible genid` on 2026-12-02.
        "549BC4F50CF4A5AFEAD382C23F8C8B1D" as pub mapping: GenId;
        /// Sighting -> the version it saw. Minted with `trible genid` on 2026-12-02.
        "35420E1E85233D599F5822A2E1FEA805" as pub version: GenId;
        /// When a sighting, receipt or cutoff was observed (a point
        /// interval). Minted with `trible genid` on 2026-12-02.
        "000AB0D1BFE86734C2C5AC37B3634419" as pub observed_at: NsTAIInterval;
        /// The source's raw payload a sighting fetched. Minted with `trible genid` on 2026-12-02.
        "693442B68736B5756E9E31169F36B94D" as pub raw_json: Handle<RawBytes>;
        /// An item's score at a sighting. Minted with `trible genid` on 2026-12-02.
        "05893D1D307637E6ED858EE8090DAFFC" as pub score: U256BE;
        /// An item's descendant count at a sighting. Minted with `trible genid` on 2026-12-02.
        "80040B582E8C317293301B045972672D" as pub descendants: U256BE;
        /// Receipt or cutoff -> its source. Minted with `trible genid` on 2026-12-02.
        "EA03DE9FEB622552E00413C89AA685FF" as pub covers: GenId;
        /// Exclusive lower end of a coverage interval. Minted with `trible genid` on 2026-12-02.
        "99D9BD64362D921F7E68655D4A07B01F" as pub after_exclusive: U256BE;
        /// Inclusive upper end of a coverage interval. Minted with `trible genid` on 2026-12-02.
        "65922BD7B9918FC6A695981DE35AB35E" as pub through_inclusive: U256BE;
        /// A cutoff's highest id. Minted with `trible genid` on 2026-12-02.
        "D96BAEB5C6BB0EF35147826928C5835A" as pub max_id: U256BE;
    }
}
