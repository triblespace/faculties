//! Files operations over maintained, immutable collection views.
//!
//! Callers use typed operations directly; no CLI invocation or MCP value enters here.

use crate::clock;
#[cfg(test)]
use crate::collection_names::{open, open_exact_in};
use crate::files as file_capability;
use crate::out::Out;
use crate::schemas::files::{file, DEFAULT_SCOPE_ID, KIND_DIRECTORY, KIND_FILE, KIND_IMPORT};
#[cfg(test)]
use crate::storage::FactRead;
use crate::storage::{
    read, AcquiringReader, FactArchive, FacultySnapshot, FacultyStore, Noted, Storage,
};
use crate::storage::{Authored, Commit, NodeKey};
use anyhow::{bail, Context, Result};
use hifitime::efmt::consts::ISO8601_DATE;
use hifitime::efmt::Formatter;
use hifitime::Epoch;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
#[cfg(test)]
use triblespace::core::repo::pile::Pile;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::{BlobStoreGet, BlobStoreList, SnapshotSource};
use triblespace::prelude::*;
#[cfg(feature = "wemm")]
use triblespace_search::nvfp4::ReconstructedCosines;

// ── type aliases ─────────────────────────────────────────────────────────
type FileHandle = Inline<inlineencodings::Handle<blobencodings::RawBytes>>;
type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;

/// One matching metadata reading. Equal bytes held by different entities
/// retain different holders; no file body is searched or fetched here.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SearchHit {
    pub holder: String,
    pub content: String,
    pub name: String,
    pub media_type: String,
    pub tags: Vec<String>,
    pub open: crate::search::OpenTarget,
}

// ── helpers ──────────────────────────────────────────────────────────────

fn now_tai() -> Result<Inline<inlineencodings::NsTAIInterval>> {
    clock::point_now()
}

fn format_date(tai_ns: i128) -> String {
    const NANOS_PER_CENTURY: i128 = 3_155_760_000_000_000_000;
    let centuries = (tai_ns / NANOS_PER_CENTURY) as i16;
    let nanos = (tai_ns % NANOS_PER_CENTURY) as u64;
    let dur = hifitime::Duration::from_parts(centuries, nanos);
    let epoch = Epoch::from_tai_duration(dur);
    Formatter::new(epoch, ISO8601_DATE).to_string()
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn handle_hex(h: FileHandle) -> String {
    file_capability::content_hash_hex(h)
}

fn human_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if bytes >= GB {
        format!("{:.1} GiB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MiB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KiB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

// ── query helpers ────────────────────────────────────────────────────────
//
// Every reader queries at its point of use and reads the facts as
// observations: an entity holding two values for one attribute has both, and
// the commands below print each of them (a row or a line per reading) instead
// of choosing a winner. A text that is not resident is an error, so an
// acquiring read fetches it and retries; a value that cannot be decoded (a
// text that is not UTF-8, an inverted interval) is skipped, as a typed query
// skips it.

/// Every text in `handles`, in text order and without repeats.
fn texts<R: BlobStoreGet>(
    reader: &R,
    handles: impl IntoIterator<Item = TextHandle>,
    what: &'static str,
) -> Result<Vec<String>> {
    let mut texts = std::collections::BTreeSet::new();
    for handle in handles {
        let blob: Blob<blobencodings::UTF8String> = reader.get(handle).context(what)?;
        if let Ok(view) = View::<str>::try_from_blob(blob) {
            texts.insert(view.as_ref().to_string());
        }
    }
    Ok(texts.into_iter().collect())
}

fn names_of<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    eid: Id,
) -> Result<Vec<String>> {
    texts(
        reader,
        find!(h: TextHandle, pattern!(space, [{ eid @ file::name: ?h }])),
        "read file name",
    )
}

fn media_types_of<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    eid: Id,
) -> Result<Vec<String>> {
    texts(
        reader,
        file_capability::media_type_name_handles(space, eid),
        "read file media type",
    )
}

fn source_paths_of<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    eid: Id,
) -> Result<Vec<String>> {
    texts(
        reader,
        find!(h: TextHandle, pattern!(space, [{ eid @ file::source_path: ?h }])),
        "read import source path",
    )
}

/// `values`, or the one placeholder `absent` when nothing was observed.
fn or_absent(values: Vec<String>, absent: &str) -> Vec<String> {
    if values.is_empty() {
        vec![absent.to_owned()]
    } else {
        values
    }
}

/// One line's worth of `values`: each of them, joined by " / ".
fn display(values: Vec<String>, absent: &str) -> String {
    or_absent(values, absent).join(" / ")
}

/// The node's names, or its id when it has none.
fn names_or_id<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    eid: Id,
) -> Result<Vec<String>> {
    Ok(or_absent(names_of(space, reader, eid)?, &fmt_id(eid)))
}

