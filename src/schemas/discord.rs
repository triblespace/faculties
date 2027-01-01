//! Discord schema: stable upstream anchors, immutable semantic observations,
//! attachment occurrences, and explicit ingestion coverage.
//!
//! Used by `discord.rs` (the faculty CLI). Message observations use the generic
//! `archive::*` schema for their common projection (author / content / reply_to
//! / kind_message); this module owns only Discord-specific identity and
//! context. Attachment occurrences link to canonical file records built with
//! the shared `faculties::files` model.
//!
//! ## Identity
//!
//! Discord snowflakes are globally unique upstream, but mutable Discord
//! resources must not become mutable entities in a union-only collection. A
//! message snowflake therefore derives a stable identity anchor carrying only
//! [`discord::message_id`]. Each semantic version is a separate intrinsic
//! observation linked to that anchor through [`discord::message`]. Volatile
//! REST response state is deliberately absent. Discord users follow the same
//! pattern: messages point to stable user anchors, while names are independent
//! profile observations.
//!
//! Coverage is an integer interval `(after_exclusive, through_inclusive]`, not
//! a scalar high-water mark. Baseline intervals make the intentionally bounded
//! first import explicit; ordinary intervals may advance a reader only when
//! they connect to that baseline cover.
//!
//! Something said in a voice channel is a message there too: its anchor is
//! the utterance itself ([`discord::kind_utterance`]: who spoke, in which
//! channel, from when), since no snowflake names it, and its observation
//! carries the transcript as content and the audio beside it
//! ([`discord::utterance_audio`]). A sentence finished while the speaker
//! went on is published before the utterance closes, as a record of its own
//! that links the utterance and is no message ([`discord::kind_heard_sentence`]).
//!
//! Somebody coming into or leaving that voice channel is a system notice
//! there: a message by them with no content, marked as a notice, whose
//! anchor says which it is ([`discord::kind_voice_joined`],
//! [`discord::kind_voice_left`]: who, in which channel, seen when).
//!
//! A request to speak in a voice channel ([`discord::kind_say_request`]) is
//! a record of the collection too: `discord say` publishes it and `discord
//! live` plays it, then records what became of it as an outcome linking the
//! request ([`discord::kind_say_played`], [`discord::kind_say_failed`]). The
//! words are an Archive content fact ([`discord::says`]), the shape Drive's
//! Archive gives what she produced.
//!
//! Who a channel is addressed to is a record of the collection as well
//! ([`discord::kind_channel_addressing`]): a channel of one window's own is
//! addressed to that window's persona, so orient wakes only it for what is
//! written there.
//!
//! Coverage says what is stored, not what was heard: `discord pull` brings a
//! channel's history in with the same observations `discord live`'s intake
//! stores. Where a channel's live intake begins is therefore a fact of its
//! own ([`discord::kind_intake`]), which is how a reader looking for news
//! tells what was sent while the channel was heard from its history.

use triblespace::macros::id_hex;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{GenId, Handle, NsTAIInterval, F64, U256BE};
use triblespace::prelude::*;

/// Stable extrinsic scope of the Discord observation collection.
///
/// Minted with `trible genid` on 2026-08-07:
/// `908A81B67AF50D568C3863E7D6708EEB`.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("908A81B67AF50D568C3863E7D6708EEB");

pub mod discord {
    use super::*;

