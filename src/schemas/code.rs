//! Collection-native source-code catalogue ontology.
//!
//! An ITEM is a declaration identified by its normalized token stream and
//! nothing else, so byte-identical code in two files is ONE item with two
//! PLACEMENTs. A UNIT is one `(repo, path, content)` triple. A SCAN is one
//! observation of one repo at one commit.
//!
//! Everything a judgement produced — kind, name, doc, signature, visibility,
//! mentions — ANNOTATES a core that only the bytes and the grammar determined,
//! so a better extractor re-annotates the same entities instead of re-minting
//! the world, and the two generations union cleanly under `cat`.
//!
//! Duplication is therefore exhaust rather than a feature: a clone is an item
//! with two placements, found by a self-join, with no hash attribute and no
//! hashing pass. Re-ingesting an unchanged tree is a no-op, and two machines
//! scanning the same commit produce the same entities, because nothing
//! machine-local (absolute path, wall clock, iteration order) reaches a core.

use triblespace::macros::id_hex;
use triblespace::prelude::*;

/// A text attribute's value: the content handle of a UTF-8 blob.
pub type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;

/// Stable extrinsic scope of the authored Code collection.
///
/// Minted with `trible genid` on 2026-09-17:
/// `EB416080F8F2C34CA05598C4FCBA3535`.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("EB416080F8F2C34CA05598C4FCBA3535");

/// One `(repo, path, content)` triple: a file as it stood at some revision.
///
/// Minted with `trible genid` on 2026-09-17.
pub const KIND_UNIT: Id = id_hex!("A52225D11B70645750139A3776DD3230");

/// One declaration, identified by its normalized token stream alone.
///
/// Minted with `trible genid` on 2026-09-17.
pub const KIND_ITEM: Id = id_hex!("47F7160C12A15702D5A3DFB5227FE79C");

/// One item occurring in one unit at one byte range.
///
/// Minted with `trible genid` on 2026-09-17.
pub const KIND_PLACEMENT: Id = id_hex!("34E05E4F4155C853CD97C2D58B647CBF");

/// One observation of one repository at one commit.
///
/// Minted with `trible genid` on 2026-09-17.
pub const KIND_SCAN: Id = id_hex!("3213AAE6414EEEAAA712C17ED5CBD308");

/// One repository ref (`main`, `lane/x`) a scan was catalogued for.
///
/// A ref is an ANNOTATION of a scan, never part of its core: one commit can be
/// on `main` and on a lane at once, and both must name the same scan. It is
/// reified as its own small entity, core `{scan, ref name}`, because "newest
/// scan for `main`" needs a time per (scan, ref) pair, and a scan's own
/// `created_at` is written once, when its commit is first seen (often under a
/// lane ref, before the commit is fast-forwarded onto `main`). The mark's
/// `created_at` carries each time an ingest found this scan was not already the
/// newest one marked with this ref; readers take the latest.
///
/// Minted with `trible genid` on 2026-12-01.
pub const KIND_REF_MARK: Id = id_hex!("F75C256CAED79F9C6DE5624AAFC6DBCE");

/// One spelled identifier at one character range of one unit: a place a
/// navigation question can start from or arrive at.
///
/// Its core is `{unit, source_range}` only, so it is the same entity in every
/// revision that holds those bytes at that path. What it binds to is either
/// annotated here (when the binding read nothing but its own file) or held by
/// a [`KIND_BINDING`] that names what else it read.
///
/// Minted with `trible genid` on 2026-12-01.
pub const KIND_OCCURRENCE: Id = id_hex!("D86582E43075E76FB3248A6F9640BC2E");

/// What one occurrence binds to, given exactly what it relied on elsewhere.
///
/// Core: the occurrence, every [`KIND_NAME_FACT`] the resolution relied on
/// (`relies`), and every path whose existence (`present`) or absence
/// (`absent`) it relied on. The binding is a pure function of that core, so a
/// revision whose units declare all those name facts, and holds all present
/// paths and none of the absent ones, is a revision it is true in. A changed
/// import elsewhere changes a name fact, hence mints a different binding; a
/// comment or a body edited in a file it passed through changes no name fact,
/// so the same binding entity is re-derived and nothing grows.
///
/// Minted with `trible genid` on 2026-12-01.
pub const KIND_BINDING: Id = id_hex!("0883F6309A4AFF0F4D1264B221B42449");