/// Every content handle of a file, in handle order.
fn contents_of<P: TriblePattern>(space: &P, eid: Id) -> Vec<FileHandle> {
    find!(h: FileHandle, pattern!(space, [{ eid @ file::content: ?h }]))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The one content of a file, for the reads that need one byte string. A
/// file observed with several contents names more than one; the answer is
/// the candidates, each of which selects its bytes by hash.
fn one_content<P: TriblePattern>(space: &P, eid: Id) -> Result<FileHandle> {
    match contents_of(space, eid).as_slice() {
        [] => bail!("no content for file"),
        [one] => Ok(*one),
        many => bail!(
            "file {} has {} contents; select one: {}",
            fmt_id(eid),
            many.len(),
            many.iter()
                .map(|h| format!("files:{}", handle_hex(*h)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The size of each content of a file, in handle order.
fn sizes_of<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    eid: Id,
    what: &'static str,
) -> Result<Vec<String>> {
    contents_of(space, eid)
        .into_iter()
        .map(|h| {
            let bytes = reader.get::<anybytes::Bytes, _>(h).context(what)?;
            Ok(human_size(bytes.len() as u64))
        })
        .collect()
}

// An entity's kind is the kind it was observed with; what else it carries is
// read where it is needed. An entity of several kinds is each of them.

fn is_file<P: TriblePattern>(space: &P, id: Id) -> bool {
    exists!(pattern!(space, [{ id @ metadata::tag: &KIND_FILE }]))
}

fn is_directory<P: TriblePattern>(space: &P, id: Id) -> bool {
    exists!(pattern!(space, [{ id @ metadata::tag: &KIND_DIRECTORY }]))
}

fn is_import<P: TriblePattern>(space: &P, id: Id) -> bool {
    exists!(pattern!(space, [{ id @ metadata::tag: &KIND_IMPORT }]))
}

fn children_of<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    find!(
        (c: Id),
        pattern!(space, [{ id @ file::children: ?c }])
    )
    .map(|(c,)| c)
    .collect()
}

fn roots_of<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    find!(r: Id, pattern!(space, [{ id @ file::root: ?r }]))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The lower bound, in TAI nanoseconds, of each decodable import time, in
/// time order. A span is read as when it began.
fn imported_at_of<P: TriblePattern>(space: &P, eid: Id) -> Vec<i128> {
    find!(
        ts: Inline<inlineencodings::NsTAIInterval>,
        pattern!(space, [{ eid @ file::imported_at: ?ts }])
    )
    .filter_map(|ts| {
        let (lower, _): (i128, i128) = ts.try_from_inline().ok()?;
        Some(lower)
    })
    .collect::<std::collections::BTreeSet<_>>()
    .into_iter()
    .collect()
}

/// Every entity whose tags apply to `eid`: `eid` itself, every ancestor
/// directory reachable via `file::children`, and every `KIND_IMPORT` whose
/// `file::root` is any of those entities. Cycle-safe via ephemeral local sets.
fn tag_bearers_of<P: TriblePattern>(space: &P, eid: Id) -> Vec<Id> {
    let mut visited = std::collections::BTreeSet::new();
    let mut stack = vec![eid];
    while let Some(node) = stack.pop() {
        if !visited.insert(node) {
            continue;
        }
        for (parent,) in find!(
            (parent: Id),
            pattern!(space, [{ ?parent @ file::children: node }])
        ) {
            if !visited.contains(&parent) {
                stack.push(parent);
            }
        }
    }
    let mut bearers = visited.clone();
    for &node in &visited {
        for (imp,) in find!(
            (imp: Id),
            pattern!(space, [{ ?imp @ metadata::tag: &KIND_IMPORT, file::root: node }])
        ) {
            bearers.insert(imp);
        }
    }
    bearers.into_iter().collect()
}

/// Distinct `file::tag` handles carried by any entity in `bearers`.
fn tag_handles_of<P: TriblePattern>(space: &P, bearers: &[Id]) -> Vec<TextHandle> {
    let mut handles = std::collections::BTreeSet::new();
    for &bearer in bearers {
        for (t,) in find!((t: TextHandle), pattern!(space, [{ bearer @ file::tag: ?t }])) {
            handles.insert(t);
        }
    }
    handles.into_iter().collect()
}

#[cfg(feature = "wemm")]
fn bearers_carry_all_tag_handles<P: TriblePattern>(
    space: &P,
    bearers: &[Id],
    tags: &[TextHandle],
) -> bool {
    tags.iter().all(|&tag| {
        bearers
            .iter()
            .any(|&bearer| exists!(pattern!(space, [{ bearer @ file::tag: tag }])))
    })
}

/// Effective tags carried by `bearers` as sorted, deduplicated text. A tag
/// whose handle is that of one of `known` takes that text without fetching its
/// blob; any other is read, and one the reader does not hold is left out, like
/// any value a typed read cannot decode.
fn tags_of_bearers<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    bearers: &[Id],
    known: &[String],
) -> Vec<String> {
    tag_handles_of(space, bearers)
        .into_iter()
        .filter_map(|t| {
            if let Some(word) = known
                .iter()
                .find(|word| word.as_str().to_owned().to_blob().get_handle() == t)
            {
                return Some(word.clone());
            }
            let tag: View<str> = reader.get(t).ok()?;
            Some(tag.to_string())
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The entity's effective tags (direct plus any enclosing directory or import)
/// as sorted, deduplicated text.
fn tags_of<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    eid: Id,
    known: &[String],
) -> Vec<String> {
    let bearers = tag_bearers_of(space, eid);
    tags_of_bearers(space, reader, &bearers, known)
}

// ── native collection boundary ───────────────────────────────────────────

/// Files reads and writes select the same node identity and workspace.
fn with_files_access<T>(
    storage: &Storage,
    write: bool,
    f: impl FnOnce(
        &mut Authored<'_>,
        Collection<SimpleArchive>,
        &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<T>,
) -> Result<T> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let collection = if write {
            storage.open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?
        } else {
            storage.open_collection_read_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?
        };
        f(writer, collection, runtime)
    })
}

fn ensure_files_after_commit(
    writer: &mut Authored<'_>,
    collection: Collection<SimpleArchive>,
) -> Result<()> {
    writer
        .ensure_downstream(collection)
        .context("Files facts were committed, but ensuring their derived views failed")
}

/// Attach one immutable shard-preserving Files view for commands whose result
/// or mutation depends on facts already present in the collection.
///
/// The views are attached as they stand: what a write ensured after its own
/// commit, what the maintenance worker carried, or what replicated from a
/// node that did. A read never maintains, whatever it may write: on
/// 2026-09-14 a read on stars failed for want of WRITE on the Files Succinct
/// target, and the answer is not wider rights.
fn with_files_view<T>(
    storage: &Storage,
    f: impl FnOnce(
        &mut FacultyStore,
        Collection<SimpleArchive>,
        &NodeKey,
        &FactArchive,
        &FacultySnapshot,
        &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<T>,
) -> Result<T> {
    with_files_access(storage, false, |writer, collection, runtime| {
        let signer = writer.key();
        let store = writer.store();
        files_view_in(store, collection, signer, runtime, None, f)
    })
}

/// [`with_files_view`] over what is here: `f` reads what this observation
/// could load, and the answer carries a note naming each foundation it could
/// not. Not finding something while one is away refuses with the note,
/// rather than answering "none".
fn with_files_view_noted<T>(
    storage: &Storage,
    f: impl FnOnce(
        &mut FacultyStore,
        Collection<SimpleArchive>,
        &NodeKey,
        &FactArchive,
        &FacultySnapshot,
        &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<T>,
) -> Result<Noted<T>> {
    let mut notes = Vec::new();
    match with_files_access(storage, false, |writer, collection, runtime| {
        let signer = writer.key();
        let store = writer.store();
        files_view_in(store, collection, signer, runtime, Some(&mut notes), f)
    }) {
        Ok(value) => Ok(Noted { value, notes }),
        Err(error) => Err(crate::storage::with_unread_notes(error, &notes)),
    }
}

/// Attach the Files views of one already-opened source collection; see
/// [`with_files_view`] for the maintenance rule.
fn files_view_in<T>(
    store: &mut FacultyStore,
    collection: Collection<SimpleArchive>,
    signer: &NodeKey,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    notes: Option<&mut Vec<String>>,
    f: impl FnOnce(
        &mut FacultyStore,
        Collection<SimpleArchive>,
        &NodeKey,
        &FactArchive,
        &FacultySnapshot,
        &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<T>,
) -> Result<T> {
    {
        let succinct = store
            .attach(collection, simple_to_succinct())
            .context("register Files Succinct collection")?;
        let rank9 = store
            .attach(collection, raw_to_rank9(succinct))
            .context("register Files Rank9 collection")?;
        let reader = store
            .snapshot()
            .context("freeze the Files views as they stand")?;
        let acquiring = AcquiringReader::new(reader.clone(), runtime.clone());
        let space = match notes {
            Some(notes) => crate::storage::acquire_facts_noted(&acquiring, rank9, "Files", notes),
            None => crate::storage::acquire_facts(&acquiring, rank9),
        }
        .context("read Files fact collection")?;
        f(store, collection, signer, &space, &reader, runtime)
    }
}

// ── tree builder ─────────────────────────────────────────────────────────

/// Bounds on one path import, checked before anything is committed. The
/// whole tree is held in memory until its one commit, so a bounded caller
/// fails with a clear error instead of exhausting the host.
#[derive(Clone, Copy, Debug)]
pub struct ImportLimits {
    /// Directory entries read, the root included. Hidden entries and
    /// skipped symlinks count too, and the count is checked as each entry
    /// is read, so an oversized directory is refused while being listed.
    pub max_entries: usize,
    /// File bytes read.
    pub max_bytes: u64,
}

impl ImportLimits {
    /// The CLI's behaviour: the person at the shell chose the tree.
    pub const UNBOUNDED: Self = Self {
        max_entries: usize::MAX,
        max_bytes: u64::MAX,
    };
    /// A tool caller's import: 100 000 entries and 4 GiB of file bytes.
    pub const TOOL: Self = Self {
        max_entries: 100_000,
        max_bytes: 4 << 30,
    };
}

/// One walk of a host tree: what it counted, which symlinks it declined,
/// and the canonical directories on the current branch.
///
/// A symlink below the root is followed only when its canonical target is
/// inside the canonical root and is not a directory on the current branch.
/// A link that leaves the tree, closes a cycle or dangles is skipped and
/// listed, never followed. The root itself is canonicalized, so naming a
/// symlink as the import path imports its target.
///
/// These are canonical-prefix checks made at traversal time, without
/// fd-relative traversal. They keep an ordinary tree contained and acyclic;
/// they are not a snapshot of the filesystem and not a security boundary
/// against a concurrent writer replacing paths during the walk.
struct Walk {
    root: PathBuf,
    branch: Vec<PathBuf>,
    limits: ImportLimits,
    entries: usize,
    files: usize,
    dirs: usize,
    bytes: u64,
    /// The first [`MAX_LISTED_SKIPS`] declined symlinks, for the report.
    skipped: Vec<String>,
    /// Every declined symlink, listed or not.
    skips: usize,
}

/// How many declined symlinks an import report names; the rest are counted.
pub const MAX_LISTED_SKIPS: usize = 100;

impl Walk {
    fn new(root: PathBuf, limits: ImportLimits) -> Self {
        Self {
            root,
            branch: Vec::new(),
            limits,
            entries: 0,
            files: 0,
            dirs: 0,
            bytes: 0,
            skipped: Vec::new(),
            skips: 0,
        }
    }

    fn relative<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, str> {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
    }

    /// The path to read for one directory entry and its metadata, or `None`
    /// for a symlink this walk declines (recorded in `skipped`).
    fn resolve(&mut self, entry: &Path) -> Result<Option<(PathBuf, fs::Metadata)>> {
        let meta =
            fs::symlink_metadata(entry).with_context(|| format!("stat {}", entry.display()))?;
        if !meta.file_type().is_symlink() {
            return Ok(Some((entry.to_owned(), meta)));
        }
        let reason = match fs::canonicalize(entry) {
            Err(error) => skip_reason(&error),
            Ok(target) if !target.starts_with(&self.root) => "points outside the tree".into(),
            Ok(target) if self.branch.contains(&target) => "would close a cycle".into(),
            Ok(target) => {
                let meta =
                    fs::metadata(&target).with_context(|| format!("stat {}", target.display()))?;
                return Ok(Some((target, meta)));
            }
        };
        self.skips += 1;
        if self.skipped.len() < MAX_LISTED_SKIPS {
            let link = self.relative(entry).into_owned();
            self.skipped.push(format!("{link} ({reason})"));
        }
        Ok(None)
    }

    /// Count one directory entry, the root included, against the limit.
    fn count(&mut self) -> Result<()> {
        self.entries += 1;
        if self.entries > self.limits.max_entries {
            bail!(
                "import exceeds the {}-entry limit; nothing was imported",
                self.limits.max_entries
            );
        }
        Ok(())
    }

    /// The children of one directory sorted by name, hidden ones skipped.
    fn children(&mut self, path: &Path) -> Result<Vec<(PathBuf, PathBuf, fs::Metadata)>> {
        let mut entries: BTreeMap<String, PathBuf> = BTreeMap::new();
        for entry in fs::read_dir(path).with_context(|| format!("read dir {}", path.display()))? {
            let entry = entry?;
            self.count()?;
            let name = entry.file_name().to_string_lossy().to_string();
            // Skip hidden files and common noise.
            if name.starts_with('.') {
                continue;
            }
            entries.insert(name, entry.path());
        }
        let mut children = Vec::new();
        for link in entries.into_values() {
            if let Some((target, meta)) = self.resolve(&link)? {
                children.push((link, target, meta));
            }
        }
        Ok(children)
    }

    /// Read one regular file within the remaining byte budget. A FIFO named
    /// as a file is refused by its metadata before this opens anything.
    fn read(&mut self, path: &Path, meta: &fs::Metadata) -> Result<Vec<u8>> {
        use std::io::Read as _;
        let remaining = self.limits.max_bytes - self.bytes;
        let too_large = || {
            anyhow::anyhow!(
                "import exceeds the {}-byte limit at {}; nothing was imported",
                self.limits.max_bytes,
                path.display()
            )
        };
        if meta.len() > remaining {
            return Err(too_large());
        }
        let file = fs::File::open(path).with_context(|| format!("read {}", path.display()))?;
        let mut bytes = Vec::new();
        file.take(remaining.saturating_add(1))
            .read_to_end(&mut bytes)
            .with_context(|| format!("read {}", path.display()))?;
        if bytes.len() as u64 > remaining {
            return Err(too_large());
        }
        self.bytes += bytes.len() as u64;
        Ok(bytes)
    }

    fn report_skipped(&self, out: &mut Out<'_>) -> Result<()> {
        if self.skips != 0 {
            out.line(format!("Skipped {} symlink(s), not followed:", self.skips))?;
            for link in &self.skipped {
                out.line(format!("  {link}"))?;
            }
            if self.skips > self.skipped.len() {
                out.line(format!(
                    "  ... and {} more, not listed",
                    self.skips - self.skipped.len()
                ))?;
            }
        }
        Ok(())
    }
}

/// Why a symlink whose target cannot be resolved is skipped: a missing
/// target is dangling; any other failure is named, never called missing.
fn skip_reason(error: &std::io::Error) -> std::borrow::Cow<'static, str> {
    match error.kind() {
        std::io::ErrorKind::NotFound => "dangling".into(),
        kind => format!("unreadable ({kind})").into(),
    }
}

fn print_fs_tree(
    link: &Path,
    path: &Path,
    meta: &fs::Metadata,
    prefix: &str,
    child_prefix: &str,
    walk: &mut Walk,
    out: &mut Out<'_>,
) -> Result<()> {
    let name = link.file_name().and_then(|n| n.to_str()).unwrap_or(".");
    if meta.is_file() {
        let size = meta.len();
        walk.bytes += size;
        walk.files += 1;
        let mime = file_capability::infer_media_type(link);
        out.line(format!("{prefix}{name}  ({mime}, {})", human_size(size)))?;
    } else if meta.is_dir() {
        walk.dirs += 1;
        walk.branch.push(path.to_owned());
        let (dirs, files): (Vec<_>, Vec<_>) = walk
            .children(path)?
            .into_iter()
            .partition(|(_, _, meta)| meta.is_dir());
        out.line(format!("{prefix}{name}/"))?;
        let all: Vec<_> = dirs.into_iter().chain(files).collect();
        for (i, (child_link, child_path, child_meta)) in all.iter().enumerate() {
            let last = i == all.len() - 1;
            let connector = if last { "└── " } else { "├── " };
            let continuation = if last { "    " } else { "│   " };
            print_fs_tree(
                child_link,
                child_path,
                child_meta,
                &format!("{child_prefix}{connector}"),
                &format!("{child_prefix}{continuation}"),
                walk,
                out,
            )?;
        }
        walk.branch.pop();
    }
    Ok(())
}

/// Build a Merkle tree from a filesystem path, bottom-up.
/// Returns a Fragment whose root is the top-level entity and whose
/// facts contain the entire tree. `link` names the entry; `path` is what
/// it resolves to.
fn build_tree(
    link: &Path,
    path: &Path,
    meta: &fs::Metadata,
    mime_override: Option<&str>,
    walk: &mut Walk,
) -> Result<Fragment> {
    if meta.is_file() {
        let bytes = walk.read(path, meta)?;
        let mime = mime_override.unwrap_or_else(|| file_capability::infer_media_type(link));
        let name_str = link
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unnamed");

        walk.files += 1;
        let frag = file_capability::stage(bytes, name_str, mime)?;
        Ok(frag)
    } else if meta.is_dir() {
        // Children sorted by name for deterministic ordering.
        let mut children = Fragment::default();
        walk.branch.push(path.to_owned());
        for (child_link, child_path, child_meta) in walk.children(path)? {
            children += build_tree(&child_link, &child_path, &child_meta, None, walk)?;
        }
        walk.branch.pop();

        let dir_name = link.file_name().and_then(|n| n.to_str()).unwrap_or(".");
        let mut directory = Fragment::empty();
        let name_h: TextHandle = directory.put(dir_name.to_string());
        walk.dirs += 1;
        directory += entity! {
            metadata::tag: &KIND_DIRECTORY,
            file::name: name_h,
            file::children*: children
        };
        Ok(directory)
    } else {
        bail!("unsupported file type: {}", path.display());
    }
}

/// The canonical import root and its metadata.
fn import_root(path: &Path) -> Result<(PathBuf, fs::Metadata)> {
    let abs_path =
        fs::canonicalize(path).with_context(|| format!("canonicalize {}", path.display()))?;
    let meta = fs::metadata(&abs_path).with_context(|| format!("stat {}", abs_path.display()))?;
    Ok((abs_path, meta))
}

// ── commands ─────────────────────────────────────────────────────────────

fn cmd_add_dry_run(
    path: &Path,
    tags: &[String],
    limits: ImportLimits,
    out: &mut Out<'_>,
) -> Result<()> {
    let (abs_path, meta) = import_root(path)?;
    let mut walk = Walk::new(abs_path.clone(), limits);
    walk.count()?;
    print_fs_tree(&abs_path, &abs_path, &meta, "", "", &mut walk, out)?;
    out.line("")?;
    out.line(format!(
        "Would import: {} files, {} dirs, {}",
        walk.files,
        walk.dirs,
        human_size(walk.bytes),
    ))?;
    walk.report_skipped(out)?;
    if !tags.is_empty() {
        out.line(format!("Tags: {}", tags.join(", ")))?;
    }
    Ok(())
}

fn cmd_add(
    writer: &mut Authored<'_>,
    collection: Collection<SimpleArchive>,
    path: &Path,
    mime_override: Option<&str>,
    tags: &[String],
    limits: ImportLimits,
    out: &mut Out<'_>,
) -> Result<()> {
    let (abs_path, meta) = import_root(path)?;

    let source = abs_path.to_string_lossy().to_string();

    let mut walk = Walk::new(abs_path.clone(), limits);
    walk.count()?;
    let tree = build_tree(&abs_path, &abs_path, &meta, mime_override, &mut walk)?;
    let root_id = tree.root().expect("tree has a root");
    let root_content = contents_of(tree.facts(), root_id).first().copied();

    // Create import entity, spreading the tree into it.
    let ts = now_tai()?;
    let mut import_frag = Fragment::empty();
    let source_h: TextHandle = import_frag.put(source.clone());
    import_frag += entity! {
        metadata::tag: &KIND_IMPORT,
        file::root: &root_id,
        file::imported_at: ts,
        file::source_path: source_h
    };
    let import_id = import_frag.root().expect("import has an id");
    let mut change = tree;
    change += import_frag;

    // Tags go on the import entity.
    for t in tags {
        change += entity! { ExclusiveId::force_ref(&import_id) @ file::tag: t.as_str() };
    }

    writer
        .commit(collection, change)
        .context("commit Files import")?;
    // Saving never embeds: on 2026-10-06 one save on a gb10 spent 76 minutes
    // embedding the whole backlog. Rows come from `faculties maintain` only.
    ensure_files_after_commit(writer, collection)?;

    if walk.dirs > 0 {
        out.line(format!(
            "Imported {} ({} files, {} dirs, {})",
            abs_path.display(),
            walk.files,
            walk.dirs,
            human_size(walk.bytes),
        ))?;
    } else {
        // Single file — show the content hash.
        let h = root_content.ok_or_else(|| anyhow::anyhow!("missing content handle"))?;
        let hash = handle_hex(h);
        let name = abs_path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let mime = file_capability::normalize_media_type(
            mime_override.unwrap_or_else(|| file_capability::infer_media_type(&abs_path)),
        )?;
        out.line(format!("{}  {}  ({})", hash, name, human_size(walk.bytes)))?;
        if mime.starts_with("image/") {
            out.line(format!("![{name}](files:{hash})"))?;
        }
    }
    walk.report_skipped(out)?;
    out.line(format!("Import: {}", fmt_id(import_id)))?;
    Ok(())
}

fn cmd_fetch(
    writer: &mut Authored<'_>,
    collection: Collection<SimpleArchive>,
    url: &str,
    mime_override: Option<&str>,
    name_override: Option<&str>,
    tags: &[String],
    max_bytes: usize,
    out: &mut Out<'_>,
) -> Result<()> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("playground-files-faculty/0")
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("build http client")?;
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("fetch {url}"))?
        .error_for_status()
        .with_context(|| format!("fetch {url}"))?;

    let header_mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let declared_length = response.content_length();
    use std::io::Read;
    let read_limit = u64::try_from(max_bytes)?
        .checked_add(1)
        .context("max_bytes is too large")?;
    let mut bytes = Vec::new();
    response
        .take(read_limit)
        .read_to_end(&mut bytes)
        .context("read response body")?;
    if bytes.len() > max_bytes {
        // Only limit + 1 bytes were read, so that count is not the size.
        let size = declared_length
            .map(|n| format!("{n} bytes declared"))
            .unwrap_or_else(|| "size not declared".to_owned());
        bail!(
            "response is larger than the {max_bytes}-byte limit ({size}); \
             pass a larger --max-bytes (MCP: max_bytes) to fetch it"
        );
    }

    let guessed_name = name_override.map(str::to_owned).or_else(|| {
        let before_query = url.split('?').next().unwrap_or(url);
        let last = before_query.rsplit('/').next()?.trim();
        if last.is_empty() {
            None
        } else {
            Some(last.to_owned())
        }
    });
    let mime = mime_override
        .map(str::to_owned)
        .or(header_mime)
        .unwrap_or_else(|| {
            guessed_name
                .as_deref()
                .map(|n| file_capability::infer_media_type(Path::new(n)))
                .unwrap_or("application/octet-stream")
                .to_string()
        });
    let fname = guessed_name.unwrap_or_else(|| "fetched".to_string());

    let size = bytes.len();
    let (change, file_id, import_id) = stage_byte_import(bytes.into(), &fname, &mime, tags, url)?;
    let content = contents_of(change.facts(), file_id)
        .first()
        .copied()
        .context("staged file content")?;
    writer
        .commit(collection, change)
        .context("commit fetched file")?;
    ensure_files_after_commit(writer, collection)?;
    out.line(format!(
        "{}  {}  ({})",
        handle_hex(content),
        file_capability::leaf_name(&fname),
        human_size(size as u64)
    ))?;
    if mime.starts_with("image/") {
        out.line(format!(
            "![{}](files:{})",
            file_capability::leaf_name(&fname),
            handle_hex(content)
        ))?;
    }
    out.line(format!("Import: {}", fmt_id(import_id)))
}

pub(crate) fn stage_byte_import(
    bytes: anybytes::Bytes,
    name: &str,
    mime: &str,
    tags: &[String],
    source: &str,
) -> Result<(Fragment, Id, Id)> {
    let mime = file_capability::normalize_media_type(mime)?;
    let mut change = file_capability::stage(bytes, name, &mime)?;
    let file_id = change.root().expect("staged file has a root");
    let import = entity! {
        metadata::tag: &KIND_IMPORT,
        file::root: &file_id,
        file::imported_at: now_tai()?,
        file::source_path: source.to_owned(),
        file::tag*: tags.iter().map(String::as_str),
    };
    let import_id = import.root().expect("import has a root");
    change += import;
    Ok((change, file_id, import_id))
}

/// One row per reading of each file: a file observed with two names or two
/// media types has a row for each (content, name, media type) combination,
/// sorted by name.
fn cmd_list<P: TriblePattern>(
    space: &P,
    reader: &PileSnapshot,
    filter_tags: &[String],
    filter_mime: Option<&str>,
    limit: usize,
) -> Result<String> {
    let mut entries: Vec<(String, String, String, Vec<String>)> = Vec::new();
    let mut truncated = false;

    'files: for (eid, h) in find!(
        (eid: Id, h: FileHandle),
        pattern!(space, [{ ?eid @ metadata::tag: &KIND_FILE, file::content: ?h }])
    ) {
        // Filter by content handle across the file, ancestor directories, and
        // enclosing imports, so a file the filter drops costs no blob fetch.
        let bearers = tag_bearers_of(space, eid);
        if !filter_tags.iter().all(|ft| {
            bearers
                .iter()
                .any(|&bearer| exists!(pattern!(space, [{ bearer @ file::tag: ft.as_str() }])))
        }) {
            continue;
        }
        // Once at the row cap with no non-empty MIME filter, every tag-matching
        // file yields at least one row (`or_absent` supplies "?"), so confirm
        // truncation without reading its media-type, name, or tag blobs.
        if limit > 0 && entries.len() >= limit && filter_mime.is_none_or(str::is_empty) {
            truncated = true;
            break;
        }
        let mimes: Vec<String> = or_absent(media_types_of(space, reader, eid)?, "?")
            .into_iter()
            .filter(|mime| filter_mime.is_none_or(|prefix| mime.starts_with(prefix)))
            .collect();
        if mimes.is_empty() {
            continue;
        }
        if limit > 0 && entries.len() >= limit {
            truncated = true;
            break;
        }
        let names = or_absent(names_of(space, reader, eid)?, "?");
        let tags = tags_of_bearers(space, reader, &bearers, filter_tags);

        let hash = handle_hex(h);
        for mime in &mimes {
            for name in &names {
                if limit > 0 && entries.len() >= limit {
                    truncated = true;
                    break 'files;
                }
                entries.push((hash.clone(), name.clone(), mime.clone(), tags.clone()));
            }
        }
    }

    entries.sort_by(|a, b| a.1.cmp(&b.1));

    if entries.is_empty() {
        return Ok("(no files)\n".to_owned());
    }

    let mut output = String::new();
    for (hash, fname, mime, tags) in &entries {
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", tags.join(", "))
        };
        writeln!(output, "{}  {}  {}{}", hash, fname, mime, tag_str)?;
    }
    if truncated {
        writeln!(
            output,
            "(showing first {} matching file row(s); more exist — filter by tags/mime or pass limit=0 for all)",
            entries.len()
        )?;
    }

    Ok(output)
}

/// Every kind the entity was observed with, each with every value observed
/// for its fields: one line per hash, name, media type, root, time and
/// source. A file with several contents labels each size with its hash.
fn cmd_show<P: TriblePattern>(space: &P, reader: &PileSnapshot, id: &str) -> Result<String> {
    let eid = file_capability::resolve_selector(space, id)?;
    let mut output = String::new();
    let mut kinds = 0;

    if is_file(space, eid) {
        kinds += 1;
        let contents = contents_of(space, eid);
        let mut sizes = Vec::with_capacity(contents.len());
        for &h in &contents {
            let bytes = reader
                .get::<anybytes::Bytes, _>(h)
                .context("read selected file size")?;
            sizes.push(human_size(bytes.len() as u64));
        }
        writeln!(output, "Type:     file")?;
        for hash in or_absent(contents.iter().map(|h| handle_hex(*h)).collect(), "?") {
            writeln!(output, "Hash:     {hash}")?;
        }
        writeln!(output, "Entity:   {}", fmt_id(eid))?;
        for name in or_absent(names_of(space, reader, eid)?, "?") {
            writeln!(output, "Name:     {name}")?;
        }
        for mime in or_absent(media_types_of(space, reader, eid)?, "?") {
            writeln!(output, "MIME:     {mime}")?;
        }
        match sizes.as_slice() {
            [] => writeln!(output, "Size:     ?")?,
            [size] => writeln!(output, "Size:     {size}")?,
            _ => {
                for (h, size) in contents.iter().zip(&sizes) {
                    writeln!(output, "Size:     {size}  ({})", handle_hex(*h))?;
                }
            }
        }
    }
    if is_directory(space, eid) {
        kinds += 1;
        let children = children_of(space, eid);
        writeln!(output, "Type:     directory")?;
        writeln!(output, "Entity:   {}", fmt_id(eid))?;
        for name in or_absent(names_of(space, reader, eid)?, "?") {
            writeln!(output, "Name:     {name}")?;
        }
        writeln!(output, "Children: {}", children.len())?;
    }
    if is_import(space, eid) {
        kinds += 1;
        let sources = source_paths_of(space, reader, eid)?;
        writeln!(output, "Type:     import")?;
        writeln!(output, "Entity:   {}", fmt_id(eid))?;
        for root in roots_of(space, eid) {
            writeln!(output, "Root:     {}", fmt_id(root))?;
        }
        for t in imported_at_of(space, eid) {
            writeln!(output, "Imported: {}", format_date(t))?;
        }
        for s in sources {
            writeln!(output, "Source:   {s}")?;
        }
    }
    if kinds == 0 {
        bail!("unknown entity kind for '{id}'");
    }

    let tags = tags_of(space, reader, eid, &[]);
    if !tags.is_empty() {
        writeln!(output, "Tags:     {}", tags.join(", "))?;
    }

    Ok(output)
}

/// An extraction being planned: the writes in order, the entity that claimed
/// each path, and the directories on the branch being walked.
#[derive(Default)]
struct ExtractionPlan {
    writes: Vec<(PathBuf, Option<anybytes::Bytes>)>,
    claimed: BTreeMap<PathBuf, Id>,
    branch: Vec<Id>,
}

/// Plan the writes that put `id` at `dest`. A child named twice is written
/// under each name. A filesystem holds one thing per path and no cycles, so
/// two entities under one path, a file with several contents and a directory
/// that contains itself are answered with what to extract instead; nothing is
/// written until the whole plan stands.
fn extract_tree<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    id: Id,
    dest: &Path,
    plan: &mut ExtractionPlan,
) -> Result<()> {
    match plan.claimed.insert(dest.to_owned(), id) {
        Some(previous) if previous == id => return Ok(()),
        Some(previous) => bail!(
            "cannot extract: {} and {} are both {}; extract each by its id",
            fmt_id(previous),
            fmt_id(id),
            dest.display()
        ),
        None => {}
    }
    if is_file(space, id) {
        let h = one_content(space, id)?;
        let bytes: anybytes::Bytes = reader
            .get::<anybytes::Bytes, _>(h)
            .context("get extracted file blob")?;
        plan.writes.push((dest.to_owned(), Some(bytes)));
    } else if is_directory(space, id) {
        if plan.branch.contains(&id) {
            bail!(
                "cannot extract: the directory graph has a cycle through {}; extract a subtree that avoids it",
                fmt_id(id)
            );
        }
        plan.writes.push((dest.to_owned(), None));
        plan.branch.push(id);
        for cid in children_of(space, id) {
            for name in names_or_id(space, reader, cid)? {
                let cname = file_capability::leaf_name(&name);
                extract_tree(space, reader, cid, &dest.join(&cname), plan)?;
            }
        }
        plan.branch.pop();
    } else {
        bail!("unknown entity kind during extraction");
    }
    Ok(())
}