    attributes! {
        /// Exact encrypted Secrets version used by an authentication revision.
        /// Minted with `trible genid` on 2026-10-10.
        "79C7FA989CF7A5419C3CEA7153101203" as pub auth_secret_version: GenId;
        /// Link from a channel entity to its parent guild.
        "E3022EC14FD000BB8556CD32C2C68E59" unsafe as pub guild: GenId;
        /// Link from a message entity to its channel.
        "B8EA57CD650A678ACA5D1479BF195C4C" unsafe as pub channel: GenId;
        /// Link from an immutable message observation to the stable identity
        /// anchor derived from the upstream Discord message snowflake.
        ///
        /// Minted with `trible genid` on 2026-08-07:
        /// `4B9C024EDD627A4E8786E01B196FDF16`.
        "4B9C024EDD627A4E8786E01B196FDF16" as pub message: GenId;
        /// Link from an immutable Discord profile observation to its stable
        /// Discord user anchor.
        ///
        /// Minted with `trible genid` on 2026-08-08:
        /// `CE2A12E5A260253138C86DD2D15654C7`.
        "CE2A12E5A260253138C86DD2D15654C7" as pub user: GenId;
        /// External Discord snowflake for a guild (server). Stored
        /// as a string — Discord ids are u64 but the REST API
        /// ships them as strings to survive JavaScript clients.
        "9E8EC81F5C14805CCFD4930A4B877138" unsafe as pub guild_id: Handle<UTF8String>;
        /// External Discord snowflake for a channel.
        "7C943A11E09C922989CAFE22B92E9A51" unsafe as pub channel_id: Handle<UTF8String>;
        /// External Discord snowflake for a message.
        "758C42164B566C2AFECBCD7129163A34" unsafe as pub message_id: Handle<UTF8String>;
        /// External Discord snowflake for a user.
        "2A74F35C6720A0C60BF43D30DF272F85" unsafe as pub user_id: Handle<UTF8String>;
        /// Full Discord JSON body of a message. Stored raw so
        /// future code can derive additional fields without
        /// re-fetching.
        #[allow(dead_code)]
        "5B9DCF6170CD775FC5DA22C8DB96599D" unsafe as pub message_raw: Handle<UTF8String>;
        /// Bot token (passed to the REST API as `Authorization:
        /// Bot <token>`). One token per bot identity; a caller
        /// who operates multiple bots would tag the token entity
        /// with a different `kind` or a user-scoped id.
        #[allow(dead_code)]
        "E20FEC3E1714D5EDC556936AE1C0F463" unsafe as pub bot_token: Handle<UTF8String>;
        /// Per-channel pagination cursor — the snowflake of the
        /// newest message we ingested. Next sync fetches
        /// `?after=<cursor>`. Stored as a UTF8String handle for
        /// consistency with the other snowflake attributes.
        #[allow(dead_code)]
        "3C510E125ACE09DC9B297D533C0F13B7" unsafe as pub cursor_last_message_id: Handle<UTF8String>;
        /// Exclusive lower endpoint of one fully persisted numeric coverage
        /// interval.
        ///
        /// Minted with `trible genid` on 2026-08-08:
        /// `A37BBC85528AF14B6C20280886B7A537`.
        "A37BBC85528AF14B6C20280886B7A537" as pub receipt_after_exclusive: U256BE;
        /// Inclusive upper endpoint of one fully persisted numeric coverage
        /// interval.
        ///
        /// Minted with `trible genid` on 2026-08-07:
        /// `8B9F2C90AB42911696E17F49974CD28B`.
        "8B9F2C90AB42911696E17F49974CD28B" as pub receipt_through_inclusive: U256BE;
        /// The moment from which a channel's live intake hears it: what is
        /// sent in the channel at or after it was heard, whoever stored it,
        /// and what was sent before it is the channel's history. Discord's
        /// millisecond, as a point interval like a message's
        /// `metadata::created_at`.
        ///
        /// Minted with `trible genid` on 2026-09-26:
        /// `066E9645CB6045F63AA0E9BFBC064337`.
        "066E9645CB6045F63AA0E9BFBC064337" as pub heard_from: NsTAIInterval;
        /// The audio of a spoken utterance's observation ([`kind_utterance`]):
        /// what was said, as a 16 kHz mono 16-bit PCM WAV, beside the
        /// transcript in `archive::content`.
        ///
        /// Minted with `trible genid` on 2026-10-05:
        /// `C86AF50A0542619BE20A22EFFBE15033`.
        "C86AF50A0542619BE20A22EFFBE15033" as pub utterance_audio: Handle<RawBytes>;
        /// What a say request ([`kind_say_request`]) asks to be spoken: an
        /// Archive content fact (`blockdag::text_fact`, modality text,
        /// direction out), the same intrinsic entity Drive's Archive records
        /// for words she produced.
        ///
        /// Minted with `trible genid` on 2026-10-24:
        /// `13B8EC507BDA0B108B5291F26EBA0392`.
        "13B8EC507BDA0B108B5291F26EBA0392" as pub says: GenId;
        /// The say request an outcome ([`kind_say_started`],
        /// [`kind_say_played`], [`kind_say_failed`]) is about.
        ///
        /// Minted with `trible genid` on 2026-10-24:
        /// `B1ED1FE296DEDF5BB3948F8C6C75D773`.
        "B1ED1FE296DEDF5BB3948F8C6C75D773" as pub say_request: GenId;
        /// A say request's delivery direction for the voice, separate from
        /// the words (`discord say --direction`).
        ///
        /// Minted with `trible genid` on 2026-10-24:
        /// `2E6C038613864107EDD39ECB29AA320C`.
        "2E6C038613864107EDD39ECB29AA320C" as pub speech_direction: Handle<UTF8String>;
        /// A say request's guidance strength for the voice
        /// (`discord say --cfg-scale`).
        ///
        /// Minted with `trible genid` on 2026-10-24:
        /// `C6F9E2CBF8D18BD5D9B8B5653CEBD3FB`.
        "C6F9E2CBF8D18BD5D9B8B5653CEBD3FB" as pub speech_cfg_scale: F64;
        /// Where a say request ([`kind_say_request`]) is heard when it is
        /// not a Discord voice channel: a room, by the name the owner's room
        /// speaker is configured with (e.g. `living-room`), spoken through
        /// that room's body. A request names exactly one of [`channel`] and
        /// `say_place`, and it is part of the request's identity, so the same
        /// words asked for two places at one moment are two requests. It names
        /// the room, deliberately not a body: the owner's configuration says
        /// which body serves the room when the request plays, so a replaced
        /// robot speaks what was asked of the room (a request older than
        /// `SAY_STALE` when its turn comes is failed, not played). A room is a
        /// shared address in its workspace: one room speaker per (workspace,
        /// room), so different audiences need distinct names.
        ///
        /// Minted with `trible genid` on 2027-01-01:
        /// `AD61AAC3462F18118593EAE9C5C9F908`.
        "AD61AAC3462F18118593EAE9C5C9F908" as pub say_place: Handle<UTF8String>;
        /// Somebody a channel is addressed to, on a channel addressing
        /// ([`kind_channel_addressing`]): a person's Relations anchor, the
        /// same id a Message-faculty message names as its recipient.
        ///
        /// Minted with `trible genid` on 2026-10-24:
        /// `4C071CB746F5D24E479CDC7783E41CDC`.
        "4C071CB746F5D24E479CDC7783E41CDC" as pub addressee: GenId;
        /// When an exclusive voice notification period
        /// ([`kind_exclusive_voice_request`]) stands: from the moment it was
        /// requested to the end it was requested for. The end is required; an
        /// end record ([`kind_exclusive_voice_end`]) can only bring it
        /// forward, never past the end record's own writing.
        ///
        /// Minted with `trible genid` on 2026-12-05:
        /// `5090DF31C0026009ACF7190692893FFB`.
        "5090DF31C0026009ACF7190692893FFB" as pub exclusive_during: NsTAIInterval;
        /// An exclusive voice notification period
        /// ([`kind_exclusive_voice_request`]): the one an end record ends, or
        /// one of those an exclusive message or sentence was published in.
        ///
        /// Minted with `trible genid` on 2026-12-05:
        /// `44E5B14CE389E921A4510B12047A3EF4`.
        "44E5B14CE389E921A4510B12047A3EF4" as pub exclusive_period: GenId;
        /// When an end record ([`kind_exclusive_voice_end`]) says its periods
        /// end, as a point interval. A reader takes it as no earlier than the
        /// end record's own `metadata::created_at`, so an end can never reach
        /// back over lines already published in the period.
        ///
        /// Minted with `trible genid` on 2026-12-05:
        /// `14A0AFF59DC2A5D34FA815F450FE7A55`.
        "14A0AFF59DC2A5D34FA815F450FE7A55" as pub ended_at: NsTAIInterval;
        /// The `discord live` that published a voice line, or applied an
        /// exclusive voice period ([`kind_exclusive_voice_applied`]): an id
        /// derived from the pile signing key it writes with, so the one
        /// publisher a deployment runs per guild keeps it across restarts
        /// and any other writer has another. A reader presents an exclusive
        /// line only when its publisher is the one that applied each of its
        /// periods.
        ///
        /// Minted with `trible genid` on 2026-12-05:
        /// `6BB13C6D2A67FF13AFD9193FA1B59428`.
        "6BB13C6D2A67FF13AFD9193FA1B59428" as pub publisher: GenId;
        /// Relations person anchor identified by voice speaker attribution on a
        /// heard utterance or sentence. Absent when attribution abstained as
        /// unknown ([`kind_speaker_unknown`]) or did not run.
        ///
        /// Minted with `trible genid` on 2026-12-25:
        /// `95AC6EFBC348A186CDDEB900D7A45D13`.
        "95AC6EFBC348A186CDDEB900D7A45D13" as pub speaker_person: GenId;
        /// Display label of the attributed speaker at observation time, so
        /// readers without Relations mounted still show who spoke. Absent when
        /// attribution abstained as unknown.
        ///
        /// Minted with `trible genid` on 2026-12-25:
        /// `4D22AAAFA2A474EC8B8A7D26B6FDA6C7`.
        "4D22AAAFA2A474EC8B8A7D26B6FDA6C7" as pub speaker_label: Handle<UTF8String>;
        /// Finite open-set speaker attribution score (e.g. `VP03` `top15_cos`).
        ///
        /// Minted with `trible genid` on 2026-12-25:
        /// `92F70E315B1E00AF89A98464781DC325`.
        "92F70E315B1E00AF89A98464781DC325" as pub speaker_score: F64;
        /// Finite margin above the runner-up speaker when two or more speakers
        /// were enrolled in the speaker bank.
        ///
        /// Minted with `trible genid` on 2026-12-25:
        /// `1DD3A94127D1E2AA168493AFA7CF6482`.
        "1DD3A94127D1E2AA168493AFA7CF6482" as pub speaker_margin: F64;
        /// Explicit abstention reason when speaker attribution ran and
        /// abstained as unknown (`"empty_bank"`, `"below_threshold"`,
        /// `"ambiguous_margin"`, `"conflicting"`).
        ///
        /// Minted with `trible genid` on 2026-12-25:
        /// `4A0748B52C69D97FAD027ECBD252B002`.
        "4A0748B52C69D97FAD027ECBD252B002" as pub speaker_unknown_reason: Handle<UTF8String>;
    }