/// What one occurrence binds to in one specific scan according to a compiler
/// resolution law (e.g. [`RESOLVER_RUSTC_V1`]).
///
/// Core: `{scan, resolver, occurrence}`. Deliberately distinct from
/// [`KIND_BINDING`] so older syntactic readers that evaluate `KIND_BINDING`
/// by empty `(relies, present, absent)` sets never misapply a scan-scoped
/// compiler binding to other revisions. Annotated with `binds` (the target
/// definition occurrence in that scan), optional `outcome` (the compiler's
/// qualified path, e.g. `provider::Alpha::play`), or `unresolved`.
///
/// Minted with `trible genid` on 2026-12-25:
/// `C16A4D9A0E233B9C43B25EE96B840A2B`.
pub const KIND_COMPILER_BINDING: Id = id_hex!("C16A4D9A0E233B9C43B25EE96B840A2B");

/// One compiler-resolved item belonging to an external crate outside the scan
/// (e.g. `serde_json::from_str` or `axum::serve`).
///
/// Core: `{crate_name, qualified}`. Deliberately keyed on the compiler's
/// canonical external crate name and qualified definition path so `--extern`
/// aliases, `use ... as ...` renames, and `pub use` re-exports all converge
/// onto the same external item entity. Optional `kind` (`fn`, `method`,
/// `struct`, `trait`, `mod`, ...) annotates it outside the core.
///
/// Minted with `trible genid` on 2026-12-25:
/// `0C5E6C9A7E7BD6A1975F6ACA93FC1F38`.
pub const KIND_EXTERNAL_ITEM: Id = id_hex!("0C5E6C9A7E7BD6A1975F6ACA93FC1F38");

/// What one file says under one name in one of its modules: core
/// `{path, module, mentions (the name), outcome}`, e.g. `use:crate::a::f` or
/// `def:fn`. Deliberately keyed by PATH, not unit, so an edit elsewhere in the
/// file leaves it the same entity; each unit whose bytes say it carries
/// `declares` to it.
///
/// Minted with `trible genid` on 2026-12-01.
pub const KIND_NAME_FACT: Id = id_hex!("E163134AEC29412C338C9720F681EE17");

/// A declaration's place, independent of its file's bytes: core `{path,
/// module, mentions (the declared name, `Enum::Variant` for a variant, empty
/// for a module itself)}`. What `binds` arrives at for items, so references
/// survive edits to the declaring file; its definition occurrence in a given
/// revision gives the exact range.
///
/// Minted with `trible genid` on 2026-12-01.
pub const KIND_DECLARATION: Id = id_hex!("FF341B7607788A63B7971BBB0356E074");

/// "This scan's occurrences were resolved by this law": the coverage mark a
/// reader requires before it trusts an absence of bindings. Core
/// `{scan, resolver}`.
///
/// Minted with `trible genid` on 2026-12-01.
pub const KIND_RESOLUTION: Id = id_hex!("92CD3274C0B46BA11DA697725963934E");

/// The syntactic Rust name-resolution law (`code::navigate::resolve`).
///
/// A changed law gets a new id, so a reader can tell bindings of two laws apart.
///
/// Minted with `trible genid` on 2026-12-01.
pub const RESOLVER_RUST_NAV_V1: Id = id_hex!("8AB8D67958CB396919B7D114456F756F");

/// Human-readable name of the resolution law above.
pub const RESOLVER_RUST_NAV_V1_NAME: &str = "rust-nav-v1";