fn cmd_tag<P: TriblePattern>(
    writer: &mut Authored<'_>,
    runtime: &tokio::runtime::Runtime,
    collection: Collection<SimpleArchive>,
    space: &P,
    reader: &FacultySnapshot,
    id: &str,
    tag_name: &str,
    out: &mut Out<'_>,
) -> Result<()> {
    let eid = file_capability::resolve_selector(space, id)?;

    if exists!(pattern!(space, [{ eid @ file::tag: tag_name }])) {
        out.line(format!("Tag '{tag_name}' already present."))?;
        return Ok(());
    }

    let name = runtime.block_on(read(writer.store(), reader, |reader| {
        Ok(display(names_of(space, reader, eid)?, &fmt_id(eid)))
    }))?;
    let change = entity! { ExclusiveId::force_ref(&eid) @ file::tag: tag_name };
    writer
        .commit(collection, change)
        .context("commit Files tag")?;
    ensure_files_after_commit(writer, collection)?;

    out.line(format!("Tagged {name} with '{tag_name}'"))?;
    Ok(())
}

/// The readings of [`cmd_list`] whose name, media type or tags contain the
/// query.
fn search_hits<P: TriblePattern>(
    space: &P,
    reader: &PileSnapshot,
    query: &str,
) -> Result<Vec<SearchHit>> {
    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (eid, h) in find!(
        (eid: Id, h: FileHandle),
        pattern!(space, [{ ?eid @ metadata::tag: &KIND_FILE, file::content: ?h }])
    ) {
        let names = or_absent(names_of(space, reader, eid)?, "?");
        let mimes = or_absent(media_types_of(space, reader, eid)?, "?");
        let bearers = tag_bearers_of(space, eid);
        let tags = texts(
            reader,
            tag_handles_of(space, &bearers),
            "read file search tag",
        )?;
        let tag_match = tags.iter().any(|t| t.to_lowercase().contains(&needle));
        for mime in &mimes {
            for name in &names {
                if (name.to_lowercase().contains(&needle)
                    || mime.to_lowercase().contains(&needle)
                    || tag_match)
                    && seen.insert((eid, h, name.clone(), mime.clone(), tags.clone()))
                {
                    let content = handle_hex(h);
                    hits.push(SearchHit {
                        holder: fmt_id(eid),
                        open: crate::search::OpenTarget::Files {
                            id: content.clone(),
                        },
                        content,
                        name: name.clone(),
                        media_type: mime.clone(),
                        tags: tags.clone(),
                    });
                }
            }
        }
    }
    hits.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.holder.cmp(&b.holder))
            .then(a.content.cmp(&b.content))
            .then(a.media_type.cmp(&b.media_type))
            .then(a.tags.cmp(&b.tags))
    });
    Ok(hits)
}

fn render_search(query: &str, hits: &[SearchHit]) -> Result<String> {
    if hits.is_empty() {
        return Ok(format!("No files matching '{query}'\n"));
    }
    let mut output = String::new();
    for hit in hits {
        let tag_str = if hit.tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", hit.tags.join(", "))
        };
        writeln!(
            output,
            "{}  {}  {}{}",
            hit.content, hit.name, hit.media_type, tag_str
        )?;
    }
    Ok(output)
}

/// One row per (time, source) reading of each import, newest first. A time
/// or source never observed (or not decodable) reads as "?".
fn cmd_imports<P: TriblePattern>(space: &P, reader: &PileSnapshot) -> Result<String> {
    let mut imports: Vec<(i128, Id, Option<String>, Vec<String>)> = Vec::new();

    for (eid,) in find!(
        (eid: Id),
        pattern!(space, [{ ?eid @ metadata::tag: &KIND_IMPORT }])
    ) {
        let mut times = imported_at_of(space, eid);
        if times.is_empty() {
            times.push(0);
        }
        let mut sources: Vec<Option<String>> = source_paths_of(space, reader, eid)?
            .into_iter()
            .map(Some)
            .collect();
        if sources.is_empty() {
            sources.push(None);
        }
        let tags = tags_of(space, reader, eid, &[]);
        for ts in &times {
            for src in &sources {
                imports.push((*ts, eid, src.clone(), tags.clone()));
            }
        }
    }

    imports.sort_by(|a, b| b.0.cmp(&a.0));

    if imports.is_empty() {
        return Ok("(no imports)\n".to_owned());
    }

    let mut output = String::new();
    for (ts, eid, src, tags) in &imports {
        let date = if *ts > 0 {
            format_date(*ts)
        } else {
            "?".into()
        };
        let src_str = src.as_deref().unwrap_or("?");
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", tags.join(", "))
        };
        writeln!(
            output,
            "{}  {}  {}{}",
            &fmt_id(*eid)[..12],
            date,
            src_str,
            tag_str
        )?;
    }

    Ok(output)
}

/// The tree under a node, or under every root of an import, one after
/// another.
fn cmd_tree<P: TriblePattern>(
    space: &P,
    reader: &PileSnapshot,
    id: &str,
    max_depth: Option<usize>,
) -> Result<String> {
    let eid = file_capability::resolve_selector(space, id)?;

    // If it's an import, follow to its roots.
    let roots = if is_import(space, eid) {
        let roots = roots_of(space, eid);
        anyhow::ensure!(!roots.is_empty(), "import has no root");
        roots
    } else {
        vec![eid]
    };

    let mut output = String::new();
    for root in roots {
        let name = display(names_of(space, reader, root)?, &fmt_id(root));
        print_tree(
            space,
            reader,
            root,
            &name,
            "",
            "",
            max_depth,
            &mut Vec::new(),
            &mut output,
        )?;
    }
    Ok(output)
}

/// Print `id` under `name`. A child named twice is listed under each name; a
/// directory already on `branch` (the directories above it) is a cycle, shown
/// once and not followed. The depth is the branch's length.
#[allow(clippy::too_many_arguments)]
fn print_tree<P: TriblePattern, R: BlobStoreGet>(
    space: &P,
    reader: &R,
    id: Id,
    name: &str,
    prefix: &str,
    child_prefix: &str,
    max_depth: Option<usize>,
    branch: &mut Vec<Id>,
    output: &mut String,
) -> Result<()> {
    if is_file(space, id) {
        let mime = display(media_types_of(space, reader, id)?, "?");
        let size_str = display(
            sizes_of(space, reader, id, "read displayed file size")?,
            "?",
        );
        writeln!(output, "{prefix}{name}  ({mime}, {size_str})")?;
    } else if is_directory(space, id) {
        if branch.contains(&id) {
            writeln!(output, "{prefix}{name}/  (cycle)")?;
            return Ok(());
        }
        let children = children_of(space, id);
        if max_depth.is_some_and(|d| branch.len() >= d) {
            writeln!(output, "{prefix}{name}/  ({} children)", children.len())?;
            return Ok(());
        }
        writeln!(output, "{prefix}{name}/")?;
        let mut dirs: Vec<(String, Id)> = Vec::new();
        let mut files: Vec<(String, Id)> = Vec::new();
        for &cid in &children {
            let is_dir = is_directory(space, cid);
            for cname in names_or_id(space, reader, cid)? {
                if is_dir {
                    dirs.push((cname, cid));
                } else {
                    files.push((cname, cid));
                }
            }
        }
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let all: Vec<(String, Id)> = dirs.into_iter().chain(files).collect();
        branch.push(id);
        for (i, (cname, cid)) in all.iter().enumerate() {
            let last = i == all.len() - 1;
            let connector = if last { "└── " } else { "├── " };
            let continuation = if last { "    " } else { "│   " };
            print_tree(
                space,
                reader,
                *cid,
                cname,
                &format!("{child_prefix}{connector}"),
                &format!("{child_prefix}{continuation}"),
                max_depth,
                branch,
                output,
            )?;
        }
        branch.pop();
    } else {
        writeln!(output, "{prefix}{name}  (unknown)")?;
    }
    Ok(())
}

fn cmd_diff<P: TriblePattern>(
    space: &P,
    reader: &PileSnapshot,
    left_id: &str,
    right_id: &str,
) -> Result<String> {
    let left = selected_target(space, left_id)?;
    let right = selected_target(space, right_id)?;

    if left == right {
        return Ok("Identical (same entity).\n".to_owned());
    }

    let mut diff = Diff {
        space,
        reader,
        stats: DiffStats::default(),
        output: String::new(),
        branch: Vec::new(),
    };
    let left_name = display(names_of(space, reader, left)?, "?");
    let right_name = display(names_of(space, reader, right)?, "?");
    diff.tree(left, right, &left_name, &right_name, "")?;
    let Diff {
        stats, mut output, ..
    } = diff;

    if stats.is_empty() {
        writeln!(output, "No differences.")?;
    } else {
        writeln!(
            output,
            "\n{} added, {} removed, {} modified",
            stats.added, stats.removed, stats.modified,
        )?;
    }
    Ok(output)
}

#[derive(Default)]
struct DiffStats {
    added: usize,
    removed: usize,
    modified: usize,
}

impl DiffStats {
    fn is_empty(&self) -> bool {
        self.added == 0 && self.removed == 0 && self.modified == 0
    }
}

/// A diff being written. Directories are compared child by child under each
/// name a child was observed with: a name held by exactly one child on each
/// side compares those two; otherwise every child on only one side of that
/// name is added or removed and the children on both sides are unchanged.
/// `branch` holds the directories being compared above the current one, so a
/// cycle is listed once and not followed.
struct Diff<'a, P, R> {
    space: &'a P,
    reader: &'a R,
    stats: DiffStats,
    output: String,
    branch: Vec<Id>,
}

impl<P: TriblePattern, R: BlobStoreGet> Diff<'_, P, R> {
    fn tree(
        &mut self,
        left: Id,
        right: Id,
        left_name: &str,
        right_name: &str,
        path: &str,
    ) -> Result<()> {
        // Merkle shortcut: same id means identical subtree.
        if left == right {
            return Ok(());
        }

        let left_is_dir = is_directory(self.space, left);
        let right_is_dir = is_directory(self.space, right);

        // Both files — content changed.
        if !left_is_dir && !right_is_dir {
            let lsize = self.size(left)?;
            let rsize = self.size(right)?;
            writeln!(self.output, "  ~ {path}{left_name}  ({lsize} → {rsize})")?;
            self.stats.modified += 1;
            return Ok(());
        }

        // Type mismatch: show as remove + add.
        if left_is_dir != right_is_dir {
            self.one('-', left, left_name, path)?;
            self.one('+', right, right_name, path)?;
            return Ok(());
        }

        // Both directories — diff children by name.
        if self.branch.contains(&left) || self.branch.contains(&right) {
            return Ok(());
        }
        let left_children = self.named_children(left)?;
        let right_children = self.named_children(right)?;
        let sub = format!("{path}{left_name}/");

        self.branch.extend([left, right]);
        let mut li = left_children.iter().peekable();
        let mut ri = right_children.iter().peekable();

        // Merge-join on name (BTreeMap is sorted).
        loop {
            let order = match (li.peek(), ri.peek()) {
                (None, None) => break,
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some((lname, _)), Some((rname, _))) => lname.cmp(rname),
            };
            match order {
                std::cmp::Ordering::Less => {
                    let (name, ids) = li.next().expect("peeked");
                    for id in ids {
                        self.one('-', *id, name, &sub)?;
                    }
                }
                std::cmp::Ordering::Greater => {
                    let (name, ids) = ri.next().expect("peeked");
                    for id in ids {
                        self.one('+', *id, name, &sub)?;
                    }
                }
                std::cmp::Ordering::Equal => {
                    let (name, lids) = li.next().expect("peeked");
                    let (_, rids) = ri.next().expect("peeked");
                    if lids.len() == 1 && rids.len() == 1 {
                        let lid = *lids.first().expect("one child");
                        let rid = *rids.first().expect("one child");
                        self.tree(lid, rid, name, name, &sub)?;
                    } else {
                        for id in lids.difference(rids) {
                            self.one('-', *id, name, &sub)?;
                        }
                        for id in rids.difference(lids) {
                            self.one('+', *id, name, &sub)?;
                        }
                    }
                }
            }
        }
        self.branch.truncate(self.branch.len() - 2);
        Ok(())
    }

    /// Every child of a directory under each of its names (its id when it
    /// has none).
    fn named_children(&self, id: Id) -> Result<BTreeMap<String, std::collections::BTreeSet<Id>>> {
        let mut map: BTreeMap<String, std::collections::BTreeSet<Id>> = BTreeMap::new();
        for cid in children_of(self.space, id) {
            for name in names_or_id(self.space, self.reader, cid)? {
                map.entry(name).or_default().insert(cid);
            }
        }
        Ok(map)
    }

    fn size(&self, id: Id) -> Result<String> {
        Ok(display(
            sizes_of(self.space, self.reader, id, "read compared file size")?,
            "0 B",
        ))
    }

    /// List `id` and everything under it as added (`+`) or removed (`-`).
    fn one(&mut self, sign: char, id: Id, name: &str, path: &str) -> Result<()> {
        if sign == '+' {
            self.stats.added += 1;
        } else {
            self.stats.removed += 1;
        }
        if is_directory(self.space, id) {
            writeln!(self.output, "  {sign} {path}{name}/")?;
            if self.branch.contains(&id) {
                return Ok(());
            }
            let sub = format!("{path}{name}/");
            self.branch.push(id);
            for cid in children_of(self.space, id) {
                for cname in names_or_id(self.space, self.reader, cid)? {
                    self.one(sign, cid, &cname, &sub)?;
                }
            }
            self.branch.pop();
        } else {
            let size = self.size(id)?;
            writeln!(self.output, "  {sign} {path}{name}  ({size})")?;
        }
        Ok(())
    }
}

// ── main ─────────────────────────────────────────────────────────────────

/// The Files content the WeMM index reads.
#[cfg(feature = "wemm")]
fn content_attributes() -> [Id; 1] {
    [file::content.id()]
}

/// Every content whose cosine is at least `floor`, with every entity that
/// holds it under `file::content` and carries every one of `tags`: one query
/// over the index's cosines and the Files facts. A mail attachment saved three
/// times is three holders of one content and one hit.
#[cfg(feature = "wemm")]
fn similar_contents<P: TriblePattern>(
    space: &P,
    cosines: &ReconstructedCosines,
    floor: f64,
    tags: &[Inline<inlineencodings::Handle<blobencodings::UTF8String>>],
) -> BTreeMap<FileHandle, std::collections::BTreeSet<Id>> {
    let mut holders: BTreeMap<FileHandle, std::collections::BTreeSet<Id>> = BTreeMap::new();
    for (content, holder) in find!(
        (content: FileHandle, holder: Id),
        and!(
            cosines.similar_to::<inlineencodings::Handle<blobencodings::RawBytes>>(content, floor),
            pattern!(space, [{ ?holder @ file::content: ?content }]),
        )
    ) {
        if !tags.is_empty()
            && !bearers_carry_all_tag_handles(space, &tag_bearers_of(space, holder), tags)
        {
            continue;
        }
        holders.entry(content).or_default().insert(holder);
    }
    holders
}