    /// Root id for describing the Discord protocol in metadata.
    #[allow(non_upper_case_globals)]
    #[allow(dead_code)]
    pub const discord_metadata: Id = id_hex!("2D7920FB46B6821912F51371BF1FB4FE");

    /// An immutable bot authentication revision. Successors explicitly name
    /// the revisions they observed through `metadata::supersedes`.
    /// Minted with `trible genid` on 2026-10-10.
    #[allow(non_upper_case_globals)]
    pub const kind_auth: Id = id_hex!("E5B4A5CD56EB07D6E02661D2C0D4D761");

    /// Tag for Discord guild (server) entities.
    #[allow(non_upper_case_globals)]
    pub const kind_guild: Id = id_hex!("6D2F005AEAE95696708C50DDE1E09BED");
    /// Tag for Discord channel entities.
    #[allow(non_upper_case_globals)]
    pub const kind_channel: Id = id_hex!("7812454E8EFBB87245AE770B48EFC611");
    /// Tag for stable Discord user anchors.
    ///
    /// Minted with `trible genid` on 2026-08-08:
    /// `3548F7AC7E229BCFAD1347FEC256C25C`.
    #[allow(non_upper_case_globals)]
    pub const kind_user: Id = id_hex!("3548F7AC7E229BCFAD1347FEC256C25C");
    /// Tag for immutable observed Discord user profiles.
    ///
    /// Minted with `trible genid` on 2026-08-08:
    /// `B1751751B2DDFDF166D4EF0DA8D53D13`.
    #[allow(non_upper_case_globals)]
    pub const kind_user_profile: Id = id_hex!("B1751751B2DDFDF166D4EF0DA8D53D13");
    /// Tag for a fully successful forward-ingestion interval.
    ///
    /// Minted with `trible genid` on 2026-08-07:
    /// `EB592647E59EBBF07E7221DDC746A2B6`.
    #[allow(non_upper_case_globals)]
    pub const kind_ingestion_receipt: Id = id_hex!("EB592647E59EBBF07E7221DDC746A2B6");
    /// Tag for the explicit bounded-history baseline established by a first
    /// import. Older snowflakes are intentionally outside its claim.
    ///
    /// Minted with `trible genid` on 2026-08-08:
    /// `D5CE5556F159FE3F34A67A87DB105281`.
    #[allow(non_upper_case_globals)]
    pub const kind_ingestion_baseline: Id = id_hex!("D5CE5556F159FE3F34A67A87DB105281");
    /// Tag for the Discord user a bot token of this pile authenticates as,
    /// linked through [`user`]. What that user writes is the pile's own, so a
    /// reader looking for news from others passes over it.
    ///
    /// Minted with `trible genid` on 2026-09-26:
    /// `F131FEA2CAF2573F40AEC8F4C68D85DA`.
    #[allow(non_upper_case_globals)]
    pub const kind_bot_account: Id = id_hex!("F131FEA2CAF2573F40AEC8F4C68D85DA");
    /// Tag for a Discord message that is a system notice rather than
    /// something somebody wrote (a pin, a member joining, a boost, a thread
    /// starting), linked through [`message`] to its anchor. Discord gives
    /// such messages an author, so this is how a reader looking for people
    /// writing passes over them.
    ///
    /// Minted with `trible genid` on 2026-09-26:
    /// `B0D2317A9B8F77AFB906CC35EB5AB516`.
    #[allow(non_upper_case_globals)]
    pub const kind_system_notice: Id = id_hex!("B0D2317A9B8F77AFB906CC35EB5AB516");
    /// Tag for where a channel's live intake begins, linked through
    /// [`channel`] and dated by [`heard_from`]. `discord live` records it
    /// with what it stores in the channel, and on its own when a backfill
    /// stores nothing; a DM channel whose beginning moves earlier has one
    /// for each, and the earliest is where it begins. A message sent before
    /// every one of them, or in a channel without one, is history, however
    /// it came in.
    ///
    /// Minted with `trible genid` on 2026-09-26:
    /// `C6AF15CBF07E7E6537752837DE056917`.
    #[allow(non_upper_case_globals)]
    pub const kind_intake: Id = id_hex!("C6AF15CBF07E7E6537752837DE056917");
    /// Tag for the stable anchor of something said in a voice channel: who
    /// ([`user`]) spoke in which [`channel`], from when
    /// (`metadata::created_at`). It is a message anchor like one a snowflake
    /// derives, linked from its observations through [`message`], but no
    /// Discord message id names it, so it carries no [`message_id`].
    ///
    /// Minted with `trible genid` on 2026-10-05:
    /// `3D20B9F91AE85C3778B71123578F1599`.
    #[allow(non_upper_case_globals)]
    pub const kind_utterance: Id = id_hex!("3D20B9F91AE85C3778B71123578F1599");
    /// Tag for a sentence somebody finished in a voice channel while they
    /// went on speaking: the hearing's transcript had moved past its end,
    /// so it is published before the utterance it belongs to closes. It
    /// links that utterance's anchor through [`message`] and carries the
    /// sentence as `archive::content`, its speaker as `archive::author`, its
    /// [`channel`], and as `metadata::created_at` when the hearing had heard
    /// it (the end of the audio whose transcript showed it finished; not
    /// when the sentence itself ended, which the transcriber does not say).
    /// It is not a message: no audio, no `archive::kind_message`, so a
    /// reader of messages never sees it. The utterance, once stored, holds
    /// the whole transcript and audio, this sentence included; a reader
    /// looking for news takes the sentence for news only until then.
    ///
    /// Minted with `trible genid` on 2026-10-10:
    /// `1990A670956927EEC6C9C45D53B96B47`.
    #[allow(non_upper_case_globals)]
    pub const kind_heard_sentence: Id = id_hex!("1990A670956927EEC6C9C45D53B96B47");
    /// Tag for the stable anchor of somebody coming into a voice channel:
    /// who ([`user`]) came into which [`channel`], seen when
    /// (`metadata::created_at`). Like an utterance's, it is a message anchor
    /// no Discord message id names. Its observation is a message by that
    /// user with no content, marked a system notice ([`kind_system_notice`]),
    /// so a reader that does not know this tag passes it over as it passes
    /// over a member joining the server, and one that does presents it as
    /// the event it is, never as something the member said or wrote.
    ///
    /// Minted with `trible genid` on 2026-10-06:
    /// `F4134A58DF84885EF016676BE95925B5`.
    #[allow(non_upper_case_globals)]
    pub const kind_voice_joined: Id = id_hex!("F4134A58DF84885EF016676BE95925B5");
    /// Tag for the stable anchor of somebody leaving a voice channel, as
    /// [`kind_voice_joined`] is for coming into one.
    ///
    /// Minted with `trible genid` on 2026-10-06:
    /// `9C753182D87C69EBC51E7265358D98C3`.
    #[allow(non_upper_case_globals)]
    pub const kind_voice_left: Id = id_hex!("9C753182D87C69EBC51E7265358D98C3");
    /// Tag for a request that `discord live` speak something in a voice
    /// channel: what ([`says`]), where ([`channel`], and [`guild`] when the
    /// asker named it), when it was asked (`metadata::created_at`) and, when
    /// known, who asked (`archive::author_name`, the requesting persona's
    /// label). Delivery options ride along ([`speech_direction`],
    /// [`speech_cfg_scale`], [`kind_say_clear_direction`]). The request is
    /// never changed: what became of it is an outcome linking it through
    /// [`say_request`].
    ///
    /// Minted with `trible genid` on 2026-10-24:
    /// `AA96CD41CF099800EF790AAA1039CCCD`.
    #[allow(non_upper_case_globals)]
    pub const kind_say_request: Id = id_hex!("AA96CD41CF099800EF790AAA1039CCCD");
    /// A second tag on a say request that clears the voice's startup
    /// delivery direction for it (`discord say --clear-direction`).
    ///
    /// Minted with `trible genid` on 2026-10-24:
    /// `1B0A932B02B2B71B81DD8DA11C85EFAB`.
    #[allow(non_upper_case_globals)]
    pub const kind_say_clear_direction: Id = id_hex!("1B0A932B02B2B71B81DD8DA11C85EFAB");
    /// Tag for the outcome that a speaker took a say request and began to
    /// play it ([`say_request`], at `metadata::created_at`). Not an outcome
    /// that settles it: a request a process began and never settled (it
    /// crashed between playing and recording) is failed by the next process
    /// rather than played again, since it may have been heard.
    ///
    /// Minted with `trible genid` on 2026-10-24:
    /// `E184708A64E9725BCCB982119081955C`.
    #[allow(non_upper_case_globals)]
    pub const kind_say_started: Id = id_hex!("E184708A64E9725BCCB982119081955C");
    /// Tag for the outcome that a say request's audio played to its end in
    /// the voice channel ([`say_request`], at `metadata::created_at`): the
    /// playback track completed. It is not evidence that anyone heard it.
    ///
    /// Minted with `trible genid` on 2026-10-24:
    /// `C0F27E56706BEFDD6F9A521BFE6C8798`.
    #[allow(non_upper_case_globals)]
    pub const kind_say_played: Id = id_hex!("C0F27E56706BEFDD6F9A521BFE6C8798");
    /// Tag for the outcome that a say request will not be played
    /// ([`say_request`], at `metadata::created_at`, why in
    /// `metadata::description`): it could not be synthesized or played, it
    /// was already stale when the speaker started, or a previous speaker
    /// began it and never settled it.
    ///
    /// Minted with `trible genid` on 2026-10-24:
    /// `823A05C14355BC75564304B6E38CBD20`.
    #[allow(non_upper_case_globals)]
    pub const kind_say_failed: Id = id_hex!("823A05C14355BC75564304B6E38CBD20");
    /// Tag for who a channel is addressed to: the [`channel`] and every
    /// [`addressee`] of it, the whole set (a channel addressed to two people
    /// is one addressing naming both). What is written in the channel is
    /// for them: orient wakes only them for it, where a channel nobody is
    /// addressed to wakes everybody. An addressing names the earlier ones
    /// of its channel it replaces through `metadata::supersedes`, and the
    /// channel is addressed to the addressees of those nothing replaces; one
    /// with no addressee says the channel is addressed to nobody in
    /// particular again (`discord channels address`).
    ///
    /// Minted with `trible genid` on 2026-10-24:
    /// `831CE57DCF294A151D5817E337C1448D`.
    #[allow(non_upper_case_globals)]
    pub const kind_channel_addressing: Id = id_hex!("831CE57DCF294A151D5817E337C1448D");
    /// Tag for a request for exclusive voice notifications: voice in the
    /// [`channel`] is normally shared, notifying every reader, and this asks
    /// that for [`exclusive_during`] (from the request,
    /// `metadata::created_at`, to a required end) it notify only the
    /// requester, its one [`addressee`]. It is pending until a `discord live`
    /// applies it ([`kind_exclusive_voice_applied`]); from then until its
    /// end, that publisher publishes what is said, finished or seen in the
    /// channel with its recipients bound onto it, as a [`kind_exclusive_message`] or
    /// [`kind_exclusive_sentence`] naming the [`exclusive_period`] and its
    /// recipients: orient then notifies them only. A line keeps the
    /// recipients it was published with; a period that has ended changes
    /// nothing already published, and what is published after it is shared
    /// again. It routes notifications only: Discord membership, `discord
    /// read` and the pile are the same for every reader.
    ///
    /// Minted with `trible genid` on 2026-12-05:
    /// `4A5BEB63CC8581CB435476A78C78FA40`.
    #[allow(non_upper_case_globals)]
    pub const kind_exclusive_voice_request: Id = id_hex!("4A5BEB63CC8581CB435476A78C78FA40");
    /// Tag for the end of exclusive voice notification periods: each
    /// [`exclusive_period`] it names ends at its [`ended_at`], taken as no
    /// earlier than the end record's own `metadata::created_at`. Several end
    /// records of one period can stand; the earliest end wins. An end only
    /// shortens a period, and only for lines published after it reaches
    /// `discord live`.
    ///
    /// Minted with `trible genid` on 2026-12-05:
    /// `1076B8962B73439176303DB93027DB73`.
    #[allow(non_upper_case_globals)]
    pub const kind_exclusive_voice_end: Id = id_hex!("1076B8962B73439176303DB93027DB73");
    /// Tag for a publisher's acknowledgement of an exclusive voice period:
    /// the `discord live` [`publisher`] (whose bot is [`user`]) applied the
    /// [`exclusive_period`] at `metadata::created_at`, the first time it read
    /// the request once its hearing was ready. A request is pending until a period has one; only from
    /// then on does a publisher publish lines for its recipients, and only
    /// one applied period stands in a channel at a time (a later request
    /// stays pending until it ends).
    ///
    /// Minted with `trible genid` on 2026-12-05:
    /// `1EEF80E10193DE5ECE17EB28393909D9`.
    #[allow(non_upper_case_globals)]
    pub const kind_exclusive_voice_applied: Id = id_hex!("1EEF80E10193DE5ECE17EB28393909D9");
    /// Tag for a message observation published in an exclusive voice
    /// notification period: the same facts as an `archive::kind_message`
    /// observation (an utterance, or a presence notice), plus the
    /// [`exclusive_period`]s and the [`addressee`]s it notifies. It
    /// deliberately does not carry `archive::kind_message`, so a reader built
    /// before exclusive periods never takes it for an ordinary message and
    /// never presents it; a reader that knows them presents it to its
    /// addressees only, and to nobody when it names none. A publisher that
    /// cannot determine a line's audience (its read was incomplete, or the
    /// utterance began before the period was applied) publishes it that
    /// way, naming nobody: withheld, never shared.
    ///
    /// Minted with `trible genid` on 2026-12-05:
    /// `538EECC27851E0931D600D098727D17B`.
    #[allow(non_upper_case_globals)]
    pub const kind_exclusive_message: Id = id_hex!("538EECC27851E0931D600D098727D17B");
    /// Tag for a sentence finished while its speaker went on, published in an
    /// exclusive voice notification period: a [`kind_heard_sentence`]
    /// record's facts plus the [`exclusive_period`]s and the [`addressee`]s
    /// it notifies, and not tagged [`kind_heard_sentence`], for the reason
    /// [`kind_exclusive_message`] is not tagged `archive::kind_message`.
    ///
    /// Minted with `trible genid` on 2026-12-05:
    /// `1F7E8A0EB73E1AA57A74A5270116BF1C`.
    #[allow(non_upper_case_globals)]
    pub const kind_exclusive_sentence: Id = id_hex!("1F7E8A0EB73E1AA57A74A5270116BF1C");
    /// Tag marking a voice observation whose speaker attribution ran and
    /// explicitly abstained as unknown (never conflating an unknown or
    /// ambiguous voice with an enrolled person).
    ///
    /// Minted with `trible genid` on 2026-12-25:
    /// `38690A053B5BC966F420803083B2C787`.
    #[allow(non_upper_case_globals)]
    pub const kind_speaker_unknown: Id = id_hex!("38690A053B5BC966F420803083B2C787");
}