/// The resolution law, published verbatim with its entity.
pub const RESOLVER_RUST_NAV_V1_LAW: &str = "\
Syntactic Rust 2018 name resolution over one revision's files, no compiler: \
a module's own items, its use declarations (aliases, groups, self, re-exports \
followed through other modules, globs whose target is in the revision), \
crate/self/super, and the package's own library name from Cargo.toml; the \
module tree from file paths (src/lib.rs, src/main.rs, src/bin/*, tests/*, \
examples/*, benches/* are roots; src/a/b.rs and src/a/b/mod.rs are a::b; \
inline mod nests); local bindings and generics shadow items by block. \
Reported unresolved, with the reason: method calls, associated items, Self, \
qualified self, macro names and macro tokens, other crates, #[path] modules, \
ambiguous globs. Not modelled: cfg, macro-generated items, items declared \
inside function bodies. Stored occurrences: those whose spelling names a \
declaration (item, module or enum variant) of the revision, or is the alias \
of a renaming import.";

/// Additive syntactic Rust method-call resolution law (`code::navigate::methods`)
/// layered beside [`RESOLVER_RUST_NAV_V1`] using six deterministic weakly-acyclic
/// positive Avalanche rules over the single ingest `syn::File` parse.
///
/// Minted with `trible genid` on 2026-12-15:
/// `AE50634140F06951D28A9DF43D71A23E`.
pub const RESOLVER_RUST_NAV_V2: Id = id_hex!("AE50634140F06951D28A9DF43D71A23E");

/// Human-readable name of the v2 method-resolution law above.
pub const RESOLVER_RUST_NAV_V2_NAME: &str = "rust-nav-v2";

/// Compiler-backed Rust resolution law (`rustc` type-checked `after_analysis`
/// bindings recorded per scan via [`KIND_COMPILER_BINDING`]).
///
/// Minted with `trible genid` on 2026-12-25:
/// `BD6C54825EFBB357EDF5DCD7F79CC914`.
pub const RESOLVER_RUSTC_V1: Id = id_hex!("BD6C54825EFBB357EDF5DCD7F79CC914");

/// Human-readable name of the compiler-backed resolution law above.
pub const RESOLVER_RUSTC_V1_NAME: &str = "rustc-v1";

/// The compiler-backed resolution law, published verbatim with its entity.
pub const RESOLVER_RUSTC_V1_LAW: &str = "\
Compiler-backed Rust resolution over one scan's units via rustc type checking: \
every resolved method call, associated-item path, and local path expression \
binds to its local target definition occurrence in that scan and records the \
compiler's qualified definition path. External crate definitions, cfg-disabled \
branches, and macro-expanded spans that do not map to a unit of the scan are \
not bound.";

/// The v2 method-resolution law, published verbatim with its entity.
pub const RESOLVER_RUST_NAV_V2_LAW: &str = "\
Additive syntactic Rust method-call resolution over one revision's already-parsed \
syn ASTs, no compiler: six weakly-acyclic positive Avalanche rules propagating \
local/parameter/self/constructor types, struct field types, Option/Result unwrap \
and ? inner types, iterator element types, receiver-to-impl method resolution \
(matching call kind and exact argument arity), and method return types. \
Each stored v2 binding is a monotone positive candidate derivation keyed by \
the occurrence, target method definition, resolver, and exact causal dependencies \
(relied units plus Resolver name/present/absent facts), never by scan; readers \
count distinct satisfied target declarations on a v2-covered scan so 1 is a \
unique syntactic candidate within this resolver scope (not compiler-checked \
rustc dispatch), >=2 is method-ambiguous, and 0 stays unresolved (method). \
Not modelled: cfg selection, macro expansion, trait-bound generic inference, \
or impls outside the ingested revision.";

/// The extraction law: which declaration nodes become items, how their token
/// stream is normalized, and what counts as a mention.
///
/// Published as a fragment so a reader holding the pile learns what an item's
/// tokens mean without the code that produced them. A changed law gets a NEW
/// id, so the change is visible in the pile instead of silently forking every
/// item identity.
///
/// Minted with `trible genid` on 2026-09-17.
pub const EXTRACTOR_RUST_SYN_V1: Id = id_hex!("603D7068C8F1B92D5D20AA9206ABF467");