/// `files similar`: Files contents ranked by WeMM cosine to a text query, or
/// to a stored file's content read the way the index reads it (an image
/// whole, the text of text, HTML or a PDF). The cosine is reconstructed from
/// NVFP4 rows and is not a calibrated relevance; the ranking and the limit are
/// presentation of the `find!` answer, and a file query leaves out its own
/// content.
#[cfg(feature = "wemm")]
fn cmd_similar<P: TriblePattern>(
    store: &mut FacultyStore,
    collection: Collection<SimpleArchive>,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    space: &P,
    snapshot: &FacultySnapshot,
    scorer: crate::wemm::Scorer<'_>,
    options: &SimilarityOptions<'_>,
    out: &mut Out<'_>,
) -> Result<()> {
    use crate::wemm::Query;

    let reader = AcquiringReader::new(snapshot.clone(), runtime.clone());
    // A tag is asked of the holders by its text's content handle.
    let tags: Vec<Inline<inlineencodings::Handle<blobencodings::UTF8String>>> = options
        .tags
        .iter()
        .map(|tag| tag.clone().to_blob().get_handle())
        .collect();
    let attributes = content_attributes();
    let (scores, own, label) = match (options.text, options.id) {
        (Some(text), None) => (
            scorer.cosines(store, collection, &attributes, runtime, Query::Text(text))?,
            None,
            format!("{text:?}"),
        ),
        (None, Some(selector)) => {
            let (entity, content) = query_content(space, selector)?;
            let name = display(names_of(space, &reader, entity)?, "?");
            (
                scorer.cosines(
                    store,
                    collection,
                    &attributes,
                    runtime,
                    Query::Content(content),
                )?,
                Some(content),
                name,
            )
        }
        _ => bail!("give a file id/hash, or --text \"a query\""),
    };
    scores.require_rows("Files")?;
    let cosines = &scores.cosines;
    let holders = similar_contents(
        space,
        cosines,
        options.floor.unwrap_or(f64::NEG_INFINITY),
        &tags,
    );
    let mut hits: Vec<(f64, FileHandle)> = holders
        .keys()
        .filter(|content| Some(**content) != own)
        .map(|content| {
            let cosine = cosines
                .cosine(content)
                .expect("a joined content has a score");
            (cosine, *content)
        })
        .collect();
    hits.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let total = hits.len();
    let take_count = if options.limit == 0 {
        total
    } else {
        options.limit.min(total)
    };
    hits.truncate(take_count);
    let partial = scores.partial_note("Files");
    if hits.is_empty() {
        out.line(format!("no files similar to {label}"))?;
        if let Some(note) = partial {
            out.line(note)?;
        }
        return Ok(());
    }
    out.line(format!(
        "Similar to {label} (WeMM reconstructed cosine, not a calibrated relevance):"
    ))?;
    for (cos, content) in hits {
        let held = &holders[&content];
        let eid = *held.first().expect("every hit has a holder");
        let name = display(names_of(space, &reader, eid)?, "?");
        let mime = display(media_types_of(space, &reader, eid)?, "?");
        let hash = handle_hex(content);
        let tags = tags_of(space, &reader, eid, &[]);
        let tagstr = if tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", tags.join(", "))
        };
        let others = if held.len() > 1 {
            format!("  (+{} more holding it)", held.len() - 1)
        } else {
            String::new()
        };
        out.line(format!(
            "  {cos:.3}  {name}  ({mime})  {hash}{tagstr}{others}"
        ))?;
    }
    if take_count < total {
        out.line(format!(
            "(showing {take_count} of {total} similar hit(s); pass a larger limit or limit=0 for all)"
        ))?;
    }
    if let Some(note) = partial {
        out.line(note)?;
    }
    Ok(())
}

/// The entity a `files similar <id>` selector names and the one content it
/// holds: what the query asks about.
#[cfg(feature = "wemm")]
fn query_content<P: TriblePattern>(space: &P, selector: &str) -> Result<(Id, FileHandle)> {
    let entity = file_capability::resolve_selector(space, selector)?;
    anyhow::ensure!(
        !contents_of(space, entity).is_empty(),
        "that entity has no content; query with --text instead"
    );
    Ok((entity, one_content(space, entity)?))
}

/// A configured Files capability. Constructing it performs no I/O; each operation
/// observes one fresh maintained collection view through its storage handle.
#[derive(Clone, Debug)]
pub struct Files {
    storage: Storage,
}

#[derive(Clone, Debug)]
pub struct Export {
    pub bytes: anybytes::Bytes,
    pub content: FileHandle,
}

impl Export {
    pub fn uri(&self) -> String {
        format!("files:{}", handle_hex(self.content))
    }
}

#[derive(Clone, Debug)]
pub struct StoredView {
    pub bytes: anybytes::Bytes,
    pub mime_type: String,
}

/// A fully acquired extraction plan. No filesystem write occurs while payload
/// acquisition may retry. Paths are explicit; stdout conventions do not exist here.
#[derive(Debug)]
pub struct Extraction {
    pub destination: PathBuf,
    writes: Vec<(PathBuf, Option<anybytes::Bytes>)>,
}

impl Extraction {
    pub fn write(self) -> Result<()> {
        for (path, bytes) in self.writes {
            match bytes {
                Some(bytes) => fs::write(&path, bytes.as_ref())
                    .with_context(|| format!("write {}", path.display()))?,
                None => fs::create_dir_all(&path)
                    .with_context(|| format!("mkdir {}", path.display()))?,
            }
        }
        Ok(())
    }
}

pub struct FetchOptions<'a> {
    pub url: &'a str,
    pub mime: Option<&'a str>,
    pub name: Option<&'a str>,
    pub tags: &'a [String],
    pub max_bytes: usize,
}

pub struct SimilarityOptions<'a> {
    pub id: Option<&'a str>,
    pub text: Option<&'a str>,
    /// Only contents whose reconstructed cosine is at least this, in [-1, 1].
    /// No threshold is calibrated across modalities; none ranks every content.
    pub floor: Option<f64>,
    pub limit: usize,
    pub tags: &'a [String],
}

impl SimilarityOptions<'_> {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.id.is_some() ^ self.text.is_some(),
            "provide exactly one of id or text"
        );
        if let Some(floor) = self.floor {
            anyhow::ensure!(
                floor.is_finite() && (-1.0..=1.0).contains(&floor),
                "floor must be a cosine between -1 and 1"
            );
        }
        Ok(())
    }
}

/// What [`Files::publish`] did once its commit was appended.
#[derive(Debug)]
pub enum Published {
    /// Committed, and the derived views were ensured.
    Current(Commit),
    /// Committed; ensuring the derived views failed with `upkeep`. The facts
    /// stand and readers fall back to them until maintenance catches up.
    Lagging {
        commit: Commit,
        upkeep: anyhow::Error,
    },
    /// Committed; closing the store afterwards failed with `close` (a
    /// one-shot [`Storage`] closes it when the operation ends). The commit
    /// was appended, but its durability is not established.
    Unconfirmed {
        commit: Commit,
        close: anyhow::Error,
    },
}

impl Published {
    pub fn commit(&self) -> Commit {
        match self {
            Self::Current(commit)
            | Self::Lagging { commit, .. }
            | Self::Unconfirmed { commit, .. } => *commit,
        }
    }
}

/// Test-only fault injection for [`Files::publish`], per thread: the next
/// publish on this thread fails at the armed point.
#[cfg(test)]
pub(crate) mod publish_fault {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum Fault {
        BeforeCommit,
        AfterCommit,
        /// The store's close after a successful commit.
        Close,
    }

    thread_local! {
        static ARMED: Cell<Option<Fault>> = const { Cell::new(None) };
    }

    pub(crate) fn arm(fault: Fault) {
        ARMED.with(|armed| armed.set(Some(fault)));
    }

    pub(crate) fn take(fault: Fault) -> bool {
        ARMED.with(|armed| {
            let hit = armed.get() == Some(fault);
            if hit {
                armed.set(None);
            }
            hit
        })
    }
}

impl Files {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }

    pub fn with_storage(storage: Storage) -> Self {
        Self { storage }
    }

    /// Original payload only: neither MIME nor filename is needed for export.
    pub fn get(&self, id: &str) -> Result<Noted<Export>> {
        with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            load_export(store, rt, facts, snapshot, id)
        })
    }

    pub fn view(
        &self,
        id: &str,
        options: &super::presentation::ViewOptions,
    ) -> Result<Noted<crate::out::Part>> {
        options.validate()?;
        let selected = with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            load_view(store, rt, facts, snapshot, id)
        })?;
        let notes = selected.notes;
        let selected = selected.value;
        Ok(Noted {
            value: super::presentation::present(selected.bytes, &selected.mime_type, options)?,
            notes,
        })
    }

    pub fn extract(&self, id: &str, destination: Option<&Path>) -> Result<Noted<Extraction>> {
        with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            prepare_extraction(store, rt, facts, snapshot, id, destination)
        })
    }

    pub fn add_path(
        &self,
        path: &Path,
        mime: Option<&str>,
        tags: &[String],
        dry_run: bool,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.add_path_within(path, mime, tags, dry_run, ImportLimits::UNBOUNDED, out)
    }

    /// [`Self::add_path`] within explicit bounds, checked before the commit.
    pub fn add_path_within(
        &self,
        path: &Path,
        mime: Option<&str>,
        tags: &[String],
        dry_run: bool,
        limits: ImportLimits,
        out: &mut Out<'_>,
    ) -> Result<()> {
        if dry_run {
            return cmd_add_dry_run(path, tags, limits, out);
        }
        with_files_access(&self.storage, true, |writer, collection, _| {
            cmd_add(writer, collection, path, mime, tags, limits, out)
        })
    }

    /// Import resident bytes without manufacturing a temporary filesystem path.
    /// Returns the intrinsic file id; import provenance is exhaust of publication.
    pub fn add_bytes(
        &self,
        bytes: anybytes::Bytes,
        name: &str,
        mime: &str,
        tags: &[String],
    ) -> Result<Id> {
        let (change, file_id, _) = stage_byte_import(bytes, name, mime, tags, "resident bytes")?;
        with_files_access(&self.storage, true, |writer, collection, _| {
            writer
                .commit(collection, change)
                .context("commit Files byte import")?;
            ensure_files_after_commit(writer, collection)?;
            Ok(file_id)
        })
    }

    /// Prove that this process may publish to the selected Files collection,
    /// before an outbound side effect that must not be repeated (a paid image
    /// generation). The check publishes no Files commit.
    pub fn preflight_write(&self) -> Result<()> {
        with_files_access(&self.storage, true, |writer, collection, runtime| {
            writer.preflight_command(collection, "Files", "files", runtime)
        })
    }

    /// Publish one complete, self-contained fragment (a [`file_capability::stage`]d
    /// file composed with whatever describes it) as exactly one commit to the
    /// selected Files collection, then ensure its derived views. Workspace
    /// routes are honoured; the fragment is the ownership unit, so its blobs
    /// travel with it.
    ///
    /// `Err` means no commit was appended. Once the commit is appended the
    /// result is `Ok`, whatever fails afterwards: [`Published::Lagging`] says
    /// the upkeep of the derived views failed, which readers survive by
    /// reading the raw facts until maintenance catches up, and
    /// [`Published::Unconfirmed`] says closing the store failed, so the
    /// commit's durability is not established.
    pub fn publish(&self, fragment: Fragment) -> Result<Published> {
        let mut appended = None;
        let result = with_files_access(&self.storage, true, |writer, collection, runtime| {
            writer.preflight_command(collection, "Files", "files", runtime)?;
            #[cfg(test)]
            if publish_fault::take(publish_fault::Fault::BeforeCommit) {
                anyhow::bail!("injected Files commit failure");
            }
            let commit = writer
                .commit(collection, fragment)
                .context("commit Files fragment")?;
            appended = Some(commit);
            let upkeep = ensure_files_after_commit(writer, collection);
            #[cfg(test)]
            let upkeep = if publish_fault::take(publish_fault::Fault::AfterCommit) {
                Err(anyhow::anyhow!("injected Files upkeep failure"))
            } else {
                upkeep
            };
            Ok(match upkeep {
                Ok(()) => Published::Current(commit),
                Err(upkeep) => Published::Lagging { commit, upkeep },
            })
        });
        #[cfg(test)]
        let result = match result {
            Ok(_) if publish_fault::take(publish_fault::Fault::Close) => {
                Err(anyhow::anyhow!("injected Files store close failure"))
            }
            result => result,
        };
        // Nothing in the callback fails after the commit, so an error with a
        // commit appended came from closing the store.
        match (result, appended) {
            (Ok(published), _) => Ok(published),
            (Err(close), Some(commit)) => Ok(Published::Unconfirmed { commit, close }),
            (Err(error), None) => Err(error),
        }
    }

    pub fn list(&self, tags: &[String], mime: Option<&str>) -> Result<Noted<String>> {
        self.list_limited(tags, mime, 0)
    }

    pub fn list_limited(
        &self,
        tags: &[String],
        mime: Option<&str>,
        limit: usize,
    ) -> Result<Noted<String>> {
        with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            rt.block_on(read(store, snapshot, |reader| {
                cmd_list(facts, reader, tags, mime, limit)
            }))
        })
    }

    pub fn show(&self, id: &str) -> Result<Noted<String>> {
        with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            rt.block_on(read(store, snapshot, |reader| cmd_show(facts, reader, id)))
        })
    }

    /// A tag is one more fact beside the file, so it is written over what is
    /// here.
    pub fn tag(&self, id: &str, name: &str, out: &mut Out<'_>) -> Result<()> {
        let tagged = with_files_view_noted(
            &self.storage,
            |store, collection, signer, facts, snapshot, rt| {
                self.storage
                    .open_collection_write_as(store, DEFAULT_SCOPE_ID, &signer.id(), rt)?;
                cmd_tag(
                    &mut Authored::for_storage(store, signer, &self.storage),
                    rt,
                    collection,
                    facts,
                    snapshot,
                    id,
                    name,
                    out,
                )
            },
        )?;
        out.notes(&tagged.notes)
    }

    pub fn fetch(&self, options: &FetchOptions<'_>, out: &mut Out<'_>) -> Result<()> {
        anyhow::ensure!(options.max_bytes > 0, "max_bytes must be positive");
        with_files_access(&self.storage, true, |writer, collection, _| {
            cmd_fetch(
                writer,
                collection,
                options.url,
                options.mime,
                options.name,
                options.tags,
                options.max_bytes,
                out,
            )
        })
    }

    /// The faculty's own search reads what is here. [`Self::search_hits`],
    /// one source of the cross-faculty search, refuses a partial read as
    /// the other sources there do.
    pub fn search(&self, query: &str) -> Result<Noted<String>> {
        let hits = with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            rt.block_on(read(store, snapshot, |reader| {
                search_hits(facts, reader, query)
            }))
        })?;
        let notes = hits.notes;
        Ok(Noted {
            value: render_search(query, &hits.value)?,
            notes,
        })
    }

    pub fn search_hits(&self, query: &str) -> Result<crate::search::SourceRead<SearchHit>> {
        with_files_view(
            &self.storage,
            |store, collection, _, facts, snapshot, rt| {
                let hits = rt.block_on(read(store, snapshot, |reader| {
                    search_hits(facts, reader, query)
                }))?;
                Ok(crate::search::SourceRead {
                    collection: collection.handle(),
                    hits,
                })
            },
        )
    }

    /// Rank stored files by meaning (see [`cmd_similar`]) under the WeMM
    /// model the environment names. The query, a `--text` or a stored file's
    /// content (`id`), is embedded by the resident maintainer
    /// (`crate::wemm::resident`), so this process binds no model: a file
    /// query names its content's handle, and the maintainer reads the bytes
    /// from the pile.
    #[cfg(feature = "wemm")]
    pub fn similar(&self, options: &SimilarityOptions<'_>, out: &mut Out<'_>) -> Result<()> {
        options.validate()?;
        let wait = crate::wemm::resident::SIMILAR_WAIT;
        let asked = match (options.text, options.id) {
            (Some(text), None) => crate::wemm::Asked::text(&self.storage, text, wait)?,
            (None, Some(selector)) => {
                let content = with_files_view(&self.storage, |_, _, _, facts, _, _| {
                    query_content(facts, selector).map(|(_, content)| content)
                })?;
                crate::wemm::Asked::content(&self.storage, content, wait)?
            }
            _ => bail!("give a file id/hash, or --text \"a query\""),
        };
        self.similar_by(crate::wemm::Scorer::Asked(&asked), options, out)
    }

    /// [`Self::similar`] with a model already bound in this process.
    #[cfg(feature = "wemm")]
    pub fn similar_with(
        &self,
        session: &crate::wemm::Session,
        options: &SimilarityOptions<'_>,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.similar_by(crate::wemm::Scorer::Bound(session), options, out)
    }

    #[cfg(feature = "wemm")]
    fn similar_by(
        &self,
        scorer: crate::wemm::Scorer<'_>,
        options: &SimilarityOptions<'_>,
        out: &mut Out<'_>,
    ) -> Result<()> {
        options.validate()?;
        let ranked = with_files_view_noted(
            &self.storage,
            |store, collection, _, facts, snapshot, runtime| {
                cmd_similar(
                    store, collection, runtime, facts, snapshot, scorer, options, out,
                )
            },
        )?;
        out.notes(&ranked.notes)
    }

    #[cfg(not(feature = "wemm"))]
    pub fn similar(&self, options: &SimilarityOptions<'_>, _out: &mut Out<'_>) -> Result<()> {
        options.validate()?;
        crate::wemm_unavailable()
    }

    /// Derive the WeMM rows every stored file's content is missing, whoever
    /// saved it, with a model already bound: what `faculties maintain` runs
    /// whenever the pile grows. Saving never embeds.
    #[cfg(feature = "wemm")]
    pub fn derive_wemm(&self, session: &crate::wemm::Session) -> Result<crate::wemm::Derived> {
        session.derive_scope(&self.storage, DEFAULT_SCOPE_ID, &content_attributes())
    }

    pub fn imports(&self) -> Result<Noted<String>> {
        with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            rt.block_on(read(store, snapshot, |reader| cmd_imports(facts, reader)))
        })
    }

    pub fn tree(&self, id: &str, depth: Option<usize>) -> Result<Noted<String>> {
        with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            rt.block_on(read(store, snapshot, |reader| {
                cmd_tree(facts, reader, id, depth)
            }))
        })
    }

    /// Resolve a batch in one view. Individual misses remain individual results;
    /// no selector is interpreted as an instruction to read a host file or stdin.
    /// The file entity an entity or import id names, resolved exactly as
    /// [`Self::get`] resolves it. A directory, or an import whose root is
    /// one, is refused by name rather than flattened, because a caller that
    /// wants one file's bytes cannot use a tree.
    pub fn file_entity(&self, id: &str) -> Result<Id> {
        // A file found here is that file; one not found while a foundation
        // is away refuses with the note.
        with_files_view_noted(&self.storage, |_, _, _, facts, _, _| {
            let target = selected_target(facts, id)?;
            if !is_file(facts, target) {
                return Err(not_a_file(id).into());
            }
            Ok(target)
        })
        .map(|found| found.value)
    }

    pub fn resolve(
        &self,
        selectors: &[String],
    ) -> Result<Vec<Result<file_capability::FileReference>>> {
        // Each miss carries the notes of what the read could not load.
        let resolved = with_files_view_noted(&self.storage, |_, _, _, facts, _, _| {
            Ok(selectors
                .iter()
                .map(|selector| file_capability::resolve_reference(facts, selector))
                .collect::<Vec<_>>())
        })?;
        let notes = resolved.notes;
        Ok(resolved
            .value
            .into_iter()
            .map(|reference| {
                reference.map_err(|error| crate::storage::with_unread_notes(error, &notes))
            })
            .collect())
    }

    pub fn diff(&self, left: &str, right: &str) -> Result<Noted<String>> {
        with_files_view_noted(&self.storage, |store, _, _, facts, snapshot, rt| {
            rt.block_on(read(store, snapshot, |reader| {
                cmd_diff(facts, reader, left, right)
            }))
        })
    }
}