/// Human-readable name of the v1 extraction law above.
pub const EXTRACTOR_RUST_SYN_V1_NAME: &str = "rust-syn-v1";

/// The v1 normalization law itself, published verbatim with the law entity.
pub const EXTRACTOR_RUST_SYN_V1_LAW: &str = "\
Rust declarations are located with syn's item visitor over a file whose leading \
`#!` shebang line (not `#![`) has been stripped. Each visited declaration \
becomes one item. Its token stream is normalized by walking the item's tokens \
depth-first, emitting each leaf token's textual spelling, emitting a group's \
delimiters as their literal open and close characters around its contents, and \
joining every emitted piece with a single ASCII space. Whitespace, formatting \
and plain `//` comments therefore do not participate in identity, while `///` \
doc comments do, because they are `#[doc = \"...\"]` tokens. A mention is any \
identifier the declaration syntactically names, including every segment of a \
path, the full `::`-joined spelling of that path, and identifiers and paths \
recovered from inside macro token streams; mentions are unresolved, so they \
witness spelling rather than binding. A file that does not parse yields a unit \
carrying a parse error and no items.";

/// The v2 extraction law: identical item/unit/placement identity to
/// [`EXTRACTOR_RUST_SYN_V1`], plus additive structural type annotations
/// ([`attrs::field_type`] on `struct`/`enum`/`union` fields and
/// [`attrs::alias_type`] on `type` alias RHSs) and a per-unit coverage mark
/// (`unit @ attrs::extractor: &EXTRACTOR_RUST_SYN_V2`).
///
/// Minted with `trible genid` on 2026-12-09.
pub const EXTRACTOR_RUST_SYN_V2: Id = id_hex!("8EF64E12230DB90F41D21C55CEDE312E");

/// Human-readable name of the v2 extraction law above.
pub const EXTRACTOR_RUST_SYN_V2_NAME: &str = "rust-syn-v2";

/// The v2 extraction law, published verbatim with the law entity.
pub const EXTRACTOR_RUST_SYN_V2_LAW: &str = "\
Identical declaration visiting, normalized token-stream item identity, unit \
identity, placement identity, and mentions to rust-syn-v1, so re-ingesting a \
rust-syn-v1 pile re-annotates the same entities without re-minting them. Adds \
two additive structural type annotations on items: `field_type` for every \
type-position path inside a struct, enum variant, or union field (both full \
`::`-joined path without generic arguments and its terminal type segment, \
recursing into type arguments and compound types while excluding doc comments, \
attributes, where-bounds, and bare references to the item's own generic type \
parameters), and `alias_type` for the RHS type of a `type` alias (top-level, \
impl associated type, or trait associated type default, also excluding \
enclosing impl/trait generic type parameters). Macro-generated field types are \
not expanded. Each unit extracted under this law carries `unit @ extractor: \
rust-syn-v2` as its coverage mark.";

pub mod attrs {
    use super::*;

    attributes! {
        // Git tree observations are separate from ordinary scans. A root
        // has no parent links. Each link preserves its Git parent position.
        "E04F66B9425A531F34BD90E161D2A4BC" as git_scan: inlineencodings::GenId;
        "39B85395F8F0E5E714EEB61824D1E757" as parent_link: inlineencodings::GenId;
        "2814DB8CD60C394EA815E776AA044438" as git_parent: inlineencodings::GenId;
        "5850710D20FC2784C50ACF2736B702B5" as parent_position: inlineencodings::U256BE;
        "791A5A778DE950F8B37E25831D83B3BB" as skipped_files: inlineencodings::U256BE;

        // Derived at read time. Only the normalized item and the set of
        // predecessor versions participate in a declaration version.
        "13BEE231A0F26FBEB6521CF2E007950F" as version_body: inlineencodings::GenId;
        "557B50ABC54211D72913147B0CC7C12A" as predecessor: inlineencodings::GenId;

        // ── unit ──────────────────────────────────────────────────────────
        /// Repository directory name, e.g. `faculties`. A value, not an
        /// entity: a repo has no properties this catalogue models, and a
        /// repo-relative name is what makes two machines converge.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "8FBE9F0E3A11E45DBAC45692DDB44514" as repo:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// Repo-relative path, e.g. `src/widgets/wiki.rs`. Deliberately not
        /// absolute: an absolute path is machine-local and would fork the
        /// identity of every unit per checkout.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "32CDF6DB5C03778BE5EFD193B7421957" as path:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// Closed vocabulary: `rust`, `toml`, `markdown`, `shell`, `typst`,
        /// `text`.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "35F62EB70939951867305D9D986AE68C" as language: inlineencodings::Handle<blobencodings::UTF8String>;

        /// Human prose about this entity. On a UNIT: `//!` module docs, or the
        /// whole text for prose languages. On an ITEM: its `///` docs plus any
        /// `//` banner comment immediately above it.
        ///
        /// One relation, two entity classes — an attribute is a relation, not
        /// a struct field. This is the attribute the prose BM25 derivation
        /// selects.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "4D5F0C0A0778939732A813D4100149CC" as doc:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// Why this unit yielded no items. Its presence is not an error; it is
        /// the open-world record that we ingested what we could establish.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "CE2FACA8CFB8FABE1D3C54498D6374E3" as parse_error:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// First segment of a `use` path in this unit. Repeated. Serves the
        /// distinguishing-import evidence line and `code uses --imports`.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "22CAE18A57BDA43133B65547A6689663" as import_root:
            inlineencodings::Handle<blobencodings::UTF8String>;

        // ── item ──────────────────────────────────────────────────────────
        /// Closed vocabulary: `fn`, `struct`, `enum`, `trait`, `impl`, `mod`,
        /// `use`, `const`, `static`, `type`, `macro`, `union`, `extern`.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "A0ED33675DF3B92867FD68177794BEDD" as kind: inlineencodings::Handle<blobencodings::UTF8String>;

        /// Normalized to a closed vocabulary — `pub`, `crate`, `super`,
        /// `restricted`, `private` — so a query can filter on it; the exact
        /// restriction path stays in `signature`.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "41DAF4F9B5A081674E272996B89D818F" as visibility: inlineencodings::Handle<blobencodings::UTF8String>;

        /// Declaration head, SLICED from the source by byte range rather than
        /// re-printed through `quote`, which mangles spacing. This string is
        /// for a human to read.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "6937C17DB1414657A0578447A8F6EAE3" as signature:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// An identifier this item syntactically names. Repeated, deduped.
        /// Every path segment AND the full `::`-joined path text, including
        /// paths reconstructed from inside macro token streams.
        ///
        /// This one relation replaces the entire call-edge class. It is
        /// UNRESOLVED and POSITIONLESS, so a usage answer is exactly as
        /// trustworthy as the identifier is rare; readers are expected to say
        /// so rather than phrase a common name as a settled answer.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "9ECEFFBFC44F689A941C1214E0BF4C46" as mentions:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// A type path occurring inside a `struct`, `enum` variant, or `union`
        /// field's type expression (`rust-syn-v2`). Repeated, deduped, blob
        /// stored. Carries both the full `::`-joined path (without leading `::`
        /// or generic args, e.g. `std::collections::BTreeMap`) and its terminal
        /// type segment (`BTreeMap`), recursing into nested type arguments and
        /// compound types while excluding doc comments, attributes, generic
        /// bounds, and the item's own declared generic type parameters.
        ///
        /// Minted with `trible genid` on 2026-12-09.
        "081BEA7D445267C2D8A1E3A3E6DD0FF7" as field_type:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// A type path occurring on the right-hand side of a `type` alias
        /// (`Item::Type`, `ImplItem::Type`, or `TraitItem::Type` default,
        /// `rust-syn-v2`). Same path rules as [`field_type`], also excluding
        /// enclosing `impl`/`trait` generic type parameters.
        ///
        /// Minted with `trible genid` on 2026-12-09.
        "8593A741F725670C60DF5F703E6F9ECE" as alias_type:
            inlineencodings::Handle<blobencodings::UTF8String>;

        // ── placement ─────────────────────────────────────────────────────
        /// The unit this placement is in.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "7E04326235C8A7A7EB1C3F8CB07C8A7F" as unit: inlineencodings::GenId;

        /// The item this placement places.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "AEE10E1CADC91638D3906B40C3790723" as item: inlineencodings::GenId;

        /// The enclosing PLACEMENT (impl / mod / trait), not the enclosing
        /// item: enclosure is location-specific, so two byte-identical `fn
        /// new` in two impls share an item and differ only here.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "11A6CB6787AB1BFA17B25579239670F2" as within: inlineencodings::GenId;

        // ── scan ──────────────────────────────────────────────────────────
        /// Git commit sha, or `worktree:<blake3 of the sorted
        /// (path, content-handle) list>` for an uncommitted tree.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "D2C9BF2E62C5EAFFA2299BB2B58747DA" as commit:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// A unit this scan observed. Repeated, and emitted incrementally so
        /// the scan is never accumulated in memory.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "110B07579AB1B8E3E95B7239B82AF1C0" as holds: inlineencodings::GenId;

        /// The extraction law that produced this scan's facts.
        ///
        /// Minted with `trible genid` on 2026-09-17.
        "F7DF8119B5470CF8BF692C5C5B5680B3" as extractor: inlineencodings::GenId;

        // ── ref mark ──────────────────────────────────────────────────────
        /// The scan a ref mark is about.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "A4BA4952BE20D91BACFFCC8518B64E01" as scan: inlineencodings::GenId;

        /// The ref name a scan was catalogued for, e.g. `main` or `lane/x`,
        /// exactly as the ingest caller gave it.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "83D67FACD0F0995ADDC70F204DC91E05" as ref_name:
            inlineencodings::Handle<blobencodings::UTF8String>;

        // ── occurrence and binding (code def / code refs) ─────────────────
        /// How an occurrence uses what it spells: `call`, `path`, `type`,
        /// `pattern`, `struct`, `import`, `bound`, `definition`, `variant`,
        /// `method`, `macro`, `macro-token`.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "1CA5915342B7ADC29B2FECAFFC1FF267" as role:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// The occurrence a binding is about.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "D56B7871C58B55DC0EE9E8AFBF9446A0" as occurrence: inlineencodings::GenId;

        /// What an occurrence (or a binding of it) resolves to: a
        /// [`KIND_DECLARATION`], or for a local the occurrence of the binding
        /// pattern. Inverting this relation IS find-references.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "5B841B47A49053188D964AEF27FA9478" as binds: inlineencodings::GenId;

        /// Why an occurrence did not bind: `method`, `macro`, `ambiguous`,
        /// `glob`, `external`, `associated`, `path-attribute`, `not-found`.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "DFE5F9FEB1363A2EF4383153DE002A72" as unresolved:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// A name fact a binding relied on. Part of the binding's core.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "A111646743296A8D6C205C0992BCA587" as relies: inlineencodings::GenId;

        /// A unit whose exact bytes a binding relied on (satisfied in a scan
        /// iff `scan @ holds: unit`). Part of a `rust-nav-v2` binding's core.
        ///
        /// Minted with `trible genid` on 2026-12-15:
        /// `A0BF77259AA82E637FEC0171A94D1E56`.
        "A0BF77259AA82E637FEC0171A94D1E56" as relies_unit: inlineencodings::GenId;

        /// A name fact this unit's bytes make true.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "A9E5F1A73B92C28F496F52CCEBBA487C" as declares: inlineencodings::GenId;

        /// An inline module path inside a file, `a::b`, empty at file level.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "87F7C0338E53AF4258791FBE92098147" as module:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// What a name fact says the file declares or imports under the name.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "C47E14A5D1A323B85E42FDBC21A571EF" as outcome:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// A repo-relative path a binding needed to exist. Part of its core.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "265223B8197909468898BAFF8BD130C8" as present:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// A repo-relative path a binding needed NOT to exist. Part of its core.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "17CF8E0BDC4139AE80EF17EBABC5371E" as absent:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// The resolution law a coverage mark is for.
        ///
        /// Minted with `trible genid` on 2026-12-01.
        "28220E2E37AA14D9639913394FE2F042" as resolver: inlineencodings::GenId;

        /// Canonical external crate name resolved by a compiler (e.g.
        /// `serde_json`, `axum`), independent of local `use ... as ...` or
        /// `--extern` aliases. Part of [`KIND_EXTERNAL_ITEM`]'s core.
        ///
        /// Minted with `trible genid` on 2026-12-25.
        "39BD7103D40C36A39A25FE462B2D2800" as crate_name:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// Compiler-resolved qualified external symbol path (e.g.
        /// `serde_json::from_str`, `axum::serve`). Part of
        /// [`KIND_EXTERNAL_ITEM`]'s core.
        ///
        /// Minted with `trible genid` on 2026-12-25.
        "6968D68387F4D59C799BDC3F87BFB5D8" as qualified:
            inlineencodings::Handle<blobencodings::UTF8String>;

        /// What a [`KIND_COMPILER_BINDING`] resolves to when its target lies
        /// in an external crate outside the scan: a [`KIND_EXTERNAL_ITEM`].
        /// Kept distinct from [`binds`] so readers that expect in-revision
        /// declarations never confuse external items with local occurrences.
        ///
        /// Minted with `trible genid` on 2026-12-25.
        "0C5BD4657A241F7F131009D97C924C2E" as binds_external: inlineencodings::GenId;

        // ── re-declared, not minted ───────────────────────────────────────
        // These two byte identities are already published by
        // `triblespace-macros`, whose compile-time instrumentation records
        // `entity!`/`attributes!` invocation sites against exactly them. The
        // literal-pinning form keeps a pile holding both able to join the
        // compiler's record of a macro site with this catalogue's record of
        // the same file. The declared encodings are unchanged.
        /// Byte range of a placement inside its unit, as
        /// `(start line, start column, end line, end column)`.
        "8ED33DA54C226ADEA0FFF7863563DF5F" unsafe as source_range:
            inlineencodings::LineLocation;

        /// The normalized token stream that IS an item's identity.
        "B981AEA9437561F8DB96E7EECBB94BFD" unsafe as source_tokens:
            inlineencodings::Handle<blobencodings::UTF8String>;
    }
}