/// The node a selector names, following an import to its root. An import
/// observed with several roots names each of them; the answer is the
/// candidates, each of which selects one.
/// A one-file reader was given a directory or a folder import. It is
/// refused by name rather than flattened or narrowed to one of its files.
#[derive(Debug)]
pub struct NotAFile {
    pub id: String,
}

impl std::fmt::Display for NotAFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is a directory or folder import, not one file; give a single file's id (files_tree lists them), or use CLI extraction for the tree",
            self.id
        )
    }
}

impl std::error::Error for NotAFile {}

fn not_a_file(id: &str) -> NotAFile {
    NotAFile { id: id.to_owned() }
}

fn selected_target<P: TriblePattern>(space: &P, id: &str) -> Result<Id> {
    let eid = file_capability::resolve_selector(space, id)?;
    if !is_import(space, eid) {
        return Ok(eid);
    }
    match roots_of(space, eid).as_slice() {
        [] => bail!("import has no root"),
        [root] => Ok(*root),
        roots => bail!(
            "import {} has {} roots; select one: {}",
            fmt_id(eid),
            roots.len(),
            roots
                .iter()
                .map(|root| fmt_id(*root))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn load_export<P, S>(
    store: &mut S,
    rt: &tokio::runtime::Runtime,
    space: &P,
    reader: &S::Snapshot,
    id: &str,
) -> Result<Export>
where
    P: TriblePattern,
    S: SnapshotSource + AsyncBlobStoreAcquire,
    S::Snapshot: BlobStoreGet + BlobStoreList,
{
    let content = match file_capability::resolve_reference(space, id)? {
        file_capability::FileReference::Content(content) => content,
        file_capability::FileReference::Entity(_) => {
            let target = selected_target(space, id)?;
            if !is_file(space, target) {
                return Err(not_a_file(id).into());
            }
            one_content(space, target)?
        }
    };
    let bytes = match file_capability::unnamed_content(space, id)? {
        Some(content) => read_unnamed(store, rt, reader, content)?,
        None => rt.block_on(read(store, reader, |reader| {
            reader
                .get::<anybytes::Bytes, _>(content)
                .context("get file blob")
        }))?,
    };
    Ok(Export { bytes, content })
}

/// The resident bytes of content that no file entity names; see
/// [`file_capability::unnamed_content`]. A miss names both absences.
fn read_unnamed<S>(
    store: &mut S,
    rt: &tokio::runtime::Runtime,
    reader: &S::Snapshot,
    content: FileHandle,
) -> Result<anybytes::Bytes>
where
    S: SnapshotSource + AsyncBlobStoreAcquire,
    S::Snapshot: BlobStoreGet + BlobStoreList,
{
    rt.block_on(read(store, reader, |reader| {
        reader.get::<anybytes::Bytes, _>(content).with_context(|| {
            format!(
                "no file entity and no resident blob for {}",
                handle_hex(content)
            )
        })
    }))
}

fn presentable(mime_type: &str) -> bool {
    mime_type.starts_with("text/")
        || mime_type.starts_with("image/")
        || mime_type.starts_with("audio/")
}

fn ensure_presentable(mime_type: &str, id: &str) -> Result<()> {
    anyhow::ensure!(
        presentable(mime_type),
        "cannot present MIME type {mime_type:?}; use files get {id} to extract it",
    );
    Ok(())
}

fn load_view<P, S>(
    store: &mut S,
    rt: &tokio::runtime::Runtime,
    space: &P,
    reader: &S::Snapshot,
    id: &str,
) -> Result<StoredView>
where
    P: TriblePattern,
    S: SnapshotSource + AsyncBlobStoreAcquire,
    S::Snapshot: BlobStoreGet + BlobStoreList,
{
    if let Some(content) = file_capability::unnamed_content(space, id)? {
        // No entity supplies a MIME type, so the bytes must announce one.
        let bytes = read_unnamed(store, rt, reader, content)?;
        let mime_type = super::presentation::sniff_media_type(&bytes);
        ensure_presentable(&mime_type, id)?;
        return Ok(StoredView { bytes, mime_type });
    }
    let target = selected_target(space, id)?;
    anyhow::ensure!(
        is_file(space, target),
        "view requires a file; use CLI get to extract a directory"
    );
    let content = one_content(space, target)?;
    rt.block_on(read(store, reader, |reader| {
        // A file typed several ways is presented as the first presentable
        // type in text order.
        let mime_types = media_types_of(space, reader, target)?;
        let mime_type = mime_types
            .iter()
            .find(|mime_type| presentable(mime_type))
            .or(mime_types.first())
            .cloned()
            .unwrap_or_else(|| "application/octet-stream".into());
        ensure_presentable(&mime_type, id)?;
        let bytes = reader
            .get::<anybytes::Bytes, _>(content)
            .context("read file content")?;
        Ok(StoredView { bytes, mime_type })
    }))
}

fn prepare_extraction<P, S>(
    store: &mut S,
    rt: &tokio::runtime::Runtime,
    space: &P,
    reader: &S::Snapshot,
    id: &str,
    destination: Option<&Path>,
) -> Result<Extraction>
where
    P: TriblePattern,
    S: SnapshotSource + AsyncBlobStoreAcquire,
    S::Snapshot: BlobStoreGet + BlobStoreList,
{
    if let Some(content) = file_capability::unnamed_content(space, id)? {
        // No entity supplies a name, so the default file is named by its hash.
        let bytes = read_unnamed(store, rt, reader, content)?;
        let destination = destination
            .map(Path::to_owned)
            .unwrap_or_else(|| PathBuf::from(handle_hex(content)));
        return Ok(Extraction {
            writes: vec![(destination.clone(), Some(bytes))],
            destination,
        });
    }
    let target = selected_target(space, id)?;
    rt.block_on(read(store, reader, |reader| {
        // One destination is needed; a node named several ways takes the
        // first name in text order.
        let destination = match destination {
            Some(path) => path.to_owned(),
            None => PathBuf::from(file_capability::leaf_name(
                names_of(space, reader, target)?
                    .first()
                    .map_or("extracted", String::as_str),
            )),
        };
        let mut plan = ExtractionPlan::default();
        extract_tree(space, reader, target, &destination, &mut plan)?;
        Ok(Extraction {
            destination,
            writes: plan.writes,
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_link_target_is_called_dangling() {
        use std::io::{Error, ErrorKind};
        assert_eq!(skip_reason(&Error::from(ErrorKind::NotFound)), "dangling");
        assert_eq!(
            skip_reason(&Error::from(ErrorKind::PermissionDenied)),
            "unreadable (permission denied)"
        );
        assert!(skip_reason(&Error::other("disk")).starts_with("unreadable ("));
    }
    use crate::storage::{initialize_signer, load_signer, runtime};
    use ed25519_dalek::SigningKey;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use triblespace::core::blob::encodings::UnknownBlob;
    use triblespace::core::repo::{BlobStoreList, MissingBlob, WantRead};

    static NEXT_TEST_PILE: AtomicU64 = AtomicU64::new(0);

    #[cfg(feature = "local-embed")]
    const WORDPIECE: &str = r###"{
      "added_tokens": [],
      "normalizer": {"type": "BertNormalizer", "clean_text": true,
                     "handle_chinese_chars": true, "strip_accents": null,
                     "lowercase": true},
      "pre_tokenizer": {"type": "BertPreTokenizer"},
      "decoder": {"type": "WordPiece", "prefix": "##", "cleanup": true},
      "model": {"type": "WordPiece", "unk_token": "[UNK]",
                "continuing_subword_prefix": "##",
                "max_input_chars_per_word": 100,
                "vocab": {"[UNK]": 0, "hello": 1}}
    }"###;

    #[cfg(feature = "local-embed")]
    const LATER_WORDPIECE: &str = r###"{
      "added_tokens": [],
      "normalizer": {"type": "BertNormalizer", "clean_text": true,
                     "handle_chinese_chars": true, "strip_accents": null,
                     "lowercase": true},
      "pre_tokenizer": {"type": "BertPreTokenizer"},
      "decoder": {"type": "WordPiece", "prefix": "##", "cleanup": true},
      "model": {"type": "WordPiece", "unk_token": "[UNK]",
                "continuing_subword_prefix": "##",
                "max_input_chars_per_word": 100,
                "vocab": {"[UNK]": 0, "later": 1}}
    }"###;

    struct TestPile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TestPile {
        fn new() -> Self {
            let nonce = NEXT_TEST_PILE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "faculties-files-selector-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("test.pile");
            fs::File::create(&path).unwrap();
            initialize_signer(&path, None).unwrap();
            Self { dir, path }
        }
    }

    impl Drop for TestPile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    // Raw, deliberately unmaintained legacy commits for partial-view tests.
    fn with_legacy_fixture<T>(
        storage: &Storage,
        f: impl FnOnce(&mut FacultyStore, Collection<SimpleArchive>, &SigningKey) -> Result<T>,
    ) -> Result<T> {
        storage.with_store(|store, signer, _| {
            let collection = open(store, DEFAULT_SCOPE_ID, signer.verifying_key())?;
            f(store, collection, signer)
        })
    }

    #[test]
    fn typed_files_publish_and_reopen_without_a_retired_key() -> Result<()> {
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("files.pile");
        fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::shared_local(path, Some(key));
        let files = Files::with_storage(storage.clone());
        files.preflight_write()?;
        let id = files.add_bytes(
            anybytes::Bytes::from_source(b"freesia".to_vec()),
            "bloom.txt",
            "text/plain",
            &[],
        )?;
        let mut discard = |_| Ok(());
        files.tag(&format!("{id:x}"), "flower", &mut Out::new(&mut discard))?;
        let staged = file_capability::stage(b"violet".to_vec(), "second.txt", "text/plain")?;
        assert!(matches!(
            files.publish(staged)?,
            Published::Current(Commit::Keyed(_))
        ));
        storage.close()?;
        assert_eq!(
            files.get(&format!("{id:x}"))?.value.bytes.as_ref(),
            b"freesia"
        );
        assert!(files
            .list(&["flower".into()], None)?
            .value
            .contains("bloom.txt"));
        with_files_view(&storage, |_, source, key, _, snapshot, _| {
            let commits = snapshot.keyed_commits(source.handle())?;
            assert_eq!(commits.len(), 3);
            assert!(commits
                .iter()
                .all(|commit| crate::storage::Author::Keyed(commit.public_key()) == key.author()));
            Ok(())
        })?;
        storage.close()
    }

    #[test]
    fn import_and_tag_advance_the_view_a_reader_prepares() {
        let fixture = TestPile::new();
        let storage = Storage::new(fixture.path.clone(), None);
        let (succinct, rank9) = storage
            .with_pile(|pile, signer| {
                let source = open(pile, DEFAULT_SCOPE_ID, signer.verifying_key())?;
                let succinct = pile.attach(source, simple_to_succinct())?;
                Ok((succinct, pile.attach(source, raw_to_rank9(succinct))?))
            })
            .unwrap();
        let observe = || {
            storage
                .with_pile(|pile, signer| {
                    let snapshot = pollster::block_on(async {
                        drop(pile.maintain_attached(succinct, signer).await?);
                        pile.maintain_attached(rank9, signer).await
                    })?;
                    Ok(snapshot.read_facts(rank9)?)
                })
                .unwrap()
        };
        let faculty = Files::with_storage(storage.clone());
        let id = faculty
            .add_bytes(
                anybytes::Bytes::from_source(b"eager file".to_vec()),
                "eager.txt",
                "text/plain",
                &[],
            )
            .unwrap();
        let old_facts = observe();
        assert!(!contents_of(&old_facts, id).is_empty());
        let mut discard = |_| Ok(());
        faculty
            .tag(&format!("{id:x}"), "eager", &mut Out::new(&mut discard))
            .unwrap();
        let facts = observe();
        assert!(exists!(pattern!(&facts, [{ id @ file::tag: "eager" }])));
        assert!(!exists!(
            pattern!(&old_facts, [{ id @ file::tag: "eager" }])
        ));
    }

    /// A gb10 build used to maintain the semantic indexes inside `files add`;
    /// on this pile, which holds no model, that attempt printed its failure.
    #[test]
    fn saving_a_file_never_embeds() {
        let fixture = TestPile::new();
        let files = Files::with_storage(Storage::new(fixture.path.clone(), None));
        let note = fixture.dir.join("note.txt");
        fs::write(&note, "a saved note").unwrap();
        let mut printed = String::new();
        let mut emit = |part: crate::out::Part| {
            if let crate::out::Part::Text { text } = part {
                printed.push_str(&text);
            }
            Ok(())
        };
        files
            .add_path(&note, None, &[], false, &mut Out::new(&mut emit))
            .unwrap();
        assert!(printed.contains("note.txt"), "{printed}");
        assert!(!printed.contains("Semantic"), "{printed}");
    }

    struct AcquiringPile {
        pile: Pile,
        remote: PileSnapshot,
        requests: Vec<[u8; 32]>,
        unavailable: Option<[u8; 32]>,
    }

    impl SnapshotSource for AcquiringPile {
        type Snapshot = PileSnapshot;
        type SnapshotError = <Pile as SnapshotSource>::SnapshotError;

        fn snapshot(&mut self) -> Result<PileSnapshot, Self::SnapshotError> {
            self.pile.snapshot()
        }
    }

    impl AsyncBlobStoreAcquire for AcquiringPile {
        type AcquireError = std::convert::Infallible;

        fn acquire(
            &mut self,
            handle: Inline<inlineencodings::Handle<UnknownBlob>>,
        ) -> impl std::future::Future<Output = Result<Option<anybytes::Bytes>, Self::AcquireError>> + Send
        {
            let local = self.pile.snapshot().unwrap();
            let bytes = if local.contains_blob(handle).unwrap() {
                Some(local.get::<anybytes::Bytes, UnknownBlob>(handle).unwrap())
            } else {
                self.requests.push(handle.raw);
                if self.unavailable == Some(handle.raw) {
                    None
                } else {
                    self.remote.get::<anybytes::Bytes, UnknownBlob>(handle).ok()
                }
            };
            if let Some(bytes) = &bytes {
                assert_eq!(
                    self.pile.put::<UnknownBlob, _>(bytes.clone()).unwrap().raw,
                    handle.raw
                );
            }
            std::future::ready(Ok(bytes))
        }
    }

    fn sparse_store(fragment: Fragment) -> (TestPile, TestPile, TribleSet, AcquiringPile) {
        let source = TestPile::new();
        let target = TestPile::new();
        let facts = fragment.facts().clone();
        let signer = load_signer(&source.path, None).unwrap();
        let mut pile = Pile::open(&source.path).unwrap();
        let collection = open(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key()).unwrap();
        pile.commit(collection, &signer, fragment).unwrap();
        let remote = pile.snapshot().unwrap();
        pile.close().unwrap();
        let store = AcquiringPile {
            pile: Pile::open(&target.path).unwrap(),
            remote,
            requests: Vec::new(),
            unavailable: None,
        };
        (source, target, facts, store)
    }

    #[test]
    fn resident_raw_export_does_not_acquire_unavailable_mime_metadata() {
        let bytes = vec![0_u8, 255, 10, 128];
        let selected = file_capability::stage(bytes.clone(), "selected.png", "image/png").unwrap();
        let id = selected.root().unwrap();
        let content = contents_of(selected.facts(), id)[0];
        let mime = *file_capability::media_type_name_handles(selected.facts(), id)
            .first()
            .unwrap();
        let (_source, _target, facts, mut store) = sparse_store(selected);
        store
            .pile
            .put::<blobencodings::RawBytes, _>(bytes.clone())
            .unwrap();
        store.unavailable = Some(mime.raw);
        let snapshot = store.snapshot().unwrap();
        let exported = load_export(
            &mut store,
            &runtime().unwrap(),
            &facts,
            &snapshot,
            &format!("{id:x}"),
        )
        .unwrap();
        assert_eq!(exported.bytes.as_ref(), bytes);
        assert_eq!(exported.uri(), format!("files:{}", handle_hex(content)));
        assert!(store.requests.is_empty());
        assert!(!store.snapshot().unwrap().contains_blob(mime).unwrap());
        store.pile.close().unwrap();
    }

    #[test]
    fn lazy_view_fetches_only_selected_mime_and_payload() {
        for (mime, bytes) in [
            ("text/plain", b"one\ntwo".as_slice()),
            ("text/plain", b"".as_slice()),
            ("image/png", &[0_u8, 255, 10][..]),
            ("audio/wav", &[255_u8, 0, 1][..]),
        ] {
            let selected = file_capability::stage(bytes.to_vec(), "selected", mime).unwrap();
            let id = selected.root().unwrap();
            let content = contents_of(selected.facts(), id)[0];
            let mime_handle = *file_capability::media_type_name_handles(selected.facts(), id)
                .first()
                .unwrap();
            let unrelated =
                file_capability::stage(b"unrelated".to_vec(), "other", "text/plain").unwrap();
            let (_source, _target, facts, mut store) = sparse_store(selected + unrelated);
            let snapshot = store.snapshot().unwrap();
            let selected = load_view(
                &mut store,
                &runtime().unwrap(),
                &facts,
                &snapshot,
                &format!("{id:x}"),
            )
            .unwrap();
            assert_eq!(store.requests, [mime_handle.raw, content.raw]);
            assert!(!snapshot.contains_blob(content).unwrap());
            store.pile.close().unwrap();
            assert_eq!(selected.mime_type, mime);
            assert_eq!(selected.bytes.as_ref(), bytes);
        }
    }

    #[test]
    fn unsupported_display_fetches_mime_but_not_payload() {
        let selected =
            file_capability::stage(b"%PDF".to_vec(), "document.pdf", "application/pdf").unwrap();
        let id = selected.root().unwrap();
        let mime = *file_capability::media_type_name_handles(selected.facts(), id)
            .first()
            .unwrap();
        let (_source, _target, facts, mut store) = sparse_store(selected);
        let snapshot = store.snapshot().unwrap();
        let error = load_view(
            &mut store,
            &runtime().unwrap(),
            &facts,
            &snapshot,
            &format!("{id:x}"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("use files get"), "{error:#}");
        assert_eq!(store.requests, [mime.raw]);
        store.pile.close().unwrap();
    }

    #[test]
    fn lazy_configured_descriptor_reads_only_its_descriptor_and_name() {
        let source = TestPile::new();
        let target = TestPile::new();
        let signer = load_signer(&source.path, None).unwrap();
        let mut pile = Pile::open(&source.path).unwrap();
        let collection = open(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key()).unwrap();
        let remote = pile.snapshot().unwrap();
        let descriptor: TribleSet = remote.get(collection.handle()).unwrap();
        let name = triblespace::core::collection::descriptor::name(&descriptor)
            .unwrap()
            .unwrap();
        pile.close().unwrap();
        let mut store = AcquiringPile {
            pile: Pile::open(&target.path).unwrap(),
            remote,
            requests: Vec::new(),
            unavailable: None,
        };
        let snapshot = store.snapshot().unwrap();

        let opened = runtime()
            .unwrap()
            .block_on(read(&mut store, &snapshot, |reader| {
                open_exact_in(reader, DEFAULT_SCOPE_ID, collection.handle())
            }))
            .unwrap();

        assert_eq!(opened, collection);
        assert_eq!(store.requests, [collection.handle().raw, name.raw]);
        assert!(!snapshot.contains_blob(collection.handle()).unwrap());
        assert!(!snapshot.contains_blob(name).unwrap());
        assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
        store.pile.close().unwrap();
    }

    #[test]
    fn lazy_list_get_and_show_read_only_their_selected_handles() {
        let mut selected =
            file_capability::stage(b"selected bytes".to_vec(), "chosen.txt", "text/plain").unwrap();
        let selected_id = selected.root().unwrap();
        selected += entity! { ExclusiveId::force_ref(&selected_id) @ file::tag: "chosen" };
        let unrelated =
            file_capability::stage(b"unrelated bytes".to_vec(), "other.png", "image/png").unwrap();
        let (_source, target, facts, mut store) = sparse_store(selected + unrelated);
        let snapshot = store.snapshot().unwrap();
        let content = contents_of(&facts, selected_id)[0];
        let name = find!(
            handle: TextHandle,
            pattern!(&facts, [{ selected_id @ file::name: ?handle }])
        )
        .next()
        .unwrap();
        let mime = *file_capability::media_type_name_handles(&facts, selected_id)
            .first()
            .unwrap();
        let rt = runtime().unwrap();

        let listed = rt
            .block_on(read(&mut store, &snapshot, |reader| {
                cmd_list(&facts, reader, &["chosen".to_owned()], None, 0)
            }))
            .unwrap();

        assert!(listed.contains("chosen.txt"));
        assert!(!listed.contains("other.png"));
        assert_eq!(
            store.requests.iter().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([name.raw, mime.raw])
        );
        assert!(!snapshot.contains_blob(name).unwrap());
        assert!(!store.snapshot().unwrap().contains_blob(content).unwrap());

        store.requests.clear();
        let output = target.dir.join("selected.txt");
        prepare_extraction(
            &mut store,
            &rt,
            &facts,
            &snapshot,
            &format!("{selected_id:x}"),
            Some(&output),
        )
        .unwrap()
        .write()
        .unwrap();
        assert_eq!(store.requests, [content.raw]);
        assert_eq!(fs::read(&output).unwrap(), b"selected bytes");
        assert!(!snapshot.contains_blob(content).unwrap());

        let shown = rt
            .block_on(read(&mut store, &snapshot, |reader| {
                cmd_show(&facts, reader, &format!("{selected_id:x}"))
            }))
            .unwrap();
        assert!(shown.contains("Name:     chosen.txt"));
        assert!(shown.contains("MIME:     text/plain"));
        assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
        store.pile.close().unwrap();
    }

    #[test]
    fn lazy_show_keeps_genuinely_absent_names_and_media_types_optional() {
        let mut fragment = Fragment::empty();
        let content: FileHandle = fragment.put(b"unnamed bytes".to_vec());
        fragment += entity! { metadata::tag: &KIND_FILE, file::content: content };
        let id = fragment.root().unwrap();
        let (_source, _target, facts, mut store) = sparse_store(fragment);
        let snapshot = store.snapshot().unwrap();
        let rt = runtime().unwrap();

        let output = rt
            .block_on(read(&mut store, &snapshot, |reader| {
                cmd_show(&facts, reader, &format!("{id:x}"))
            }))
            .unwrap();

        assert!(output.contains("Name:     ?"));
        assert!(output.contains("MIME:     ?"));
        assert_eq!(
            names_of(&facts, &snapshot, id).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            media_types_of(&facts, &snapshot, id).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            source_paths_of(&facts, &snapshot, id).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(store.requests, [content.raw]);
        store.pile.close().unwrap();
    }

    #[test]
    fn lazy_optional_text_distinguishes_missing_bytes_from_undecodable_text() {
        let mut fragment = Fragment::empty();
        let raw: FileHandle = fragment.put(vec![0xff]);
        let malformed: TextHandle = raw.transmute();
        let media_type = entity! {
            metadata::tag: &crate::schemas::files::KIND_MEDIA_TYPE,
            metadata::name: malformed,
        };
        fragment += entity! {
            metadata::tag: &KIND_FILE,
            file::content: raw,
            file::name: malformed,
            file::source_path: malformed,
            file::media_type*: media_type,
        };
        let id = fragment.root().unwrap();
        let (_source, _target, facts, mut store) = sparse_store(fragment);
        let snapshot = store.snapshot().unwrap();

        for error in [
            names_of(&facts, &snapshot, id).unwrap_err(),
            media_types_of(&facts, &snapshot, id).unwrap_err(),
            source_paths_of(&facts, &snapshot, id).unwrap_err(),
        ] {
            assert_eq!(
                error
                    .chain()
                    .find_map(|error| error.downcast_ref::<MissingBlob>())
                    .unwrap()
                    .handle
                    .raw,
                malformed.raw
            );
        }

        let output = runtime()
            .unwrap()
            .block_on(read(&mut store, &snapshot, |reader| {
                assert_eq!(names_of(&facts, reader, id)?, Vec::<String>::new());
                assert_eq!(media_types_of(&facts, reader, id)?, Vec::<String>::new());
                assert_eq!(source_paths_of(&facts, reader, id)?, Vec::<String>::new());
                cmd_show(&facts, reader, &format!("{id:x}"))
            }))
            .unwrap();

        assert!(output.contains("Name:     ?"));
        assert!(output.contains("MIME:     ?"));
        assert_eq!(store.requests, [malformed.raw]);
        assert!(!snapshot.contains_blob(malformed).unwrap());
        assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
        store.pile.close().unwrap();
    }

    #[test]
    fn lazy_directory_get_finishes_reading_before_creating_or_overwriting_files() {
        let first = file_capability::stage(b"first".to_vec(), "first.txt", "text/plain").unwrap();
        let second =
            file_capability::stage(b"second".to_vec(), "second.txt", "text/plain").unwrap();
        let second_content = contents_of(second.facts(), second.root().unwrap())[0];
        let mut directory = Fragment::empty();
        let name: TextHandle = directory.put("folder".to_owned());
        directory += entity! {
            metadata::tag: &KIND_DIRECTORY,
            file::name: name,
            file::children*: first + second,
        };
        let id = directory.root().unwrap();
        let (_source, target, facts, mut store) = sparse_store(directory);
        store.unavailable = Some(second_content.raw);
        let snapshot = store.snapshot().unwrap();
        let rt = runtime().unwrap();
        let output = target.dir.join("extracted");

        let error = prepare_extraction(
            &mut store,
            &rt,
            &facts,
            &snapshot,
            &format!("{id:x}"),
            Some(&output),
        )
        .unwrap_err();

        assert_eq!(
            error
                .chain()
                .find_map(|error| error.downcast_ref::<MissingBlob>())
                .unwrap()
                .handle
                .raw,
            second_content.raw
        );
        assert!(
            !output.exists(),
            "failed preparation must not create a partial tree"
        );
        assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
        store.unavailable = None;
        prepare_extraction(
            &mut store,
            &rt,
            &facts,
            &snapshot,
            &format!("{id:x}"),
            Some(&output),
        )
        .unwrap()
        .write()
        .unwrap();
        assert_eq!(fs::read(output.join("first.txt")).unwrap(), b"first");
        assert_eq!(fs::read(output.join("second.txt")).unwrap(), b"second");
        assert!(!snapshot.contains_blob(second_content).unwrap());
        store.pile.close().unwrap();
    }

    #[cfg(feature = "local-embed")]
    fn native_model_fragment(source: &str, tensor_name: &str, value: f32) -> Fragment {
        use mary::format::attrs;

        let mut fragment = Fragment::empty();
        let data = fragment.put::<mary::format::F32Array, _>(vec![value]);
        let shape = fragment.put::<mary::format::U64Array, _>(vec![1_u64]);
        let leaf = entity! { _ @ attrs::data: data, attrs::shape: shape };
        let leaf_id = leaf.root().unwrap();
        fragment += leaf;

        let tensor_name = fragment.put::<blobencodings::UTF8String, _>(tensor_name.to_owned());
        let member = entity! { _ @
            attrs::kind: "vector",
            attrs::safetensor_path: tensor_name,
            attrs::weight: &leaf_id,
        };
        let member_id = member.root().unwrap();
        fragment += member;

        let root = entity! { _ @ attrs::member: &member_id };
        let root_id = root.root().unwrap();
        fragment += root;
        let source = fragment.put::<blobencodings::UTF8String, _>(source.to_owned());
        fragment += entity! { ExclusiveId::force_ref(&root_id) @
            attrs::source: source,
            attrs::quantization: "native",
        };
        fragment
    }

    #[cfg(feature = "local-embed")]
    fn native_tokenizer_fragment(source: &str, json: &str) -> Fragment {
        let mut fragment = Fragment::empty();
        let tokenizer =
            mary::tokenizer::save_tokenizer_json(json.as_bytes(), source, fragment.blobs_mut())
                .unwrap();
        fragment += tokenizer;
        fragment
    }

    /// The Files similarity query: one `find!` over the WeMM cosines and the
    /// Files facts. Holders come through `file::content`, a content several
    /// entities hold is one key with every holder, the floor is a constraint
    /// and the tag filter is part of the same query. The cosines stand in for
    /// the model's: content blobs that are themselves vectors, under the exact
    /// NVFP4 mapping that keys its rows by the content handle as WeMM does.
    #[cfg(feature = "wemm")]
    #[test]
    fn similar_contents_joins_the_index_to_the_files_facts() {
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        use triblespace::core::trible::Trible;
        use triblespace_search::nvfp4::{
            NvFp4CosineIndex, NvFp4CosineSet, NvFp4EmbeddingAttribute,
        };
        use triblespace_search::schemas::Embedding;

        const DIM: usize = 768;
        let vector = |axis: usize, other: Option<(usize, f32)>| {
            let mut v = vec![0.0f32; DIM];
            v[axis] = 1.0;
            if let Some((other, weight)) = other {
                v[other] = weight;
            }
            v
        };
        let key = SigningKey::from_bytes(&[0x74; 32]);
        let root = key.verifying_key();
        let policy =
            CollectionPolicy::new(AdmissionPolicy::direct(root), AdmissionPolicy::direct(root));
        let mut store = MemoryRepo::default();
        let mut put =
            |v: Vec<f32>| -> FileHandle { store.put::<Embedding, _>(v).unwrap().transmute() };
        let exact = put(vector(0, None));
        let close = put(vector(0, Some((1, 0.2))));
        let far = put(vector(5, None));

        let entity = |byte: u8| Id::new([byte; 16]).unwrap();
        let mut facts = TribleSet::new();
        for (holder, content) in [(1, exact), (2, exact), (3, close), (4, far)] {
            facts.insert(&Trible::force(
                &entity(holder),
                &file::content.id(),
                &content,
            ));
        }
        let tagged = entity(1);
        facts += TribleSet::from(entity! { ExclusiveId::force_ref(&tagged) @ file::tag: "form" });
        let holder2 = entity(2);
        facts += TribleSet::from(entity! {
            metadata::tag: &KIND_IMPORT,
            file::root: &holder2,
            file::tag: "from-import",
        });
        let holder3 = entity(3);
        let dir = entity(9);
        facts += TribleSet::from(entity! {
            ExclusiveId::force_ref(&dir) @
            metadata::tag: &KIND_DIRECTORY,
            file::children: &holder3,
        });
        facts += TribleSet::from(entity! {
            metadata::tag: &KIND_IMPORT,
            file::root: &dir,
            file::tag: "from-tree-import",
        });

        let source = store.collection("files", policy.clone()).unwrap();
        let target = store
            .derive::<NvFp4CosineSet<Embedding>>(
                source,
                NvFp4EmbeddingAttribute::new(file::content.id(), DIM).unwrap(),
                policy,
            )
            .unwrap();
        store
            .commit(source, &key, Fragment::from(facts.clone()))
            .unwrap();
        let cosines = pollster::block_on(store.maintain(target, &key))
            .unwrap()
            .collection(target)
            .unwrap()
            .view::<NvFp4CosineIndex<Embedding>>()
            .unwrap()
            .reconstructed_cosines(&vector(0, None))
            .unwrap();

        let holders = |floor: f64, tags: &[&str]| {
            let tags: Vec<Inline<inlineencodings::Handle<blobencodings::UTF8String>>> = tags
                .iter()
                .map(|tag| tag.to_string().to_blob().get_handle())
                .collect();
            similar_contents(&facts, &cosines, floor, &tags)
        };
        let set = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| entity(*byte))
                .collect::<BTreeSet<_>>()
        };

        assert_eq!(
            holders(0.9, &[]),
            BTreeMap::from([(exact, set(&[1, 2])), (close, set(&[3]))])
        );
        assert_eq!(holders(0.99, &[]), BTreeMap::from([(exact, set(&[1, 2]))]));
        assert_eq!(holders(-1.0, &[]).len(), 3, "no floor ranks every content");
        // Direct, import, and ancestor-directory tags all apply to their files.
        assert_eq!(
            holders(0.9, &["form"]),
            BTreeMap::from([(exact, set(&[1]))])
        );
        assert_eq!(
            holders(0.9, &["from-import"]),
            BTreeMap::from([(exact, set(&[2]))])
        );
        assert_eq!(
            holders(0.9, &["from-tree-import"]),
            BTreeMap::from([(close, set(&[3]))])
        );
        assert!(holders(0.9, &["form", "other"]).is_empty());
        assert!(cosines.cosine(&exact).unwrap() > 0.999);
    }

    #[cfg(feature = "local-embed")]
    #[test]
    fn native_clip_parts_are_selected_from_one_explicit_snapshot() {
        const CLIP_MODEL: &str = "clip/target";
        let test_pile = TestPile::new();
        let signer = SigningKey::from_bytes(&[0x73; 32]);
        let mut pile = Pile::open(&test_pile.path).unwrap();
        mary::model_collection::publish_model_fragment(
            &mut pile,
            &signer,
            native_model_fragment(CLIP_MODEL, "target.weight", 1.0),
        )
        .unwrap();
        mary::model_collection::publish_model_fragment(
            &mut pile,
            &signer,
            native_model_fragment("clip/distractor", "distractor.weight", 2.0),
        )
        .unwrap();
        mary::model_collection::publish_model_fragment(
            &mut pile,
            &signer,
            native_tokenizer_fragment(CLIP_MODEL, WORDPIECE),
        )
        .unwrap();
        pile.close().unwrap();

        let frozen =
            mary::model_collection::load_model_collection_local_latest(&test_pile.path).unwrap();
        let selected = mary::selection::load_keymap_from_graph(
            frozen.facts(),
            frozen.store(),
            mary::selection::ModelSelector::Source {
                source: CLIP_MODEL,
                quantization: mary::persist::QUANTIZATION_NATIVE,
            },
        )
        .unwrap();
        let tokenizer = mary::selection::load_tokenizer_from_graph(
            frozen.facts(),
            frozen.store(),
            mary::selection::TokenizerSelector::Name(CLIP_MODEL),
        )
        .unwrap();
        assert_eq!(selected["target.weight"], (vec![1.0], vec![1]));
        assert!(!selected.contains_key("distractor.weight"));
        assert_eq!(tokenizer.token_to_id("hello"), Some(1));

        let mut pile = Pile::open(&test_pile.path).unwrap();
        mary::model_collection::publish_model_fragment(
            &mut pile,
            &signer,
            native_model_fragment(CLIP_MODEL, "later.weight", 3.0),
        )
        .unwrap();
        mary::model_collection::publish_model_fragment(
            &mut pile,
            &signer,
            native_tokenizer_fragment(CLIP_MODEL, LATER_WORDPIECE),
        )
        .unwrap();
        pile.close().unwrap();

        let still_selected = mary::selection::load_keymap_from_graph(
            frozen.facts(),
            frozen.store(),
            mary::selection::ModelSelector::Source {
                source: CLIP_MODEL,
                quantization: mary::persist::QUANTIZATION_NATIVE,
            },
        )
        .unwrap();
        let still_tokenizer = mary::selection::load_tokenizer_from_graph(
            frozen.facts(),
            frozen.store(),
            mary::selection::TokenizerSelector::Name(CLIP_MODEL),
        )
        .unwrap();
        assert_eq!(still_selected["target.weight"], (vec![1.0], vec![1]));
        assert!(!still_selected.contains_key("later.weight"));
        assert_eq!(still_tokenizer.token_to_id("hello"), Some(1));
        assert_eq!(still_tokenizer.token_to_id("later"), None);

        let latest =
            mary::model_collection::load_model_collection_local_latest(&test_pile.path).unwrap();
        let latest_selected = mary::selection::load_keymap_from_graph(
            latest.facts(),
            latest.store(),
            mary::selection::ModelSelector::Source {
                source: CLIP_MODEL,
                quantization: mary::persist::QUANTIZATION_NATIVE,
            },
        )
        .unwrap();
        assert_eq!(latest_selected["target.weight"], (vec![1.0], vec![1]));
        assert_eq!(latest_selected["later.weight"], (vec![3.0], vec![1]));
        let tokenizer_error = mary::selection::load_tokenizer_from_graph(
            latest.facts(),
            latest.store(),
            mary::selection::TokenizerSelector::Name(CLIP_MODEL),
        )
        .unwrap_err();
        assert!(
            tokenizer_error.to_string().contains("ambiguous"),
            "{tokenizer_error}"
        );
    }

    #[test]
    fn empty_native_collection_opens_as_an_empty_catalog() {
        let test_pile = TestPile::new();
        let storage = Storage::new(test_pile.path.clone(), None);
        with_files_view(&storage, |_, _, _, space, _reader, _rt| {
            assert!(find!(
                id: Id,
                pattern!(space, [{ ?id @ metadata::tag: _?kind }])
            )
            .next()
            .is_none());
            cmd_list(space, _reader, &[], None, 0)
        })
        .unwrap();
    }

    #[test]
    fn strict_files_reads_require_local_stored_cover() {
        let test_pile = TestPile::new();
        let owner = Storage::new(test_pile.path.clone(), None);
        let first = file_capability::stage(b"first".to_vec(), "first.txt", "text/plain").unwrap();
        let second =
            file_capability::stage(b"second".to_vec(), "second.txt", "text/plain").unwrap();
        let first_id = first.root().unwrap();
        let second_id = second.root().unwrap();

        fn file_ids(space: &FactArchive) -> BTreeSet<Id> {
            find!(
                entity: Id,
                pattern!(space, [{ ?entity @ metadata::tag: &KIND_FILE }])
            )
            .collect()
        }

        // The first fixture is a raw commit the worker has carried into the
        // views; the second is a raw commit nobody has carried yet.
        with_legacy_fixture(&owner, |store, collection, signer| {
            store
                .commit(collection, signer, first)
                .context("commit first fixture")?;
            // A raw commit is the worker's to carry, never a reader's.
            crate::storage::carry_facts(store, collection, signer);
            store
                .commit(collection, signer, second)
                .context("commit second fixture")?;
            Ok(())
        })
        .unwrap();
        let pending = with_files_view(&owner, |_, _, _, _, _, _| Ok(())).unwrap_err();
        assert!(pending
            .downcast_ref::<crate::storage::IncompleteAttachedRead>()
            .is_some());
        // A different local host cannot use the owner's ATTACHes as its cover.
        let reader_key = test_pile.dir.join("reader.key");
        initialize_signer(&test_pile.path, Some(&reader_key)).unwrap();
        let reader = Storage::new(test_pile.path.clone(), Some(reader_key));
        let authority = load_signer(&test_pile.path, None).unwrap().verifying_key();
        reader
            .with_store(|store, signer, runtime| {
                let collection = open(store, DEFAULT_SCOPE_ID, authority)
                    .context("open the owner's Files collection")?;
                files_view_in(
                    store,
                    collection,
                    &NodeKey::Legacy(signer.clone()),
                    runtime,
                    None,
                    |_, _, _, _, _, _| Ok(()),
                )
            })
            .expect_err("foreign ATTACHes must not satisfy the strict reader");

        // Each host explicitly maintains its own cover before strict reading.
        with_legacy_fixture(&owner, |store, collection, signer| {
            crate::storage::carry_facts(store, collection, signer);
            Ok(())
        })
        .unwrap();
        with_files_view(&owner, |_, _, _, space, _, _| {
            assert_eq!(file_ids(space), BTreeSet::from([first_id, second_id]));
            Ok(())
        })
        .unwrap();
        reader
            .with_store(|store, signer, runtime| {
                let collection = open(store, DEFAULT_SCOPE_ID, authority)
                    .context("open the owner's Files collection")?;
                crate::storage::carry_facts(store, collection, signer);
                files_view_in(
                    store,
                    collection,
                    &NodeKey::Legacy(signer.clone()),
                    runtime,
                    None,
                    |_, _, _, space, _, _| {
                        assert_eq!(file_ids(space), BTreeSet::from([first_id, second_id]));
                        Ok(())
                    },
                )
            })
            .unwrap();
    }

    #[test]
    fn independent_commits_materialize_for_list_show_and_get() {
        let test_pile = TestPile::new();
        let storage = Storage::new(test_pile.path.clone(), None);
        let first =
            file_capability::stage(b"first file".to_vec(), "first.png", "image/png").unwrap();
        let second =
            file_capability::stage(b"second file".to_vec(), "second.txt", "text/plain").unwrap();
        let first_id = first.root().unwrap();
        let second_id = second.root().unwrap();

        with_legacy_fixture(&storage, |store, collection, signer| {
            store
                .commit(collection, signer, first)
                .context("commit first fixture")?;
            store
                .commit(collection, signer, second)
                .context("commit second fixture")?;
            // A raw commit is the worker's to carry.
            crate::storage::carry_facts(store, collection, signer);
            Ok(())
        })
        .unwrap();

        let first_out = test_pile.dir.join("first.png");
        let second_out = test_pile.dir.join("second.txt");
        with_files_view(&storage, |store, _, _, space, reader, rt| {
            assert_eq!(
                find!(
                    entity: Id,
                    pattern!(space, [{ ?entity @ metadata::tag: &KIND_FILE }])
                )
                .collect::<BTreeSet<_>>()
                .len(),
                2
            );
            cmd_list(space, reader, &[], None, 0)?;
            cmd_show(space, reader, &format!("{first_id:x}"))?;
            cmd_show(space, reader, &format!("{second_id:x}"))?;
            prepare_extraction(
                store,
                rt,
                space,
                reader,
                &format!("{first_id:x}"),
                Some(&first_out),
            )?
            .write()?;
            prepare_extraction(
                store,
                rt,
                space,
                reader,
                &format!("{second_id:x}"),
                Some(&second_out),
            )
        })
        .unwrap()
        .write()
        .unwrap();
        assert_eq!(fs::read(first_out).unwrap(), b"first file");
        assert_eq!(fs::read(second_out).unwrap(), b"second file");
    }

    /// A Files collection holding exactly `fragment`, carried into its views.
    fn committed(fragment: Fragment) -> (TestPile, Files) {
        let fixture = TestPile::new();
        let storage = Storage::new(fixture.path.clone(), None);
        with_legacy_fixture(&storage, |store, collection, signer| {
            store
                .commit(collection, signer, fragment)
                .context("commit fixture")?;
            crate::storage::carry_facts(store, collection, signer);
            Ok(())
        })
        .unwrap();
        (fixture, Files::with_storage(storage))
    }

    fn point(seconds: f64) -> file_capability::ImportTime {
        let instant = Epoch::from_tai_seconds(seconds);
        (instant, instant).try_to_inline().unwrap()
    }

    /// One staged file and one complete import of it from `path`.
    fn imported(path: &str) -> (Fragment, Id, Id) {
        let mut fragment =
            file_capability::stage(b"imported bytes".to_vec(), "report.txt", "text/plain").unwrap();
        let root = fragment.root().unwrap();
        let source_path = fragment.put::<blobencodings::UTF8String, _>(path.to_owned());
        let import = entity! {
            metadata::tag: &KIND_IMPORT,
            file::root: &root,
            file::imported_at: point(42.0),
            file::source_path: source_path,
        };
        let import_id = import.root().unwrap();
        fragment += import;
        (fragment, root, import_id)
    }

    #[test]
    fn offline_search_reads_file_metadata_without_the_original() {
        let path = "/server/archive/report.txt";
        let (mut staged, id, _) = imported(path);
        staged += entity! { ExclusiveId::force_ref(&id) @ file::tag: "annual" };
        let content = contents_of(staged.facts(), id)[0];

        // Keep all the import facts, but only the referenced text blobs.
        let mut local = Fragment::from(staged.facts().clone());
        for text in ["report.txt", "text/plain", "annual", path] {
            local.put::<blobencodings::UTF8String, _>(text.to_owned());
        }
        let (_pile, files) = committed(local);
        for query in ["REPORT", "text/plain", "annual"] {
            let hits = files.search_hits(query).unwrap().hits;
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].holder, fmt_id(id));
            assert_eq!(hits[0].content, handle_hex(content));
            assert_eq!(hits[0].name, "report.txt");
        }
        assert!(files.imports().unwrap().contains(path));
        let error = files.get(&fmt_id(id)).err().expect("original is absent");
        let missing = error
            .chain()
            .find_map(|e| e.downcast_ref::<MissingBlob>())
            .unwrap();
        assert_eq!(missing.handle.raw, content.raw);
    }

    fn directory(name: &str, children: Fragment) -> Fragment {
        let mut fragment = Fragment::empty();
        let name: TextHandle = fragment.put(name.to_owned());
        fragment += entity! {
            metadata::tag: &KIND_DIRECTORY,
            file::name: name,
            file::children*: children,
        };
        fragment
    }

    #[test]
    fn open_world_a_file_named_and_typed_twice_reads_every_observation() {
        let mut fragment =
            file_capability::stage(b"named".to_vec(), "record.txt", "text/plain").unwrap();
        let file_id = fragment.root().unwrap();
        let alternate = fragment.put::<blobencodings::UTF8String, _>("alternate.txt".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&file_id) @ file::name: alternate };
        let png = file_capability::media_type_fragment("image/png").unwrap();
        fragment += entity! { ExclusiveId::force_ref(&file_id) @ file::media_type*: png };
        let (_pile, files) = committed(fragment);

        let shown = files.show(&fmt_id(file_id)).unwrap();
        for line in [
            "Name:     alternate.txt\n",
            "Name:     record.txt\n",
            "MIME:     image/png\n",
            "MIME:     text/plain\n",
        ] {
            assert!(shown.contains(line), "{line:?} missing from\n{shown}");
        }
        // Each (name, media type) reading is its own row, sorted by name.
        let listed = files.list(&[], None).unwrap();
        let rows: Vec<&str> = listed.lines().collect();
        assert_eq!(rows.len(), 4, "{listed}");
        assert!(rows[0].contains("  alternate.txt  ") && rows[3].contains("  record.txt  "));
        let images = files.list(&[], Some("image/")).unwrap();
        assert_eq!(images.lines().count(), 2, "{images}");
        assert_eq!(files.search("alternate").unwrap().lines().count(), 2);
    }

    #[test]
    fn open_world_a_file_with_two_contents_shows_both_and_get_names_them() {
        let mut fragment =
            file_capability::stage(b"first".to_vec(), "record.txt", "text/plain").unwrap();
        let file_id = fragment.root().unwrap();
        let first = contents_of(fragment.facts(), file_id)[0];
        let second = fragment.put::<blobencodings::RawBytes, _>(b"second!".to_vec());
        fragment += entity! { ExclusiveId::force_ref(&file_id) @ file::content: second };
        let (_pile, files) = committed(fragment);

        let shown = files.show(&fmt_id(file_id)).unwrap();
        for handle in [first, second] {
            assert!(
                shown.contains(&format!("Hash:     {}\n", handle_hex(handle))),
                "{shown}"
            );
        }
        assert_eq!(files.list(&[], None).unwrap().lines().count(), 2);

        // The entity names two byte strings; get does not pick one.
        let error = format!("{:#}", files.get(&fmt_id(file_id)).unwrap_err());
        assert!(error.contains("2 contents"), "{error}");
        assert!(error.contains(&handle_hex(first)) && error.contains(&handle_hex(second)));
        let exported = files.get(&handle_hex(second)).unwrap();
        assert_eq!(exported.bytes.as_ref(), b"second!");
    }

    #[test]
    fn open_world_imports_read_conflicting_and_partial_observations() {
        // Two times and two source paths: every combination is a row.
        let (mut fragment, _, import_id) = imported("/tmp/report.txt");
        fragment += entity! { ExclusiveId::force_ref(&import_id) @ file::imported_at: point(43.0) };
        let alternate =
            fragment.put::<blobencodings::UTF8String, _>("/tmp/alternate.txt".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&import_id) @ file::source_path: alternate };
        // A second root.
        let other = file_capability::stage(b"other".to_vec(), "other.txt", "text/plain").unwrap();
        let other_id = other.root().unwrap();
        fragment += other;
        fragment += entity! { ExclusiveId::force_ref(&import_id) @ file::root: &other_id };
        // A partial import: a root but no time or path.
        let partial_id = Id::new([0x52; 16]).unwrap();
        fragment += entity! { ExclusiveId::force_ref(&partial_id) @
            metadata::tag: &KIND_IMPORT,
            file::root: &other_id,
        };
        // An import observed only by its kind.
        let bare_id = Id::new([0x54; 16]).unwrap();
        fragment += entity! { ExclusiveId::force_ref(&bare_id) @ metadata::tag: &KIND_IMPORT };
        let (_pile, files) = committed(fragment);

        let imports = files.imports().unwrap();
        let rows: Vec<&str> = imports.lines().collect();
        let short = &fmt_id(import_id)[..12];
        assert_eq!(
            rows.iter().filter(|row| row.starts_with(short)).count(),
            4,
            "{imports}"
        );
        assert!(
            rows.iter()
                .any(|row| row.starts_with(&fmt_id(partial_id)[..12]) && row.contains("  ?  ?")),
            "{imports}"
        );

        let shown = files.show(&fmt_id(import_id)).unwrap();
        for line in [
            "Source:   /tmp/alternate.txt\n",
            "Source:   /tmp/report.txt\n",
            &format!("Root:     {}\n", fmt_id(other_id)),
        ] {
            assert!(shown.contains(line), "{line:?} missing from\n{shown}");
        }
        assert_eq!(shown.matches("Root:").count(), 2, "{shown}");
        assert_eq!(shown.matches("Imported:").count(), 2, "{shown}");

        // tree follows every root.
        let tree = files.tree(&fmt_id(import_id), None).unwrap();
        assert!(
            tree.contains("report.txt") && tree.contains("other.txt"),
            "{tree}"
        );

        let bare = files.show(&fmt_id(bare_id)).unwrap();
        assert!(bare.starts_with("Type:     import\n"), "{bare}");
    }

    #[test]
    fn open_world_span_and_undecodable_times_are_read_or_skipped_not_fatal() {
        // A span on legacy file provenance is a span, not an error.
        let mut fragment =
            file_capability::stage(b"legacy".to_vec(), "legacy.txt", "text/plain").unwrap();
        let file_id = fragment.root().unwrap();
        let span: file_capability::ImportTime = (
            Epoch::from_tai_seconds(41.0),
            Epoch::from_tai_seconds(86_400.0 * 400.0),
        )
            .try_to_inline()
            .unwrap();
        fragment += entity! { ExclusiveId::force_ref(&file_id) @ file::imported_at: span };
        // A span on an import reads as its lower bound; an inverted interval
        // cannot be decoded and is skipped like any value a typed read
        // cannot decode.
        let (import, _, import_id) = imported("/tmp/report.txt");
        fragment += import;
        let inverted = {
            let late = point(86_400.0 * 800.0);
            let early = point(41.0);
            let mut raw = [0u8; 32];
            raw[..16].copy_from_slice(&late.raw[..16]);
            raw[16..].copy_from_slice(&early.raw[16..]);
            Inline::<inlineencodings::NsTAIInterval>::new(raw)
        };
        let odd_id = Id::new([0x55; 16]).unwrap();
        fragment += entity! { ExclusiveId::force_ref(&odd_id) @
            metadata::tag: &KIND_IMPORT,
            file::imported_at: inverted,
        };
        fragment += entity! { ExclusiveId::force_ref(&import_id) @ file::imported_at: span };
        let (_pile, files) = committed(fragment);

        assert!(files.list(&[], None).unwrap().contains("legacy.txt"));
        assert!(files
            .show(&fmt_id(file_id))
            .unwrap()
            .contains("Name:     legacy.txt"));
        let imports = files.imports().unwrap();
        assert!(
            imports
                .lines()
                .any(|row| row.starts_with(&fmt_id(odd_id)[..12]) && row.contains("  ?  ")),
            "{imports}"
        );
        let shown = files.show(&fmt_id(odd_id)).unwrap();
        assert!(!shown.contains("Imported:"), "{shown}");
    }

    #[test]
    fn open_world_provenance_and_roots_on_untyped_entities_are_ignored() {
        let mut fragment =
            file_capability::stage(b"typed".to_vec(), "typed.txt", "text/plain").unwrap();
        let root = fragment.root().unwrap();
        let unknown = Id::new([0x53; 16]).unwrap();
        let path = fragment.put::<blobencodings::UTF8String, _>("unknown:path".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&unknown) @
            file::source_path: path,
            file::imported_at: point(43.0),
            file::root: &root,
        };
        let (_pile, files) = committed(fragment);

        assert_eq!(files.list(&[], None).unwrap().lines().count(), 1);
        assert_eq!(files.imports().unwrap(), "(no imports)\n");
        assert!(files
            .show(&fmt_id(root))
            .unwrap()
            .contains("Name:     typed.txt"));
    }

    #[test]
    fn complete_import_reads_its_root_time_and_source() {
        let (fragment, root, import_id) = imported("/tmp/report.txt");
        let (_pile, files) = committed(fragment);
        assert_eq!(
            files.show(&fmt_id(import_id)).unwrap(),
            format!(
                "Type:     import\nEntity:   {}\nRoot:     {}\nImported: 1900-01-01\nSource:   /tmp/report.txt\n",
                fmt_id(import_id),
                fmt_id(root)
            )
        );
        assert_eq!(
            files.imports().unwrap(),
            format!(
                "{}  1900-01-01  /tmp/report.txt\n",
                &fmt_id(import_id)[..12]
            )
        );
    }

    #[test]
    fn set_valued_legacy_file_provenance_leaves_one_file_and_no_import() {
        let mut fragment =
            file_capability::stage(b"legacy bytes".to_vec(), "legacy.txt", "text/plain").unwrap();
        let file_id = fragment.root().unwrap();
        for (path, seconds) in [("mail:first", 41.0), ("mail:second", 42.0)] {
            let path = fragment.put::<blobencodings::UTF8String, _>(path.to_owned());
            fragment += entity! { ExclusiveId::force_ref(&file_id) @
                file::source_path: path,
                file::imported_at: point(seconds),
            };
        }
        let (_pile, files) = committed(fragment);
        assert_eq!(files.list(&[], None).unwrap().lines().count(), 1);
        assert_eq!(files.imports().unwrap(), "(no imports)\n");
    }

    #[test]
    fn open_world_an_empty_directory_is_a_directory() {
        let empty = directory("empty", Fragment::empty());
        let id = empty.root().unwrap();
        let (_pile, files) = committed(empty);
        assert_eq!(
            files.show(&fmt_id(id)).unwrap(),
            format!(
                "Type:     directory\nEntity:   {}\nName:     empty\nChildren: 0\n",
                fmt_id(id)
            )
        );
        assert_eq!(files.tree(&fmt_id(id), None).unwrap(), "empty/\n");
    }

    #[test]
    fn open_world_diff_reads_every_child_under_a_shared_name() {
        let one = file_capability::stage(b"one".to_vec(), "x.txt", "text/plain").unwrap();
        let two = file_capability::stage(b"two!".to_vec(), "x.txt", "text/plain").unwrap();
        let mut both = one.clone();
        both += two;
        let left = directory("dir", both);
        let right = directory("dir", one);
        let (left_id, right_id) = (left.root().unwrap(), right.root().unwrap());
        let mut fragment = left;
        fragment += right;
        let (_pile, files) = committed(fragment);

        let diff = files.diff(&fmt_id(left_id), &fmt_id(right_id)).unwrap();
        assert_eq!(
            diff, "  - dir/x.txt  (4 B)\n\n0 added, 1 removed, 0 modified\n",
            "{diff}"
        );
        let tree = files.tree(&fmt_id(left_id), None).unwrap();
        assert_eq!(tree.matches("x.txt").count(), 2, "{tree}");
    }

    #[test]
    fn cycle_in_the_directory_graph_is_shown_once_not_followed() {
        let inner = directory("inner", Fragment::empty());
        let inner_id = inner.root().unwrap();
        let outer = directory("outer", inner);
        let outer_id = outer.root().unwrap();
        let mut fragment = outer;
        fragment += entity! { ExclusiveId::force_ref(&inner_id) @ file::children: &outer_id };
        let (_pile, files) = committed(fragment);

        assert_eq!(
            files.tree(&fmt_id(outer_id), None).unwrap(),
            "outer/\n└── inner/\n    └── outer/  (cycle)\n"
        );
        let error = format!("{:#}", files.extract(&fmt_id(outer_id), None).unwrap_err());
        assert!(error.contains("cycle"), "{error}");
    }

    #[test]
    fn replaying_one_complete_fragment_is_idempotent() {
        let test_pile = TestPile::new();
        let storage = Storage::new(test_pile.path.clone(), None);
        let file = file_capability::stage(b"same".to_vec(), "same.txt", "text/plain").unwrap();
        let file_id = file.root().unwrap();

        with_legacy_fixture(&storage, |store, collection, signer| {
            let first = store
                .commit(collection, signer, file.clone())
                .context("first replay")?;
            // A raw commit is the worker's to carry; carrying after each
            // replay is what makes the view's count below an idempotence claim.
            crate::storage::carry_facts(store, collection, signer);
            let second = store
                .commit(collection, signer, file)
                .context("second replay")?;
            assert_eq!(first, second);
            crate::storage::carry_facts(store, collection, signer);
            Ok(())
        })
        .unwrap();

        with_files_view(&storage, |_, _, _, space, _reader, _rt| {
            assert_eq!(
                file_capability::resolve_selector(space, &format!("{file_id:x}"))?,
                file_id
            );
            assert_eq!(
                find!(
                    entity: Id,
                    pattern!(space, [{ ?entity @ metadata::tag: &KIND_FILE }])
                )
                .collect::<BTreeSet<_>>()
                .len(),
                1
            );
            Ok(())
        })
        .unwrap();
    }
}

#[cfg(test)]
mod residual_tests {
    use super::*;
    use crate::storage::residual_fixture::{
        is_fault, malformed_in, refuses_incomplete, storage, strand_in, unrelated_fragment,
    };

    /// A foundation of the collection is stranded on another host: adding a
    /// file reads nothing, the reads answer over what is here and name it,
    /// and the cross-faculty search source refuses the partial read as the
    /// other sources there do.
    #[test]
    fn reads_and_appends_go_on_while_a_files_foundation_is_away() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let files = Files::with_storage(storage.clone());
        let first = files
            .add_bytes(
                anybytes::Bytes::from(b"resident".to_vec()),
                "resident.txt",
                "text/plain",
                &["kept".to_owned()],
            )
            .unwrap();
        let away = strand_in(&storage, DEFAULT_SCOPE_ID, unrelated_fragment());
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));

        let second = files
            .add_bytes(
                anybytes::Bytes::from(b"added meanwhile".to_vec()),
                "meanwhile.txt",
                "text/plain",
                &[],
            )
            .unwrap();

        let listed = files.list(&[], None).unwrap();
        assert!(
            listed.contains("resident.txt") && listed.contains("meanwhile.txt"),
            "{listed}"
        );
        assert!(named(&listed.notes), "{:?}", listed.notes);
        let shown = files.show(&format!("{first:x}")).unwrap();
        assert!(named(&shown.notes));
        let got = files.get(&format!("{second:x}")).unwrap();
        assert_eq!(got.value.bytes.as_ref(), b"added meanwhile");
        assert!(named(&got.notes));
        assert!(named(&files.search("resident").unwrap().notes));
        assert!(named(&files.imports().unwrap().notes));
        assert_eq!(files.file_entity(&format!("{first:x}")).unwrap(), first);

        // Not finding a file while a foundation is away says so.
        let missing = format!("{:x}", genid().id);
        let error = files.show(&missing).unwrap_err();
        assert!(format!("{error:#}").contains(&away), "{error:#}");
        // An exact id resolves to its reference without a lookup.
        assert!(files.resolve(&[missing]).unwrap()[0].is_ok());

        // One source of the cross-faculty search reads completely.
        let error = files.search_hits("resident").err().unwrap();
        assert!(refuses_incomplete(&error, &away), "{error:#}");
        storage.close().unwrap();
    }

    #[test]
    fn files_name_raw_pending_but_reject_malformed_selected_attachments() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let files = Files::with_storage(storage.clone());
        files
            .add_bytes(
                anybytes::Bytes::from(b"resident".to_vec()),
                "resident.txt",
                "text/plain",
                &[],
            )
            .unwrap();
        let pending = malformed_in(&storage, DEFAULT_SCOPE_ID);
        assert!(files
            .list(&[], None)
            .unwrap()
            .notes
            .iter()
            .any(|note| note.contains(&pending)));
        crate::storage::residual_fixture::malformed_attachment_in(&storage, DEFAULT_SCOPE_ID);
        let fault = |error: anyhow::Error| assert!(is_fault(&error), "{error:#}");
        fault(files.list(&[], None).unwrap_err());
        fault(files.search("resident").unwrap_err());
        storage.close().unwrap();
    }

    #[test]
    fn import_and_directory_tags_surface_in_list_search_show_and_survive_cycles() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let files = Files::with_storage(storage.clone());

        let collect_out = |run: &mut dyn FnMut(&mut Out<'_>) -> Result<()>| -> String {
            let mut text = String::new();
            let mut sink = |part: crate::out::Part| {
                if let crate::out::Part::Text { text: chunk, .. } = part {
                    text.push_str(&chunk);
                }
                Ok(())
            };
            run(&mut Out::new(&mut sink)).unwrap();
            text
        };

        // 1. Single-file path import with tags (the ordinary files_add flow).
        let single_path = directory.path().join("unf01_rules.pdf");
        fs::write(&single_path, b"%PDF-1.4 unfathomable").unwrap();
        let add_text = collect_out(&mut |out| {
            files.add_path(
                &single_path,
                Some("application/pdf"),
                &["unfathomable".to_owned(), "rules".to_owned()],
                false,
                out,
            )
        });
        let import_id = add_text
            .lines()
            .find_map(|line| line.strip_prefix("Import: "))
            .unwrap()
            .trim()
            .to_owned();
        let file_id = files.file_entity(&import_id).unwrap();

        let listed = files
            .list(&["unfathomable".to_owned()], None)
            .unwrap()
            .value;
        assert!(listed.contains("unf01_rules.pdf"), "{listed}");
        assert!(listed.contains("[rules, unfathomable]"), "{listed}");

        let searched = files.search("unfathomable").unwrap().value;
        assert!(searched.contains("unf01_rules.pdf"), "{searched}");
        let hits = files.search_hits("unfathomable").unwrap().hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].tags,
            vec!["rules".to_owned(), "unfathomable".to_owned()]
        );

        let shown_file = files.show(&format!("{file_id:x}")).unwrap().value;
        assert!(
            shown_file.contains("Tags:     rules, unfathomable"),
            "{shown_file}"
        );

        // Tagging the import ID later propagates to file reads immediately too.
        let _ = collect_out(&mut |out| files.tag(&import_id, "boardgames", out));
        assert!(files
            .list(&["boardgames".to_owned()], None)
            .unwrap()
            .value
            .contains("unf01_rules.pdf"));
        assert!(files
            .search("boardgames")
            .unwrap()
            .value
            .contains("unf01_rules.pdf"));

        // 2. Directory tree import propagates its import tags to nested files.
        let tree_root = directory.path().join("campaign");
        let sub = tree_root.join("handouts");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("letter.txt"), b"from grasberg").unwrap();
        let _ = collect_out(&mut |out| {
            files.add_path(&tree_root, None, &["vaesen-pack".to_owned()], false, out)
        });
        let tree_listed = files.list(&["vaesen-pack".to_owned()], None).unwrap().value;
        assert!(tree_listed.contains("letter.txt"), "{tree_listed}");
        assert!(!tree_listed.contains("unf01_rules.pdf"), "{tree_listed}");
        let tree_searched = files.search("vaesen-pack").unwrap().value;
        assert!(tree_searched.contains("letter.txt"), "{tree_searched}");

        // 3. Direct add_bytes (files_fetch path) tags surface in list and search.
        files
            .add_bytes(
                anybytes::Bytes::from(b"fetched bytes".to_vec()),
                "fetched.txt",
                "text/plain",
                &["fetched-tag".to_owned()],
            )
            .unwrap();
        assert!(files
            .list(&["fetched-tag".to_owned()], None)
            .unwrap()
            .value
            .contains("fetched.txt"));
        assert!(files
            .search("fetched-tag")
            .unwrap()
            .value
            .contains("fetched.txt"));

        // 4. Cyclic directory graph terminates cleanly and still finds tags.
        let dir_a = genid();
        let dir_b = genid();
        let cyclic_file =
            file_capability::stage(b"cyclic".to_vec(), "cyclic.txt", "text/plain").unwrap();
        let cyclic_file_id = cyclic_file.root().unwrap();
        let mut cyclic_frag = cyclic_file;
        cyclic_frag += entity! {
            &dir_a @
            metadata::tag: &KIND_DIRECTORY,
            file::name: "a",
            file::children*: [dir_b.id, cyclic_file_id],
        };
        cyclic_frag += entity! {
            &dir_b @
            metadata::tag: &KIND_DIRECTORY,
            file::name: "b",
            file::children: &dir_a,
        };
        cyclic_frag += entity! {
            metadata::tag: &KIND_IMPORT,
            file::root: &dir_a,
            file::tag: "cyclic-tag",
        };
        files.publish(cyclic_frag).unwrap();
        assert!(files
            .list(&["cyclic-tag".to_owned()], None)
            .unwrap()
            .value
            .contains("cyclic.txt"));
        assert!(files
            .search("cyclic-tag")
            .unwrap()
            .value
            .contains("cyclic.txt"));
        storage.close().unwrap();
    }

    #[test]
    fn list_limited_bounds_output_and_states_scope() {
        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("files-limit.pile");
        let key_path = dir.path().join("files.key");
        std::fs::File::create(&pile_path).unwrap();
        triblespace::core::signing_key_file::init_typed(
            &key_path,
            triblespace::core::signing::SCHEME_ML_DSA_44,
        )
        .unwrap();
        let storage = Storage::shared_local(pile_path, Some(key_path));
        let files = Files::with_storage(storage.clone());

        for name in ["a.txt", "b.txt", "c.txt"] {
            files
                .add_bytes(
                    anybytes::Bytes::from(format!("body-{name}").into_bytes()),
                    name,
                    "text/plain",
                    &[],
                )
                .unwrap();
        }

        let limited = files.list_limited(&[], None, 2).unwrap().value;
        assert!(
            limited.contains("showing first 2 matching file row(s); more exist"),
            "{limited}"
        );
        let data_lines = limited
            .lines()
            .filter(|line| !line.starts_with("(showing first "))
            .count();
        assert_eq!(data_lines, 2, "{limited}");

        let all = files.list_limited(&[], None, 0).unwrap().value;
        assert!(!all.contains("showing first"), "{all}");
        assert_eq!(all.lines().count(), 3, "{all}");
        let empty_mime_capped = files.list_limited(&[], Some(""), 2).unwrap().value;
        assert!(
            empty_mime_capped.contains("showing first 2 matching file row(s); more exist"),
            "{empty_mime_capped}"
        );
        storage.close().unwrap();
    }

    #[test]
    fn list_limited_respects_filters_and_multi_reading_rows_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("files-limit-exact.pile");
        let key_path = dir.path().join("files.key");
        std::fs::File::create(&pile_path).unwrap();
        triblespace::core::signing_key_file::init_typed(
            &key_path,
            triblespace::core::signing::SCHEME_ML_DSA_44,
        )
        .unwrap();
        let storage = Storage::shared_local(pile_path, Some(key_path));
        let files = Files::with_storage(storage.clone());

        // Populate matching and non-matching files across tags and MIMEs so
        // non-matching entities exist after matching ones in find! order.
        for i in 0..8 {
            let is_wanted = i == 0 || i == 3;
            let tags: &[String] = if is_wanted {
                &["wanted".to_owned()]
            } else {
                &["other".to_owned()]
            };
            let mime = if is_wanted { "image/png" } else { "text/plain" };
            files
                .add_bytes(
                    anybytes::Bytes::from(format!("payload-{i}").into_bytes()),
                    &format!("f{i}.bin"),
                    mime,
                    tags,
                )
                .unwrap();
        }

        // Exact fit under tag filter: 2 matching + 6 non-matching must NOT warn.
        let tag_exact = files
            .list_limited(&["wanted".to_owned()], None, 2)
            .unwrap()
            .value;
        assert!(!tag_exact.contains("more exist"), "{tag_exact}");
        assert_eq!(tag_exact.lines().count(), 2, "{tag_exact}");

        // Exact fit under MIME filter: 2 image/png + 6 text/plain must NOT warn.
        let mime_exact = files.list_limited(&[], Some("image/"), 2).unwrap().value;
        assert!(!mime_exact.contains("more exist"), "{mime_exact}");
        assert_eq!(mime_exact.lines().count(), 2, "{mime_exact}");

        // Cap below filtered match count MUST warn.
        let mime_one = files.list_limited(&[], Some("image/"), 1).unwrap().value;
        assert!(
            mime_one.contains("showing first 1 matching file row(s); more exist"),
            "{mime_one}"
        );

        // Single file with two observed names: limit=1 emits 1 row + footer,
        // limit=2 emits both rows with no footer.
        with_files_access(&storage, true, |writer, collection, _| {
            let mut frag = Fragment::empty();
            let content: FileHandle = frag.put(b"multi-reading".to_vec());
            let name_a: TextHandle = frag.put("alpha.txt");
            let name_b: TextHandle = frag.put("beta.txt");
            let mt = entity! {
                metadata::tag: &crate::schemas::files::KIND_MEDIA_TYPE,
                metadata::name: "text/csv",
            };
            let mt_id = mt.root().unwrap();
            frag += mt;
            frag += entity! {
                metadata::tag: &KIND_FILE,
                file::content: content,
                file::name: name_a,
                file::name: name_b,
                file::media_type: &mt_id,
                file::tag: "multi",
            };
            writer.commit(collection, frag)?;
            ensure_files_after_commit(writer, collection)
        })
        .unwrap();

        let multi_one = files
            .list_limited(&["multi".to_owned()], None, 1)
            .unwrap()
            .value;
        assert!(
            multi_one.contains("showing first 1 matching file row(s); more exist"),
            "{multi_one}"
        );
        assert_eq!(
            multi_one
                .lines()
                .filter(|line| !line.starts_with("(showing first "))
                .count(),
            1,
            "{multi_one}"
        );
        let multi_two = files
            .list_limited(&["multi".to_owned()], None, 2)
            .unwrap()
            .value;
        assert!(!multi_two.contains("more exist"), "{multi_two}");
        assert_eq!(multi_two.lines().count(), 2, "{multi_two}");

        storage.close().unwrap();
    }
}