/// The languages this build can say anything about.
///
/// A file whose extension is not one of these is skipped, never rejected: an
/// unknown extension is something this reader cannot model, and refusing it
/// would put the open world's polarity backwards.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Language {
    Rust,
    Lean,
    Toml,
    Markdown,
    Shell,
    Typst,
    Text,
}

impl Language {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Lean => "lean",
            Self::Toml => "toml",
            Self::Markdown => "markdown",
            Self::Shell => "shell",
            Self::Typst => "typst",
            Self::Text => "text",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "rust" => Some(Self::Rust),
            "lean" => Some(Self::Lean),
            "toml" => Some(Self::Toml),
            "markdown" => Some(Self::Markdown),
            "shell" => Some(Self::Shell),
            "typst" => Some(Self::Typst),
            "text" => Some(Self::Text),
            _ => None,
        }
    }

    /// Every language this build names.
    pub const ALL: [Self; 7] = [
        Self::Rust,
        Self::Lean,
        Self::Toml,
        Self::Markdown,
        Self::Shell,
        Self::Typst,
        Self::Text,
    ];

    /// The language whose name has this text handle; `None` for a word this
    /// build does not know.
    pub fn from_text(text: TextHandle) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|language| language.name().to_owned().to_blob().get_handle() == text)
    }

    /// The language of one repo-relative path, or `None` when this build has
    /// nothing to say about it.
    pub fn of_path(path: &str) -> Option<Self> {
        let name = path.rsplit('/').next().unwrap_or(path);
        if let Some(extension) = name.rsplit_once('.').map(|(_, extension)| extension) {
            return match extension {
                "rs" => Some(Self::Rust),
                "lean" => Some(Self::Lean),
                "toml" => Some(Self::Toml),
                "md" => Some(Self::Markdown),
                "sh" | "bash" | "zsh" => Some(Self::Shell),
                "typ" => Some(Self::Typst),
                "txt" => Some(Self::Text),
                _ => None,
            };
        }
        None
    }
}

/// Declaration kinds this extractor distinguishes.
///
/// A reader that meets a kind string it does not know skips that row rather
/// than failing: the vocabulary is allowed to grow without invalidating piles.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ItemKind {
    Fn,
    Struct,
    Enum,
    Union,
    Trait,
    Impl,
    Mod,
    Use,
    Const,
    Static,
    Type,
    Macro,
    Extern,
}

impl ItemKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Fn => "fn",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Union => "union",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Mod => "mod",
            Self::Use => "use",
            Self::Const => "const",
            Self::Static => "static",
            Self::Type => "type",
            Self::Macro => "macro",
            Self::Extern => "extern",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "fn" => Some(Self::Fn),
            "struct" => Some(Self::Struct),
            "enum" => Some(Self::Enum),
            "union" => Some(Self::Union),
            "trait" => Some(Self::Trait),
            "impl" => Some(Self::Impl),
            "mod" => Some(Self::Mod),
            "use" => Some(Self::Use),
            "const" => Some(Self::Const),
            "static" => Some(Self::Static),
            "type" => Some(Self::Type),
            "macro" => Some(Self::Macro),
            "extern" => Some(Self::Extern),
            _ => None,
        }
    }

    pub const ALL: [Self; 13] = [
        Self::Fn,
        Self::Struct,
        Self::Enum,
        Self::Union,
        Self::Trait,
        Self::Impl,
        Self::Mod,
        Self::Use,
        Self::Const,
        Self::Static,
        Self::Type,
        Self::Macro,
        Self::Extern,
    ];

    /// The kind whose name has this text handle; `None` for a word this
    /// build does not know.
    pub fn from_text(text: TextHandle) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.name().to_owned().to_blob().get_handle() == text)
    }
}

/// Visibility normalized to a closed vocabulary.
///
/// `pub(in crate::a::b::c)` is a real spelling in this corpus. The exact
/// restriction path stays recoverable from `signature`; what this attribute
/// carries is the part a query can filter on.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Visibility {
    Public,
    Crate,
    Super,
    Restricted,
    Private,
}

impl Visibility {
    pub fn name(self) -> &'static str {
        match self {
            Self::Public => "pub",
            Self::Crate => "crate",
            Self::Super => "super",
            Self::Restricted => "restricted",
            Self::Private => "private",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "pub" => Some(Self::Public),
            "crate" => Some(Self::Crate),
            "super" => Some(Self::Super),
            "restricted" => Some(Self::Restricted),
            "private" => Some(Self::Private),
            _ => None,
        }
    }

    pub const ALL: [Self; 5] = [
        Self::Public,
        Self::Crate,
        Self::Super,
        Self::Restricted,
        Self::Private,
    ];

    /// The visibility whose name has this text handle; `None` for a word
    /// this build does not know.
    pub fn from_text(text: TextHandle) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|visibility| visibility.name().to_owned().to_blob().get_handle() == text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_language_name_round_trips() {
        for language in [
            Language::Rust,
            Language::Lean,
            Language::Toml,
            Language::Markdown,
            Language::Shell,
            Language::Typst,
            Language::Text,
        ] {
            assert_eq!(Language::from_name(language.name()), Some(language));
        }
    }

    #[test]
    fn a_path_this_build_cannot_model_has_no_language() {
        assert_eq!(Language::of_path("src/lib.rs"), Some(Language::Rust));
        assert_eq!(Language::of_path("goals/Order.lean"), Some(Language::Lean));
        assert_eq!(Language::of_path("Cargo.toml"), Some(Language::Toml));
        assert_eq!(
            Language::of_path("book/src/pile.md"),
            Some(Language::Markdown)
        );
        assert_eq!(Language::of_path("scripts/install"), None);
        assert_eq!(Language::of_path("assets/logo.png"), None);
    }
}
