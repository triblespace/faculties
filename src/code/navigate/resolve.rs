//! Syntactic Rust name resolution over file text, for one selected occurrence.
//!
//! This is what the binding a navigation answer reports rests on, so its
//! limits are the answer's limits and they are stated here once:
//!
//! - Rust 2018 path rules as a parser sees them: a module's own items, its
//!   `use` declarations (aliases, `self`, groups, re-exports followed through
//!   other modules), `crate`/`self`/`super`, and the package's own crate name.
//!   A glob import resolves only when its target module is in this scan and
//!   defines the name.
//! - The module tree comes from file paths: `src/lib.rs` and `src/main.rs` are
//!   roots, `src/a/b.rs` and `src/a/b/mod.rs` are `a::b`, `src/bin/x.rs`,
//!   `tests/x.rs`, `examples/x.rs` and `benches/x.rs` are roots of their own,
//!   and inline `mod` nests. `#[path]` modules are reported, not followed.
//! - Local bindings (parameters, `let`, closure, `match`, `for`, `if let`) and
//!   generic parameters shadow items, scoped by block. A single upper-case
//!   identifier in a pattern is taken as a constant or variant, not a binding.
//! - NOT done, and reported as unresolved with the reason: method calls
//!   (receiver types), associated items on structs and traits, `Self`,
//!   anything inside macro tokens, macro names, items from other crates,
//!   `cfg` selection, and macro-generated items.
//!
//! Nothing here was checked by a compiler. A resolved answer says which
//! declaration these rules bind the spelling to; rustc may disagree where the
//! rules above stop.
//!
//! Like [`crate::code::extract`], this module names no pile type in any
//! signature: it reads file text through [`Sources`] and returns plain values.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use proc_macro2::{LineColumn, Span, TokenStream, TokenTree};
use syn::visit::{self, Visit};

/// File text by repo-relative path, within ONE revision.
pub trait Sources {
    /// The text of `path`, or `None` when this revision holds no such file.
    fn source(&mut self, path: &str) -> Option<String>;

    /// Whether this revision holds `path`, without needing its text.
    fn exists(&mut self, path: &str) -> bool {
        self.source(path).is_some()
    }
}

/// One fact about a revision a binding relied on, other than its own file.
///
/// A binding is a pure function of these facts. They are deliberately
/// LOGICAL rather than textual: a comment or a function body edited in a
/// file the resolution passed through changes no `Name` outcome, so the
/// stored binding stays the same entity, while a changed import, a new item
/// of the same name or a moved module does change one.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Dep {
    /// This repo-relative path exists in the revision.
    Present(String),
    /// This repo-relative path does not.
    Absent(String),
    /// In file `path`, inline module `module` (`a::b`, empty at file level),
    /// the name `name` has this local outcome: what that file itself declares
    /// or imports under it (see [`local_outcome`]).
    Name {
        path: String,
        module: String,
        name: String,
        outcome: String,
    },
}

impl Dep {
    pub fn path(&self) -> &str {
        match self {
            Dep::Present(path) | Dep::Absent(path) => path,
            Dep::Name { path, .. } => path,
        }
    }
}

std::thread_local! {
    static RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Bindings computed on the current thread. Readers of stored bindings assert
/// this does not move during a query, which checks "no resolution at query
/// time" without serializing parallel tests across threads.
pub fn resolutions() -> usize {
    RESOLUTIONS.with(std::cell::Cell::get)
}

impl Sources for HashMap<String, String> {
    fn source(&mut self, path: &str) -> Option<String> {
        self.get(path).cloned()
    }
}

/// A 1-based line, 1-based character column position.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Pos {
    pub line: u64,
    pub column: u64,
}

/// A source range in one file, end exclusive, 1-based.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Site {
    pub path: String,
    pub start: Pos,
    pub end: Pos,
}

impl Site {
    pub fn label(&self) -> String {
        format!(
            "{}:{}:{}-{}:{}",
            self.path, self.start.line, self.start.column, self.end.line, self.end.column
        )
    }
}

/// How an occurrence uses the path it spells.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Role {
    Call,
    Path,
    Type,
    Pattern,
    StructLiteral,
    Import,
    Bound,
    Definition,
    /// An enum variant's own name, spelled `Enum::Variant`.
    Variant,
    Method,
    MacroName,
    MacroToken,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Call => "call",
            Role::Path => "path",
            Role::Type => "type",
            Role::Pattern => "pattern",
            Role::StructLiteral => "struct",
            Role::Import => "import",
            Role::Bound => "bound",
            Role::Definition => "definition",
            Role::Variant => "variant",
            Role::Method => "method",
            Role::MacroName => "macro",
            Role::MacroToken => "macro-token",
        }
    }
}

/// A declaration the rules bound a spelling to.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Target {
    /// `crate-root-file::module::name`, e.g. `src/lib.rs::alpha::helper`.
    pub qualified: String,
    pub kind: &'static str,
    pub name: String,
    /// The declared name's own range.
    pub site: Site,
    /// Where the declaration lives, independent of the file's bytes: the
    /// file, the inline module inside it, and the declared name
    /// (`Enum::Variant` for a variant, empty for a module itself).
    pub file: String,
    pub module: String,
    pub declared: String,
}

/// Why a spelling did not bind to a declaration in this revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Reason {
    /// `x.name()`: needs the receiver's type.
    Method,
    /// Inside a macro invocation's tokens, or a macro's own name.
    Macro,
    /// Several declarations fit (two globs, or two items of one name).
    Ambiguous,
    /// A glob import exists whose target is not in this revision.
    Glob,
    /// The path leaves this package (std, a dependency, a workspace sibling).
    External,
    /// `Type::item`, `Self`, `<T as Trait>::item`: needs type information.
    Associated,
    /// A `mod` with a `#[path]` attribute.
    PathAttribute,
    /// No rule applied and nothing of that name is in scope.
    NotFound,
}

impl Reason {
    pub fn name(self) -> &'static str {
        match self {
            Reason::Method => "method",
            Reason::Macro => "macro",
            Reason::Ambiguous => "ambiguous",
            Reason::Glob => "glob",
            Reason::External => "external",
            Reason::Associated => "associated",
            Reason::PathAttribute => "path-attribute",
            Reason::NotFound => "not-found",
        }
    }
}

/// What one selected occurrence resolves to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Binding {
    /// The rules bind the spelling to this declaration, via these steps.
    Item { target: Target, steps: Vec<String> },
    /// A local variable, parameter or generic, declared at `site`.
    Local { site: Site },
    /// Not bound; `candidates` lists declarations that could be meant when
    /// the reason is [`Reason::Ambiguous`].
    Unresolved {
        reason: Reason,
        detail: String,
        candidates: Vec<Target>,
    },
}

/// One spelled occurrence the walker found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Occurrence {
    pub role: Role,
    /// The path's segments up to and including this one.
    pub segments: Vec<String>,
    pub leading_colon: bool,
    /// The selected segment's own range.
    pub site: Site,
    /// Set when the first segment is a local binding at this point.
    pub local: Option<Site>,
    /// Inline modules enclosing the occurrence, outermost first.
    pub module: Vec<String>,
    /// The qualified-self of `<T as Trait>::x`, which this resolver does not follow.
    pub qualified_self: bool,
    /// For an import leaf: the name the import binds (the alias, if renamed).
    pub binds: Option<String>,
}

impl Occurrence {
    pub fn spelling(&self) -> &str {
        self.segments.last().map(String::as_str).unwrap_or("")
    }
}

// ── the module tree, from file paths ────────────────────────────────────

/// A crate root: its directory inside the repo and its root file.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct Root {
    dir: String,
    file: String,
}

/// Which module a repo-relative file is, if this layout is one we model.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct FileModule {
    root: Root,
    path: Vec<String>,
}

fn join_dir(dir: &str, rest: &str) -> String {
    if dir.is_empty() {
        rest.to_owned()
    } else {
        format!("{dir}/{rest}")
    }
}

fn split_dir<'a>(path: &'a str, marker: &str) -> Option<(&'a str, &'a str)> {
    let needle = format!("{marker}/");
    if let Some(rest) = path.strip_prefix(&needle) {
        return Some(("", rest));
    }
    let inner = format!("/{marker}/");
    path.rfind(&inner)
        .map(|at| (&path[..at], &path[at + inner.len()..]))
}

fn file_module(path: &str, sources: &mut dyn Sources) -> Option<FileModule> {
    if !path.ends_with(".rs") {
        return None;
    }
    for marker in ["tests", "examples", "benches"] {
        if let Some((dir, rest)) = split_dir(path, marker) {
            if !rest.contains('/') {
                return Some(FileModule {
                    root: Root {
                        dir: dir.to_owned(),
                        file: path.to_owned(),
                    },
                    path: Vec::new(),
                });
            }
        }
    }
    let (dir, rest) = split_dir(path, "src")?;
    if let Some(bin) = rest.strip_prefix("bin/") {
        let mut parts: Vec<&str> = bin.trim_end_matches(".rs").split('/').collect();
        if parts.len() == 1 {
            return Some(FileModule {
                root: Root {
                    dir: dir.to_owned(),
                    file: path.to_owned(),
                },
                path: Vec::new(),
            });
        }
        let root_file = join_dir(dir, &format!("src/bin/{}/main.rs", parts[0]));
        if parts.last() == Some(&"mod") {
            parts.pop();
        }
        if path == root_file {
            return Some(FileModule {
                root: Root {
                    dir: dir.to_owned(),
                    file: root_file,
                },
                path: Vec::new(),
            });
        }
        return Some(FileModule {
            root: Root {
                dir: dir.to_owned(),
                file: root_file,
            },
            path: parts[1..].iter().map(|part| (*part).to_owned()).collect(),
        });
    }
    if rest == "lib.rs" || rest == "main.rs" {
        return Some(FileModule {
            root: Root {
                dir: dir.to_owned(),
                file: path.to_owned(),
            },
            path: Vec::new(),
        });
    }
    let lib = join_dir(dir, "src/lib.rs");
    let root_file = if sources.exists(&lib) {
        lib
    } else {
        join_dir(dir, "src/main.rs")
    };
    let mut parts: Vec<String> = rest
        .trim_end_matches(".rs")
        .split('/')
        .map(str::to_owned)
        .collect();
    if parts.last().map(String::as_str) == Some("mod") {
        parts.pop();
    }
    Some(FileModule {
        root: Root {
            dir: dir.to_owned(),
            file: root_file,
        },
        path: parts,
    })
}

/// The crate name other roots of the same package spell this package's
/// library by: `[lib] name`, else `[package] name`, hyphens as underscores.
fn package_lib_name(root: &Root, sources: &mut dyn Sources) -> Option<String> {
    let lib = join_dir(&root.dir, "src/lib.rs");
    if !sources.exists(&lib) {
        return None;
    }
    let manifest = sources.source(&join_dir(&root.dir, "Cargo.toml"))?;
    manifest_lib_name(&manifest)
}

/// The library crate name a manifest's text states, if any: what the
/// `[lib]` name fact of that `Cargo.toml` records.
fn manifest_lib_name(manifest: &str) -> Option<String> {
    let value: toml::Value = toml::from_str(manifest).ok()?;
    let name = value
        .get("lib")
        .and_then(|lib| lib.get("name"))
        .or_else(|| value.get("package").and_then(|package| package.get("name")))
        .and_then(toml::Value::as_str)?;
    Some(name.replace('-', "_"))
}

// ── one module's names ─────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Def {
    kind: &'static str,
    name: String,
    site: Site,
    /// For a `mod x;` or `mod x { }` declaration: whether it carries `#[path]`.
    path_attribute: bool,
    /// For a `mod x { }`: its items are inline, not in another file.
    inline_content: bool,
    /// For enums: variant names with their sites.
    variants: Vec<(String, Site)>,
}

#[derive(Clone, Debug)]
struct UseEntry {
    /// The name this import binds, or `None` for a glob.
    name: Option<String>,
    /// The path as written, without a trailing `self`.
    path: Vec<String>,
    leading_colon: bool,
    site: Site,
}

#[derive(Clone, Debug, Default)]
struct ModuleNames {
    defs: Vec<Def>,
    uses: Vec<UseEntry>,
}

/// A parsed file, kept for one command only.
pub(crate) struct Parsed {
    pub(crate) file: syn::File,
    pub(crate) line_offset: u64,
}

/// rustc's shebang rule, as in [`crate::code::extract`].
fn strip_shebang(source: &str) -> (&str, u64) {
    if source.starts_with("#!") && !source.starts_with("#![") {
        let end = source.find('\n').map(|at| at + 1).unwrap_or(source.len());
        return (&source[end..], 1);
    }
    (source, 0)
}

fn to_pos(at: LineColumn, offset: u64) -> Pos {
    Pos {
        line: at.line as u64 + offset,
        column: at.column as u64 + 1,
    }
}

pub(crate) fn site_of(path: &str, span: Span, offset: u64) -> Site {
    Site {
        path: path.to_owned(),
        start: to_pos(span.start(), offset),
        end: to_pos(span.end(), offset),
    }
}

fn has_path_attribute(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("path"))
}

fn module_items<'a>(file: &'a syn::File, inline: &[String]) -> Option<&'a [syn::Item]> {
    let mut items: &[syn::Item] = &file.items;
    for name in inline {
        items = items.iter().find_map(|item| match item {
            syn::Item::Mod(module) if module.ident == name.as_str() => {
                module.content.as_ref().map(|(_, items)| items.as_slice())
            }
            _ => None,
        })?;
    }
    Some(items)
}

fn flatten_use(
    tree: &syn::UseTree,
    prefix: &mut Vec<String>,
    leading_colon: bool,
    path: &str,
    offset: u64,
    out: &mut Vec<UseEntry>,
) {
    match tree {
        syn::UseTree::Path(node) => {
            prefix.push(node.ident.to_string());
            flatten_use(&node.tree, prefix, leading_colon, path, offset, out);
            prefix.pop();
        }
        syn::UseTree::Name(node) => {
            let name = node.ident.to_string();
            if name == "self" {
                if let Some(last) = prefix.last() {
                    out.push(UseEntry {
                        name: Some(last.clone()),
                        path: prefix.clone(),
                        leading_colon,
                        site: site_of(path, node.ident.span(), offset),
                    });
                }
                return;
            }
            let mut full = prefix.clone();
            full.push(name.clone());
            out.push(UseEntry {
                name: Some(name),
                path: full,
                leading_colon,
                site: site_of(path, node.ident.span(), offset),
            });
        }
        syn::UseTree::Rename(node) => {
            let mut full = prefix.clone();
            let original = node.ident.to_string();
            if original != "self" {
                full.push(original);
            }
            let alias = node.rename.to_string();
            if alias == "_" {
                return;
            }
            out.push(UseEntry {
                name: Some(alias),
                path: full,
                leading_colon,
                site: site_of(path, node.rename.span(), offset),
            });
        }
        syn::UseTree::Glob(node) => out.push(UseEntry {
            name: None,
            path: prefix.clone(),
            leading_colon,
            site: site_of(path, node.star_token.spans[0], offset),
        }),
        syn::UseTree::Group(node) => {
            for tree in &node.items {
                flatten_use(tree, prefix, leading_colon, path, offset, out);
            }
        }
    }
}

fn module_names(items: &[syn::Item], path: &str, offset: u64) -> ModuleNames {
    let mut names = ModuleNames::default();
    for item in items {
        let (kind, ident, attrs, variants): (&'static str, &syn::Ident, &[syn::Attribute], Vec<_>) =
            match item {
                syn::Item::Fn(node) => ("fn", &node.sig.ident, &node.attrs, Vec::new()),
                syn::Item::Struct(node) => ("struct", &node.ident, &node.attrs, Vec::new()),
                syn::Item::Enum(node) => (
                    "enum",
                    &node.ident,
                    &node.attrs,
                    node.variants
                        .iter()
                        .map(|variant| {
                            (
                                variant.ident.to_string(),
                                site_of(path, variant.ident.span(), offset),
                            )
                        })
                        .collect(),
                ),
                syn::Item::Union(node) => ("union", &node.ident, &node.attrs, Vec::new()),
                syn::Item::Trait(node) => ("trait", &node.ident, &node.attrs, Vec::new()),
                syn::Item::Type(node) => ("type", &node.ident, &node.attrs, Vec::new()),
                syn::Item::Const(node) => ("const", &node.ident, &node.attrs, Vec::new()),
                syn::Item::Static(node) => ("static", &node.ident, &node.attrs, Vec::new()),
                syn::Item::Mod(node) => ("mod", &node.ident, &node.attrs, Vec::new()),
                syn::Item::Use(node) => {
                    flatten_use(
                        &node.tree,
                        &mut Vec::new(),
                        node.leading_colon.is_some(),
                        path,
                        offset,
                        &mut names.uses,
                    );
                    continue;
                }
                _ => continue,
            };
        names.defs.push(Def {
            kind,
            name: ident.to_string(),
            site: site_of(path, ident.span(), offset),
            path_attribute: kind == "mod" && has_path_attribute(attrs),
            inline_content: matches!(item, syn::Item::Mod(node) if node.content.is_some()),
            variants,
        });
    }
    names
}

// ── the resolver ───────────────────────────────────────────────────────

/// What a path prefix currently denotes while resolution walks it.
#[derive(Clone, Debug)]
enum Entity {
    Module(FileModule, Vec<String>, Site),
    Item(Target, Vec<(String, Site)>),
}

type Outcome = Result<(Entity, Vec<String>), (Reason, String, Vec<Target>)>;

/// Resolution over one revision's files, with a per-command parse memo.
///
/// The memo is a parser's cache keyed by path within ONE revision. Nothing
/// queries it, and it is dropped with the resolver.
pub struct Resolver<'s> {
    sources: &'s mut dyn Sources,
    /// `(present, parsed)` per path: a present file can still fail to parse.
    parsed: HashMap<String, (bool, Option<Rc<Parsed>>)>,
    /// Lookups in progress, so a glob cycle ends instead of recursing.
    active: HashSet<(String, String)>,
    /// How many lookups the cycle guard cut short; a memo is not kept for
    /// a lookup that a cut may have truncated.
    cuts: usize,
    /// What the binding being computed has depended on so far.
    deps: BTreeSet<Dep>,
    lookups: HashMap<(String, String), Memo>,
    names: HashMap<(String, String), Rc<ModuleNames>>,
    files: HashMap<String, (Option<FileModule>, BTreeSet<Dep>)>,
    packages: HashMap<String, (Option<String>, BTreeSet<Dep>)>,
}

type Looked = Result<Option<Entity>, (Reason, String, Vec<Target>)>;

#[derive(Clone)]
struct Memo {
    result: Looked,
    steps: Vec<String>,
    deps: BTreeSet<Dep>,
}

/// A [`Sources`] whose existence checks are recorded as dependencies. Text it
/// hands out is not: what a resolution reads from a file is recorded as the
/// [`Dep::Name`] outcomes it used.
struct Recording<'a> {
    inner: &'a mut dyn Sources,
    deps: &'a mut BTreeSet<Dep>,
}

impl Sources for Recording<'_> {
    fn source(&mut self, path: &str) -> Option<String> {
        self.inner.source(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        let present = self.inner.exists(path);
        self.deps.insert(if present {
            Dep::Present(path.to_owned())
        } else {
            Dep::Absent(path.to_owned())
        });
        present
    }
}

const MAX_DEPTH: usize = 16;

impl<'s> Resolver<'s> {
    pub fn new(sources: &'s mut dyn Sources) -> Self {
        Self {
            sources,
            parsed: HashMap::new(),
            active: HashSet::new(),
            cuts: 0,
            deps: BTreeSet::new(),
            lookups: HashMap::new(),
            names: HashMap::new(),
            files: HashMap::new(),
            packages: HashMap::new(),
        }
    }

    fn recording(&mut self) -> Recording<'_> {
        Recording {
            inner: &mut *self.sources,
            deps: &mut self.deps,
        }
    }

    /// The parsed file, memoised. Records nothing: what a resolution uses
    /// from a file is recorded as the outcomes it read ([`Dep::Name`]) and
    /// the file's existence ([`Resolver::present`]).
    fn parse(&mut self, path: &str) -> Option<Rc<Parsed>> {
        self.load(path).1
    }

    /// Borrow a file's already-memoised `syn::File` parse so sibling ingest
    /// passes (such as [`super::methods`]) reuse the exact same parse without
    /// reparsing source text.
    pub(crate) fn parsed_file(&mut self, path: &str) -> Option<Rc<Parsed>> {
        self.load(path).1
    }

    /// Resolve a syntactic path in `(file, inline_module)` using this resolver's
    /// full module/import/alias rules, returning the canonical in-revision
    /// [`Target`] when uniquely resolved.
    /// Resolve a syntactic `syn::Path` in `(file, module)` using this
    /// resolver's exact module-tree, `use`-alias, re-export, and glob scope,
    /// returning both the target (if an in-revision item) and every cross-file
    /// [`Dep`] read during that lookup.
    pub(crate) fn resolve_path_target_scoped(
        &mut self,
        file: &str,
        module: &[String],
        syn_path: &syn::Path,
        role: Role,
    ) -> (Option<Target>, BTreeSet<Dep>) {
        let segments: Vec<String> = syn_path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        self.resolve_segments_target_scoped(
            file,
            module,
            &segments,
            syn_path.leading_colon.is_some(),
            role,
        )
    }

    /// Like [`Self::resolve_path_target_scoped`], returning both cross-file
    /// dependencies (for incremental provenance storage) and all observed
    /// dependencies including same-file `Dep::Name` outcomes (for local
    /// `use`-alias shadowing checks on primitives and std paths).
    pub(crate) fn resolve_path_target_with_all_deps(
        &mut self,
        file: &str,
        module: &[String],
        syn_path: &syn::Path,
        role: Role,
    ) -> (Option<Target>, BTreeSet<Dep>, BTreeSet<Dep>) {
        let segments: Vec<String> = syn_path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        self.resolve_segments_target_with_all_deps(
            file,
            module,
            &segments,
            syn_path.leading_colon.is_some(),
            role,
        )
    }

    /// Like [`Self::resolve_path_target_with_all_deps`], over explicit path segments.
    pub(crate) fn resolve_segments_target_with_all_deps(
        &mut self,
        file: &str,
        module: &[String],
        segments: &[String],
        leading_colon: bool,
        role: Role,
    ) -> (Option<Target>, BTreeSet<Dep>, BTreeSet<Dep>) {
        if segments.is_empty() {
            return (None, BTreeSet::new(), BTreeSet::new());
        }
        let occ = Occurrence {
            role,
            segments: segments.to_vec(),
            leading_colon,
            site: Site {
                path: file.to_owned(),
                start: Pos { line: 1, column: 1 },
                end: Pos { line: 1, column: 1 },
            },
            local: None,
            module: module.to_vec(),
            qualified_self: false,
            binds: None,
        };
        self.deps.clear();
        let binding = self.resolve(&occ);
        let all_deps = std::mem::take(&mut self.deps);
        let cross_deps = all_deps
            .iter()
            .filter(|dep| dep.path() != file)
            .cloned()
            .collect();
        let target = match binding {
            Binding::Item { target, .. } => Some(target),
            _ => None,
        };
        (target, cross_deps, all_deps)
    }

    pub(crate) fn resolve_segments_target_scoped(
        &mut self,
        file: &str,
        module: &[String],
        segments: &[String],
        leading_colon: bool,
        role: Role,
    ) -> (Option<Target>, BTreeSet<Dep>) {
        if segments.is_empty() {
            return (None, BTreeSet::new());
        }
        let occ = Occurrence {
            role,
            segments: segments.to_vec(),
            leading_colon,
            site: Site {
                path: file.to_owned(),
                start: Pos { line: 1, column: 1 },
                end: Pos { line: 1, column: 1 },
            },
            local: None,
            module: module.to_vec(),
            qualified_self: false,
            binds: None,
        };
        let (binding, deps) = self.resolve_scoped(&occ);
        let target = match binding {
            Binding::Item { target, .. } => Some(target),
            _ => None,
        };
        (target, deps)
    }

    fn load(&mut self, path: &str) -> (bool, Option<Rc<Parsed>>) {
        if let Some((present, parsed)) = self.parsed.get(path) {
            return (*present, parsed.clone());
        }
        let text = self.sources.source(path);
        let present = text.is_some();
        let parsed = text.and_then(|text| {
            let (body, line_offset) = strip_shebang(&text);
            syn::parse_file(body)
                .ok()
                .map(|file| Rc::new(Parsed { file, line_offset }))
        });
        self.parsed
            .insert(path.to_owned(), (present, parsed.clone()));
        (present, parsed)
    }

    /// Whether the revision holds `path`, recorded as a dependency.
    fn present(&mut self, path: &str) -> bool {
        let present = self.load(path).0;
        self.deps.insert(if present {
            Dep::Present(path.to_owned())
        } else {
            Dep::Absent(path.to_owned())
        });
        present
    }

    /// What `file` itself says under `name` in inline module `inline`,
    /// recorded as a dependency, and the module's names when it parses.
    fn outcome(&mut self, file: &str, inline: &[String], name: &str) -> Option<Rc<ModuleNames>> {
        let names = self.names_of(file, inline);
        let outcome = match &names {
            Some(names) => local_outcome(names, name),
            None => "unreadable".to_owned(),
        };
        self.deps.insert(Dep::Name {
            path: file.to_owned(),
            module: inline.join("::"),
            name: name.to_owned(),
            outcome,
        });
        names
    }

    fn names_of(&mut self, file: &str, inline: &[String]) -> Option<Rc<ModuleNames>> {
        let key = (file.to_owned(), inline.join("::"));
        if let Some(names) = self.names.get(&key) {
            return Some(names.clone());
        }
        let parsed = self.parse(file)?;
        let items = module_items(&parsed.file, inline)?;
        let names = Rc::new(module_names(items, file, parsed.line_offset));
        self.names.insert(key, names.clone());
        Some(names)
    }

    /// Run `compute` with a fresh dependency record, then fold that record
    /// back into the current one and hand it out for a memo.
    fn tracked<T>(&mut self, compute: impl FnOnce(&mut Self) -> T) -> (T, BTreeSet<Dep>) {
        let outer = std::mem::take(&mut self.deps);
        let value = compute(self);
        let inner = std::mem::replace(&mut self.deps, outer);
        self.deps.extend(inner.iter().cloned());
        (value, inner)
    }

    fn replay(&mut self, deps: &BTreeSet<Dep>) {
        self.deps.extend(deps.iter().cloned());
    }

    fn file_module(&mut self, path: &str) -> Option<FileModule> {
        if let Some((module, deps)) = self.files.get(path).cloned() {
            self.replay(&deps);
            return module;
        }
        let (module, deps) = self.tracked(|this| file_module(path, &mut this.recording()));
        self.files.insert(path.to_owned(), (module.clone(), deps));
        module
    }

    fn package_lib_name(&mut self, root: &Root) -> Option<String> {
        let key = format!("{}\u{0}{}", root.dir, root.file);
        if let Some((name, deps)) = self.packages.get(&key).cloned() {
            self.replay(&deps);
            return name;
        }
        let (name, deps) = self.tracked(|this| {
            let lib = join_dir(&root.dir, "src/lib.rs");
            if !this.present(&lib) {
                return None;
            }
            let manifest = join_dir(&root.dir, "Cargo.toml");
            if !this.present(&manifest) {
                return None;
            }
            let name = package_lib_name(root, &mut this.recording());
            this.deps.insert(Dep::Name {
                path: manifest,
                module: String::new(),
                name: "[lib]".to_owned(),
                outcome: name.clone().unwrap_or_else(|| "none".to_owned()),
            });
            name
        });
        self.packages.insert(key, (name.clone(), deps));
        name
    }

    /// Every occurrence in one file, or `None` when it does not parse.
    pub fn occurrences(&mut self, path: &str) -> Option<Vec<Occurrence>> {
        let parsed = self.parse(path)?;
        let mut walker = Walker {
            path,
            offset: parsed.line_offset,
            out: Vec::new(),
            scopes: Vec::new(),
            module: Vec::new(),
            role: None,
            nested: 0,
        };
        walker.visit_file(&parsed.file);
        Some(walker.out)
    }

    /// Whether `path` is a file of this revision the parser accepts.
    pub fn parses(&mut self, path: &str) -> bool {
        self.parse(path).is_some()
    }

    /// The occurrence whose selected segment covers `at`, if any.
    pub fn occurrence_at(&mut self, path: &str, at: Pos) -> Option<Occurrence> {
        let mut best: Option<Occurrence> = None;
        for occurrence in self.occurrences(path)? {
            let site = &occurrence.site;
            if site.start.line != at.line {
                continue;
            }
            if at.column >= site.start.column
                && at.column < site.end.column.max(site.start.column + 1)
                && best.is_none()
            {
                best = Some(occurrence);
            }
        }
        best
    }

    /// What one occurrence binds to, and whether that answer depended on its
    /// own file alone. A binding that read no other file holds for every
    /// revision holding these exact bytes at this path, so it can be stored
    /// once per unit; any other binding holds for this revision only.
    pub fn resolve_scoped(&mut self, occurrence: &Occurrence) -> (Binding, BTreeSet<Dep>) {
        self.deps.clear();
        let binding = self.resolve(occurrence);
        let own = occurrence.site.path.as_str();
        let deps = std::mem::take(&mut self.deps)
            .into_iter()
            .filter(|dep| dep.path() != own)
            .collect();
        (binding, deps)
    }

    /// What a [`Dep::Name`] with this `path`, `module` and `name` would record
    /// as its outcome in THIS revision, computed the way a resolution records
    /// it: from that file's own text alone. A stored binding that relied on
    /// the fact still holds for this revision exactly when this equals the
    /// stored outcome (and its present and absent paths still hold).
    ///
    /// Records no dependency and counts no resolution.
    pub fn name_fact(&mut self, path: &str, module: &str, name: &str) -> String {
        if name == "[lib]"
            && module.is_empty()
            && (path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
        {
            return self
                .sources
                .source(path)
                .and_then(|manifest| manifest_lib_name(&manifest))
                .unwrap_or_else(|| "none".to_owned());
        }
        let inline: Vec<String> = if module.is_empty() {
            Vec::new()
        } else {
            module.split("::").map(str::to_owned).collect()
        };
        match self.names_of(path, &inline) {
            Some(names) => local_outcome(&names, name),
            None => "unreadable".to_owned(),
        }
    }

    /// What one occurrence binds to.
    pub fn resolve(&mut self, occurrence: &Occurrence) -> Binding {
        RESOLUTIONS.with(|count| count.set(count.get() + 1));
        let unresolved = |reason: Reason, detail: String| Binding::Unresolved {
            reason,
            detail,
            candidates: Vec::new(),
        };
        match occurrence.role {
            Role::Method => {
                return unresolved(
                    Reason::Method,
                    format!(
                        "`.{}(..)` is a method call; binding it needs the receiver's type",
                        occurrence.spelling()
                    ),
                )
            }
            Role::MacroToken => {
                return unresolved(
                    Reason::Macro,
                    "inside a macro invocation's tokens, which are not expanded here".to_owned(),
                )
            }
            Role::MacroName => {
                return unresolved(
                    Reason::Macro,
                    "a macro name; macro scoping is not modelled".to_owned(),
                )
            }
            _ => {}
        }
        if occurrence.qualified_self {
            return unresolved(
                Reason::Associated,
                "a qualified-self path `<T as Trait>::..` needs type information".to_owned(),
            );
        }
        if let Some(site) = &occurrence.local {
            return Binding::Local { site: site.clone() };
        }
        let Some(here) = self.file_module(&occurrence.site.path) else {
            return unresolved(
                Reason::NotFound,
                format!(
                    "{} is not in a module layout this resolver models",
                    occurrence.site.path
                ),
            );
        };
        let mut steps = Vec::new();
        match self.walk(
            &here,
            &occurrence.module,
            &occurrence.segments,
            occurrence.leading_colon,
            &mut steps,
            0,
        ) {
            Ok((Entity::Item(target, _), mut more)) => {
                steps.append(&mut more);
                Binding::Item { target, steps }
            }
            Ok((Entity::Module(module, inline, site), mut more)) => {
                steps.append(&mut more);
                let name = occurrence.spelling().to_owned();
                Binding::Item {
                    target: Target {
                        qualified: qualified(&module, &inline),
                        kind: "mod",
                        name,
                        file: site.path.clone(),
                        module: inline.join("::"),
                        declared: String::new(),
                        site,
                    },
                    steps,
                }
            }
            Err((reason, detail, candidates)) => Binding::Unresolved {
                reason,
                detail,
                candidates,
            },
        }
    }

    /// Resolve `segments` as written in module `here` + `inline`.
    fn walk(
        &mut self,
        here: &FileModule,
        inline: &[String],
        segments: &[String],
        leading_colon: bool,
        steps: &mut Vec<String>,
        depth: usize,
    ) -> Outcome {
        if depth > MAX_DEPTH {
            return Err((
                Reason::NotFound,
                "re-export chain too deep (cycle?)".to_owned(),
                Vec::new(),
            ));
        }
        let Some((first, rest)) = segments.split_first() else {
            return Err((Reason::NotFound, "empty path".to_owned(), Vec::new()));
        };
        let mut current: Vec<String> = here.path.iter().chain(inline).cloned().collect();
        let start = if leading_colon {
            // `::name` is an extern crate name in 2018.
            return self.extern_crate(here, first, rest, steps, depth);
        } else {
            match first.as_str() {
                "crate" => {
                    current.clear();
                    self.module_entity(&here.root, &current)?
                }
                "self" => self.module_entity(&here.root, &current)?,
                "super" => {
                    if current.pop().is_none() {
                        return Err((
                            Reason::NotFound,
                            "`super` above the crate root".to_owned(),
                            Vec::new(),
                        ));
                    }
                    self.module_entity(&here.root, &current)?
                }
                "Self" => {
                    return Err((
                        Reason::Associated,
                        "`Self` needs the enclosing impl's type".to_owned(),
                        Vec::new(),
                    ))
                }
                _ => {
                    let module = self.module_entity(&here.root, &current)?;
                    match self.lookup(&module, first, steps, depth)? {
                        Some(entity) => entity,
                        None => return self.extern_crate(here, first, rest, steps, depth),
                    }
                }
            }
        };
        let mut entity = start;
        let mut index = 0;
        // `super::super::x`: further `super` segments climb on.
        while index < rest.len() && rest[index] == "super" {
            if current.pop().is_none() {
                return Err((
                    Reason::NotFound,
                    "`super` above the crate root".to_owned(),
                    Vec::new(),
                ));
            }
            entity = self.module_entity(&here.root, &current)?;
            index += 1;
        }
        for segment in &rest[index..] {
            entity = match self.lookup(&entity, segment, steps, depth)? {
                Some(next) => next,
                None => {
                    return Err((
                        Reason::NotFound,
                        format!("`{segment}` is not declared in {}", describe(&entity)),
                        Vec::new(),
                    ))
                }
            };
        }
        Ok((entity, Vec::new()))
    }

    fn extern_crate(
        &mut self,
        here: &FileModule,
        first: &str,
        rest: &[String],
        steps: &mut Vec<String>,
        depth: usize,
    ) -> Outcome {
        if let Some(lib) = self.package_lib_name(&here.root) {
            let is_lib_root = here.root.file == join_dir(&here.root.dir, "src/lib.rs");
            if first == lib && !is_lib_root {
                let root = Root {
                    dir: here.root.dir.clone(),
                    file: join_dir(&here.root.dir, "src/lib.rs"),
                };
                steps.push(format!(
                    "`{first}` is this package's library crate ({})",
                    root.file
                ));
                let lib_module = FileModule {
                    root,
                    path: Vec::new(),
                };
                let mut segments = vec!["crate".to_owned()];
                segments.extend(rest.iter().cloned());
                return self.walk(&lib_module, &[], &segments, false, steps, depth + 1);
            }
        }
        Err((
            Reason::External,
            format!("`{first}` is not declared here; it names another crate or the prelude"),
            Vec::new(),
        ))
    }

    /// The module `path` of `root`, as an entity: a file module plus inline
    /// nesting, chosen by which files this revision holds.
    fn module_entity(
        &mut self,
        root: &Root,
        path: &[String],
    ) -> Result<Entity, (Reason, String, Vec<Target>)> {
        for split in (0..=path.len()).rev() {
            let (files, inline) = path.split_at(split);
            let candidates: Vec<String> = if files.is_empty() {
                vec![root.file.clone()]
            } else {
                let base = if root.file.ends_with("/main.rs") && root.file.contains("/bin/") {
                    root.file.trim_end_matches("main.rs").to_owned()
                } else {
                    join_dir(&root.dir, "src/")
                };
                let joined = files.join("/");
                vec![
                    format!("{base}{joined}.rs"),
                    format!("{base}{joined}/mod.rs"),
                ]
            };
            for candidate in candidates {
                if !self.present(&candidate) {
                    continue;
                }
                // Each inline step is a name the file itself declares.
                for depth in 0..inline.len() {
                    self.outcome(&candidate, &inline[..depth], &inline[depth]);
                }
                let found = match self.parse(&candidate) {
                    Some(parsed) => module_items(&parsed.file, inline).is_some(),
                    // A file that does not parse is still the module its path
                    // names; lookups inside it record that it was unreadable.
                    None => inline.is_empty(),
                };
                if found {
                    let module = FileModule {
                        root: root.clone(),
                        path: files.to_vec(),
                    };
                    let site = Site {
                        path: candidate.clone(),
                        start: Pos { line: 1, column: 1 },
                        end: Pos { line: 1, column: 1 },
                    };
                    return Ok(Entity::Module(module, inline.to_vec(), site));
                }
            }
        }
        Err((
            Reason::NotFound,
            format!("module `{}` has no file in this revision", path.join("::")),
            Vec::new(),
        ))
    }

    /// One segment, looked up in what `entity` denotes.
    fn lookup(
        &mut self,
        entity: &Entity,
        name: &str,
        steps: &mut Vec<String>,
        depth: usize,
    ) -> Result<Option<Entity>, (Reason, String, Vec<Target>)> {
        let (module, inline) = match entity {
            Entity::Module(module, inline, _) => (module.clone(), inline.clone()),
            Entity::Item(target, variants) => {
                if let Some((_, site)) = variants.iter().find(|(variant, _)| variant == name) {
                    return Ok(Some(Entity::Item(
                        Target {
                            qualified: format!("{}::{name}", target.qualified),
                            kind: "variant",
                            name: name.to_owned(),
                            site: site.clone(),
                            file: target.file.clone(),
                            module: target.module.clone(),
                            declared: format!("{}::{name}", target.declared),
                        },
                        Vec::new(),
                    )));
                }
                return Err((
                    Reason::Associated,
                    format!(
                        "`{name}` on {} {} is an associated item; binding it needs the impls",
                        target.kind, target.qualified
                    ),
                    Vec::new(),
                ));
            }
        };
        let file = match entity {
            Entity::Module(_, _, site) => site.path.clone(),
            Entity::Item(..) => unreachable!("items returned above"),
        };
        let key = (format!("{file}::{}", inline.join("::")), name.to_owned());
        if let Some(memo) = self.lookups.get(&key).cloned() {
            self.replay(&memo.deps);
            steps.extend(memo.steps);
            return memo.result;
        }
        if !self.active.insert(key.clone()) {
            self.cuts += 1;
            return Ok(None);
        }
        let cuts = self.cuts;
        let mut inner_steps = Vec::new();
        let (result, deps) = self
            .tracked(|this| this.lookup_in(&module, &inline, &file, name, &mut inner_steps, depth));
        self.active.remove(&key);
        if self.cuts == cuts {
            self.lookups.insert(
                key,
                Memo {
                    result: result.clone(),
                    steps: inner_steps.clone(),
                    deps,
                },
            );
        }
        steps.extend(inner_steps);
        result
    }

    fn lookup_in(
        &mut self,
        module: &FileModule,
        inline: &[String],
        file: &str,
        name: &str,
        steps: &mut Vec<String>,
        depth: usize,
    ) -> Result<Option<Entity>, (Reason, String, Vec<Target>)> {
        let (module, inline) = (module.clone(), inline.to_vec());
        let Some(names) = self.outcome(file, &inline, name) else {
            return Ok(None);
        };

        let defs: Vec<&Def> = names.defs.iter().filter(|def| def.name == name).collect();
        // A `mod x;` and an item `x` cannot coexist; several items of one name
        // in two namespaces (a unit struct and its constructor) are one answer.
        if let Some(def) = defs.first() {
            if defs.len() > 1 && defs.iter().any(|other| other.kind != def.kind) {
                let candidates = defs
                    .iter()
                    .map(|def| target_of(&module, &inline, def))
                    .collect();
                return Err((
                    Reason::Ambiguous,
                    format!("`{name}` is declared {} times in {file}", defs.len()),
                    candidates,
                ));
            }
            if def.kind == "mod" {
                if def.path_attribute {
                    return Err((
                        Reason::PathAttribute,
                        format!("`mod {name}` in {file} carries #[path]; not followed"),
                        Vec::new(),
                    ));
                }
                let mut path: Vec<String> = module.path.iter().chain(&inline).cloned().collect();
                path.push(name.to_owned());
                let entity = self.module_entity(&module.root, &path)?;
                return Ok(Some(entity));
            }
            return Ok(Some(Entity::Item(
                target_of(&module, &inline, def),
                def.variants.clone(),
            )));
        }

        let explicit: Vec<&UseEntry> = names
            .uses
            .iter()
            .filter(|entry| entry.name.as_deref() == Some(name))
            .collect();
        if let Some(entry) = explicit.first() {
            steps.push(format!(
                "{} `use {}{}`",
                entry.site.label(),
                if entry.leading_colon { "::" } else { "" },
                entry.path.join("::")
            ));
            let (entity, _) = self.walk(
                &module,
                &inline,
                &entry.path,
                entry.leading_colon,
                steps,
                depth + 1,
            )?;
            return Ok(Some(entity));
        }

        let mut found = Vec::new();
        let mut unresolved_glob = None;
        for entry in names.uses.iter().filter(|entry| entry.name.is_none()) {
            let mut glob_steps = Vec::new();
            match self.walk(
                &module,
                &inline,
                &entry.path,
                entry.leading_colon,
                &mut glob_steps,
                depth + 1,
            ) {
                Ok((target @ Entity::Module(..), _)) | Ok((target @ Entity::Item(..), _)) => {
                    if let Ok(Some(entity)) = self.lookup(&target, name, &mut glob_steps, depth + 1)
                    {
                        found.push((entry.clone(), entity, glob_steps));
                    }
                }
                Err(_) => unresolved_glob = Some(entry.clone()),
            }
        }
        if found.len() > 1 {
            let candidates = found
                .iter()
                .filter_map(|(_, entity, _)| match entity {
                    Entity::Item(target, _) => Some(target.clone()),
                    Entity::Module(..) => None,
                })
                .collect();
            return Err((
                Reason::Ambiguous,
                format!(
                    "`{name}` comes in through {} glob imports in {file}",
                    found.len()
                ),
                candidates,
            ));
        }
        if let Some((entry, entity, mut glob_steps)) = found.pop() {
            steps.push(format!(
                "{} `use {}::*`",
                entry.site.label(),
                entry.path.join("::")
            ));
            steps.append(&mut glob_steps);
            return Ok(Some(entity));
        }
        if let Some(entry) = unresolved_glob {
            return Err((
                Reason::Glob,
                format!(
                    "`{name}` is not declared in {file}, which imports `{}::*` from outside this revision",
                    entry.path.join("::")
                ),
                Vec::new(),
            ));
        }
        Ok(None)
    }
}

fn qualified(module: &FileModule, inline: &[String]) -> String {
    let mut parts = vec![module.root.file.clone()];
    parts.extend(module.path.iter().cloned());
    parts.extend(inline.iter().cloned());
    parts.join("::")
}

fn target_of(module: &FileModule, inline: &[String], def: &Def) -> Target {
    Target {
        qualified: format!("{}::{}", qualified(module, inline), def.name),
        kind: def.kind,
        name: def.name.clone(),
        site: def.site.clone(),
        file: def.site.path.clone(),
        module: inline.join("::"),
        declared: def.name.clone(),
    }
}

/// What a module's own text says under one name, as one comparable string:
/// the kinds declared there (a module's form, an enum's variants), else the
/// imports binding it, else that nothing does and which globs could.
///
/// Exactly the inputs [`Resolver::lookup_in`] decides from, and nothing else,
/// so an edit that leaves this string alone cannot change a binding that
/// relied on it.
fn local_outcome(names: &ModuleNames, name: &str) -> String {
    let mut defs: Vec<String> = names
        .defs
        .iter()
        .filter(|def| def.name == name)
        .map(|def| match def.kind {
            "mod" if def.path_attribute => "mod#path".to_owned(),
            "mod" if def.inline_content => "mod{}".to_owned(),
            "mod" => "mod".to_owned(),
            "enum" => format!(
                "enum[{}]",
                def.variants
                    .iter()
                    .map(|(variant, _)| variant.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            kind => kind.to_owned(),
        })
        .collect();
    if !defs.is_empty() {
        defs.sort();
        return format!("def:{}", defs.join(";"));
    }
    let spell = |entry: &UseEntry| {
        format!(
            "{}{}",
            if entry.leading_colon { "::" } else { "" },
            entry.path.join("::")
        )
    };
    let mut uses: Vec<String> = names
        .uses
        .iter()
        .filter(|entry| entry.name.as_deref() == Some(name))
        .map(spell)
        .collect();
    if !uses.is_empty() {
        uses.sort();
        return format!("use:{}", uses.join(";"));
    }
    let mut globs: Vec<String> = names
        .uses
        .iter()
        .filter(|entry| entry.name.is_none())
        .map(spell)
        .collect();
    globs.sort();
    format!("none;globs:{}", globs.join(";"))
}

fn describe(entity: &Entity) -> String {
    match entity {
        Entity::Module(module, inline, _) => format!("module {}", qualified(module, inline)),
        Entity::Item(target, _) => format!("{} {}", target.kind, target.qualified),
    }
}

// ── the walker: occurrences with their local scopes ─────────────────────

struct Scope {
    names: Vec<(String, Site)>,
    /// A nested item's body does not see the enclosing function's locals.
    barrier: bool,
}

struct Walker<'p> {
    path: &'p str,
    offset: u64,
    out: Vec<Occurrence>,
    scopes: Vec<Scope>,
    module: Vec<String>,
    role: Option<Role>,
    /// Enclosing fn bodies, impls and traits: items there are not module items.
    nested: usize,
}

impl Walker<'_> {
    fn site(&self, span: Span) -> Site {
        site_of(self.path, span, self.offset)
    }

    fn local(&self, name: &str) -> Option<Site> {
        for scope in self.scopes.iter().rev() {
            if let Some((_, site)) = scope.names.iter().rev().find(|(bound, _)| bound == name) {
                return Some(site.clone());
            }
            if scope.barrier {
                break;
            }
        }
        None
    }

    fn push(&mut self, barrier: bool) {
        self.scopes.push(Scope {
            names: Vec::new(),
            barrier,
        });
    }

    fn bind(&mut self, name: String, span: Span) {
        let site = self.site(span);
        if let Some(scope) = self.scopes.last_mut() {
            scope.names.push((name, site));
        }
    }

    fn bind_pattern(&mut self, pattern: &syn::Pat) {
        let mut names = Vec::new();
        collect_bindings(pattern, &mut names);
        for (name, span) in names {
            self.bind(name, span);
        }
    }

    fn bind_generics(&mut self, generics: &syn::Generics) {
        for param in &generics.params {
            match param {
                syn::GenericParam::Type(node) => {
                    self.bind(node.ident.to_string(), node.ident.span())
                }
                syn::GenericParam::Const(node) => {
                    self.bind(node.ident.to_string(), node.ident.span())
                }
                syn::GenericParam::Lifetime(_) => {}
            }
        }
    }

    fn definition(&mut self, ident: &syn::Ident) {
        if self.nested > 0 {
            return;
        }
        self.out.push(Occurrence {
            role: Role::Definition,
            segments: vec![ident.to_string()],
            leading_colon: false,
            site: self.site(ident.span()),
            local: None,
            module: self.module.clone(),
            qualified_self: false,
            binds: None,
        });
    }

    fn record_path(&mut self, path: &syn::Path, role: Role, qualified_self: bool) {
        let leading_colon = path.leading_colon.is_some();
        let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let local = if !leading_colon && segments.len() == 1 {
            self.local(&segments[0])
        } else if !leading_colon && segments.len() > 1 && role == Role::Type {
            // `T::Assoc` where T is a generic.
            self.local(&segments[0])
        } else {
            None
        };
        for (index, segment) in path.segments.iter().enumerate() {
            let is_last = index + 1 == segments.len();
            self.out.push(Occurrence {
                role: if is_last { role } else { Role::Path },
                segments: segments[..=index].to_vec(),
                leading_colon,
                site: self.site(segment.ident.span()),
                local: if index == 0 { local.clone() } else { None },
                module: self.module.clone(),
                qualified_self,
                binds: None,
            });
        }
    }

    fn macro_tokens(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Ident(ident) => self.out.push(Occurrence {
                    role: Role::MacroToken,
                    segments: vec![ident.to_string()],
                    leading_colon: false,
                    site: self.site(ident.span()),
                    local: None,
                    module: self.module.clone(),
                    qualified_self: false,
                    binds: None,
                }),
                TokenTree::Group(group) => self.macro_tokens(group.stream()),
                _ => {}
            }
        }
    }

    fn function(&mut self, sig: &syn::Signature, body: Option<&syn::Block>) {
        self.definition(&sig.ident);
        self.nested += 1;
        self.push(true);
        self.bind_generics(&sig.generics);
        // Parameter types are read before parameters are bound.
        for input in &sig.inputs {
            if let syn::FnArg::Typed(typed) = input {
                self.visit_type(&typed.ty);
            }
        }
        if let syn::ReturnType::Type(_, ty) = &sig.output {
            self.visit_type(ty);
        }
        if let Some(clause) = &sig.generics.where_clause {
            self.visit_where_clause(clause);
        }
        for input in &sig.inputs {
            if let syn::FnArg::Typed(typed) = input {
                self.bind_pattern(&typed.pat);
            }
        }
        if let Some(body) = body {
            self.visit_block(body);
        }
        self.scopes.pop();
        self.nested -= 1;
    }
}

/// Pattern bindings: `x`, `ref mut x`, `x @ ..`, inside tuples and structs.
/// A lone capitalised identifier is taken as a constant or unit variant.
fn collect_bindings(pattern: &syn::Pat, out: &mut Vec<(String, Span)>) {
    match pattern {
        syn::Pat::Ident(node) => {
            let name = node.ident.to_string();
            let explicit =
                node.by_ref.is_some() || node.mutability.is_some() || node.subpat.is_some();
            if explicit || !name.starts_with(|c: char| c.is_ascii_uppercase()) {
                out.push((name, node.ident.span()));
            }
            if let Some((_, sub)) = &node.subpat {
                collect_bindings(sub, out);
            }
        }
        syn::Pat::Tuple(node) => node.elems.iter().for_each(|p| collect_bindings(p, out)),
        syn::Pat::TupleStruct(node) => node.elems.iter().for_each(|p| collect_bindings(p, out)),
        syn::Pat::Struct(node) => node
            .fields
            .iter()
            .for_each(|field| collect_bindings(&field.pat, out)),
        syn::Pat::Slice(node) => node.elems.iter().for_each(|p| collect_bindings(p, out)),
        syn::Pat::Reference(node) => collect_bindings(&node.pat, out),
        syn::Pat::Type(node) => collect_bindings(&node.pat, out),
        syn::Pat::Paren(node) => collect_bindings(&node.pat, out),
        syn::Pat::Or(node) => {
            if let Some(first) = node.cases.first() {
                collect_bindings(first, out);
            }
        }
        _ => {}
    }
}

fn let_patterns<'e>(expr: &'e syn::Expr, out: &mut Vec<&'e syn::ExprLet>) {
    match expr {
        syn::Expr::Let(node) => out.push(node),
        syn::Expr::Binary(node) if matches!(node.op, syn::BinOp::And(_)) => {
            let_patterns(&node.left, out);
            let_patterns(&node.right, out);
        }
        syn::Expr::Paren(node) => let_patterns(&node.expr, out),
        _ => {}
    }
}

impl<'ast> Visit<'ast> for Walker<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        self.definition(&node.ident);
        if self.nested > 0 {
            return;
        }
        if let Some((_, items)) = &node.content {
            self.module.push(node.ident.to_string());
            self.push(true);
            for item in items {
                self.visit_item(item);
            }
            self.scopes.pop();
            self.module.pop();
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        self.function(&node.sig, Some(&node.block));
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        self.function(&node.sig, Some(&node.block));
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        self.function(&node.sig, node.default.as_ref());
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        self.definition(&node.ident);
        self.push(true);
        self.bind_generics(&node.generics);
        visit::visit_fields(self, &node.fields);
        self.scopes.pop();
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        self.definition(&node.ident);
        self.push(true);
        self.bind_generics(&node.generics);
        for variant in &node.variants {
            if self.nested == 0 {
                self.out.push(Occurrence {
                    role: Role::Variant,
                    segments: vec![node.ident.to_string(), variant.ident.to_string()],
                    leading_colon: false,
                    site: self.site(variant.ident.span()),
                    local: None,
                    module: self.module.clone(),
                    qualified_self: false,
                    binds: None,
                });
            }
            visit::visit_fields(self, &variant.fields);
            if let Some((_, discriminant)) = &variant.discriminant {
                self.visit_expr(discriminant);
            }
        }
        self.scopes.pop();
    }

    fn visit_item_union(&mut self, node: &'ast syn::ItemUnion) {
        self.definition(&node.ident);
        self.push(true);
        self.bind_generics(&node.generics);
        visit::visit_fields_named(self, &node.fields);
        self.scopes.pop();
    }

    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        self.definition(&node.ident);
        self.push(true);
        self.bind_generics(&node.generics);
        for bound in &node.supertraits {
            self.visit_type_param_bound(bound);
        }
        self.nested += 1;
        for item in &node.items {
            self.visit_trait_item(item);
        }
        self.nested -= 1;
        self.scopes.pop();
    }

    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        self.definition(&node.ident);
        self.push(true);
        self.bind_generics(&node.generics);
        self.visit_type(&node.ty);
        self.scopes.pop();
    }

    fn visit_item_const(&mut self, node: &'ast syn::ItemConst) {
        self.definition(&node.ident);
        self.push(true);
        self.visit_type(&node.ty);
        self.visit_expr(&node.expr);
        self.scopes.pop();
    }

    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        self.definition(&node.ident);
        self.push(true);
        self.visit_type(&node.ty);
        self.visit_expr(&node.expr);
        self.scopes.pop();
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        self.push(true);
        self.bind_generics(&node.generics);
        if let Some((_, path, _)) = &node.trait_ {
            self.record_path(path, Role::Bound, false);
            visit_path_arguments(self, path);
        }
        self.visit_type(&node.self_ty);
        if let Some(clause) = &node.generics.where_clause {
            self.visit_where_clause(clause);
        }
        self.nested += 1;
        for item in &node.items {
            self.visit_impl_item(item);
        }
        self.nested -= 1;
        self.scopes.pop();
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        // Every segment of every imported path is an occurrence; the leaf is
        // where the import binds. Prefix segments get their own sites from
        // the tree walk below.
        walk_use_tree(
            self,
            &node.tree,
            &mut Vec::new(),
            node.leading_colon.is_some(),
        );
    }

    fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
        if let Some(ident) = &node.ident {
            self.definition(ident);
        }
        self.visit_macro(&node.mac);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        self.record_path(&node.path, Role::MacroName, false);
        self.macro_tokens(node.tokens.clone());
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        self.push(false);
        for stmt in &node.stmts {
            match stmt {
                syn::Stmt::Local(local) => {
                    if let Some(init) = &local.init {
                        self.visit_expr(&init.expr);
                        if let Some((_, diverge)) = &init.diverge {
                            self.visit_expr(diverge);
                        }
                    }
                    // Patterns can name types and constants.
                    visit_pattern_paths(self, &local.pat);
                    self.bind_pattern(&local.pat);
                }
                syn::Stmt::Item(item) => self.visit_item(item),
                syn::Stmt::Expr(expr, _) => self.visit_expr(expr),
                syn::Stmt::Macro(node) => self.visit_macro(&node.mac),
            }
        }
        self.scopes.pop();
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.push(false);
        for input in &node.inputs {
            visit_pattern_paths(self, input);
            self.bind_pattern(input);
        }
        if let syn::ReturnType::Type(_, ty) = &node.output {
            self.visit_type(ty);
        }
        self.visit_expr(&node.body);
        self.scopes.pop();
    }

    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        self.push(false);
        visit_pattern_paths(self, &node.pat);
        self.bind_pattern(&node.pat);
        if let Some((_, guard)) = &node.guard {
            self.visit_expr(guard);
        }
        self.visit_expr(&node.body);
        self.scopes.pop();
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        self.visit_expr(&node.expr);
        self.push(false);
        visit_pattern_paths(self, &node.pat);
        self.bind_pattern(&node.pat);
        self.visit_block(&node.body);
        self.scopes.pop();
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        let mut lets = Vec::new();
        let_patterns(&node.cond, &mut lets);
        if lets.is_empty() {
            self.visit_expr(&node.cond);
            self.visit_block(&node.then_branch);
        } else {
            self.push(false);
            for item in lets {
                self.visit_expr(&item.expr);
                visit_pattern_paths(self, &item.pat);
                self.bind_pattern(&item.pat);
            }
            self.visit_block(&node.then_branch);
            self.scopes.pop();
        }
        if let Some((_, otherwise)) = &node.else_branch {
            self.visit_expr(otherwise);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        let mut lets = Vec::new();
        let_patterns(&node.cond, &mut lets);
        self.push(false);
        if lets.is_empty() {
            self.visit_expr(&node.cond);
        }
        for item in lets {
            self.visit_expr(&item.expr);
            visit_pattern_paths(self, &item.pat);
            self.bind_pattern(&item.pat);
        }
        self.visit_block(&node.body);
        self.scopes.pop();
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = node.func.as_ref() {
            self.role = Some(Role::Call);
            self.visit_expr_path(path);
        } else {
            self.visit_expr(&node.func);
        }
        for arg in &node.args {
            self.visit_expr(arg);
        }
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        self.visit_expr(&node.receiver);
        self.out.push(Occurrence {
            role: Role::Method,
            segments: vec![node.method.to_string()],
            leading_colon: false,
            site: self.site(node.method.span()),
            local: None,
            module: self.module.clone(),
            qualified_self: false,
            binds: None,
        });
        if let Some(turbofish) = &node.turbofish {
            self.visit_angle_bracketed_generic_arguments(turbofish);
        }
        for arg in &node.args {
            self.visit_expr(arg);
        }
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        let role = self.role.take().unwrap_or(Role::Path);
        if let Some(qself) = &node.qself {
            self.visit_type(&qself.ty);
        }
        self.record_path(&node.path, role, node.qself.is_some());
        visit_path_arguments(self, &node.path);
    }

    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        self.record_path(&node.path, Role::StructLiteral, node.qself.is_some());
        visit_path_arguments(self, &node.path);
        for field in &node.fields {
            self.visit_expr(&field.expr);
        }
        if let Some(rest) = &node.rest {
            self.visit_expr(rest);
        }
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        if let Some(qself) = &node.qself {
            self.visit_type(&qself.ty);
        }
        self.record_path(&node.path, Role::Type, node.qself.is_some());
        visit_path_arguments(self, &node.path);
    }

    fn visit_trait_bound(&mut self, node: &'ast syn::TraitBound) {
        self.record_path(&node.path, Role::Bound, false);
        visit_path_arguments(self, &node.path);
    }

    fn visit_pat(&mut self, node: &'ast syn::Pat) {
        visit_pattern_paths(self, node);
    }

    fn visit_attribute(&mut self, _node: &'ast syn::Attribute) {}
}

/// Paths a pattern spells (`Some(x)`, `Point { .. }`, `CONST`), not its bindings.
fn visit_pattern_paths(walker: &mut Walker<'_>, pattern: &syn::Pat) {
    match pattern {
        syn::Pat::TupleStruct(node) => {
            walker.record_path(&node.path, Role::Pattern, node.qself.is_some());
            node.elems
                .iter()
                .for_each(|p| visit_pattern_paths(walker, p));
        }
        syn::Pat::Struct(node) => {
            walker.record_path(&node.path, Role::Pattern, node.qself.is_some());
            node.fields
                .iter()
                .for_each(|field| visit_pattern_paths(walker, &field.pat));
        }
        syn::Pat::Path(node) => walker.record_path(&node.path, Role::Pattern, node.qself.is_some()),
        syn::Pat::Ident(node) => {
            let name = node.ident.to_string();
            let explicit =
                node.by_ref.is_some() || node.mutability.is_some() || node.subpat.is_some();
            if !explicit && name.starts_with(|c: char| c.is_ascii_uppercase()) {
                walker.out.push(Occurrence {
                    role: Role::Pattern,
                    segments: vec![name],
                    leading_colon: false,
                    site: walker.site(node.ident.span()),
                    local: None,
                    module: walker.module.clone(),
                    qualified_self: false,
                    binds: None,
                });
            }
            if let Some((_, sub)) = &node.subpat {
                visit_pattern_paths(walker, sub);
            }
        }
        syn::Pat::Tuple(node) => node
            .elems
            .iter()
            .for_each(|p| visit_pattern_paths(walker, p)),
        syn::Pat::Slice(node) => node
            .elems
            .iter()
            .for_each(|p| visit_pattern_paths(walker, p)),
        syn::Pat::Reference(node) => visit_pattern_paths(walker, &node.pat),
        syn::Pat::Paren(node) => visit_pattern_paths(walker, &node.pat),
        syn::Pat::Or(node) => node
            .cases
            .iter()
            .for_each(|p| visit_pattern_paths(walker, p)),
        syn::Pat::Type(node) => {
            visit_pattern_paths(walker, &node.pat);
            walker.visit_type(&node.ty);
        }
        syn::Pat::Macro(node) => walker.visit_macro(&node.mac),
        _ => {}
    }
}

fn visit_path_arguments(walker: &mut Walker<'_>, path: &syn::Path) {
    for segment in &path.segments {
        walker.visit_path_arguments(&segment.arguments);
    }
}

fn walk_use_tree(
    walker: &mut Walker<'_>,
    tree: &syn::UseTree,
    prefix: &mut Vec<String>,
    leading_colon: bool,
) {
    let push =
        |walker: &mut Walker<'_>, segments: Vec<String>, span: Span, binds: Option<String>| {
            walker.out.push(Occurrence {
                role: Role::Import,
                segments,
                leading_colon,
                site: walker.site(span),
                local: None,
                module: walker.module.clone(),
                qualified_self: false,
                binds,
            });
        };
    match tree {
        syn::UseTree::Path(node) => {
            prefix.push(node.ident.to_string());
            push(walker, prefix.clone(), node.ident.span(), None);
            walk_use_tree(walker, &node.tree, prefix, leading_colon);
            prefix.pop();
        }
        syn::UseTree::Name(node) => {
            if node.ident != "self" {
                let mut full = prefix.clone();
                full.push(node.ident.to_string());
                push(
                    walker,
                    full,
                    node.ident.span(),
                    Some(node.ident.to_string()),
                );
            }
        }
        syn::UseTree::Rename(node) => {
            let mut full = prefix.clone();
            if node.ident != "self" {
                full.push(node.ident.to_string());
            }
            push(walker, full.clone(), node.ident.span(), None);
            // The alias itself names the same thing, under the bound name.
            if node.rename != "_" {
                push(
                    walker,
                    full,
                    node.rename.span(),
                    Some(node.rename.to_string()),
                );
            }
        }
        syn::UseTree::Glob(_) => {}
        syn::UseTree::Group(node) => {
            for tree in &node.items {
                walk_use_tree(walker, tree, prefix, leading_colon);
            }
        }
    }
}

/// The spellings `target` can appear under in `occurrences`: its own name and
/// any alias an import there gives it. Used to widen a candidate search.
pub fn aliases_in(
    resolver: &mut Resolver<'_>,
    occurrences: &[Occurrence],
    target: &Target,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for occurrence in occurrences
        .iter()
        .filter(|o| o.role == Role::Import && o.binds.is_some())
    {
        if let Binding::Item { target: bound, .. } = resolver.resolve(occurrence) {
            if &bound == target {
                out.extend(occurrence.binds.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect()
    }

    fn bind(sources: &mut HashMap<String, String>, path: &str, line: u64, column: u64) -> Binding {
        let mut resolver = Resolver::new(sources);
        let occurrence = resolver
            .occurrence_at(path, Pos { line, column })
            .unwrap_or_else(|| panic!("no occurrence at {path}:{line}:{column}"));
        resolver.resolve(&occurrence)
    }

    fn target(binding: &Binding) -> String {
        match binding {
            Binding::Item { target, .. } => format!("{} {}", target.qualified, target.site.label()),
            other => panic!("expected an item, got {other:?}"),
        }
    }

    const LIB: &str = "pub mod alpha;\npub mod beta;\npub mod gamma;\n";
    const ALPHA: &str = "pub fn helper(x: u8) -> u8 {\n    x + 1\n}\n";
    const BETA: &str = "pub fn helper(x: u8) -> u8 {\n    x * 2\n}\n";

    #[test]
    fn one_spelling_binds_by_the_import_in_scope_at_the_occurrence() {
        let gamma = "use crate::alpha::helper;\nuse crate::beta::helper as twice;\n\npub fn run(x: u8) -> u8 {\n    helper(x) + twice(x)\n}\n";
        let mut sources = files(&[
            ("src/lib.rs", LIB),
            ("src/alpha.rs", ALPHA),
            ("src/beta.rs", BETA),
            ("src/gamma.rs", gamma),
        ]);
        assert_eq!(
            target(&bind(&mut sources, "src/gamma.rs", 5, 5)),
            "src/lib.rs::alpha::helper src/alpha.rs:1:8-1:14"
        );
        assert_eq!(
            target(&bind(&mut sources, "src/gamma.rs", 5, 17)),
            "src/lib.rs::beta::helper src/beta.rs:1:8-1:14"
        );
    }

    #[test]
    fn locals_methods_macros_and_other_crates_are_not_bound_to_the_item() {
        let gamma = "use crate::alpha::helper;\n\npub fn shadowed(helper: u8) -> u8 {\n    helper\n}\n\npub fn method(s: &str) -> usize {\n    s.helper()\n}\n\npub fn noisy() -> String {\n    format!(\"{}\", helper(1))\n}\n\npub fn outside() -> Vec<u8> {\n    Vec::new()\n}\n";
        let mut sources = files(&[
            ("src/lib.rs", LIB),
            ("src/alpha.rs", ALPHA),
            ("src/gamma.rs", gamma),
        ]);
        assert!(matches!(
            bind(&mut sources, "src/gamma.rs", 4, 5),
            Binding::Local { .. }
        ));
        let reason = |binding: Binding| match binding {
            Binding::Unresolved { reason, .. } => reason,
            other => panic!("expected unresolved, got {other:?}"),
        };
        assert_eq!(
            reason(bind(&mut sources, "src/gamma.rs", 8, 7)),
            Reason::Method
        );
        assert_eq!(
            reason(bind(&mut sources, "src/gamma.rs", 12, 19)),
            Reason::Macro
        );
        assert_eq!(
            reason(bind(&mut sources, "src/gamma.rs", 16, 5)),
            Reason::External
        );
    }

    #[test]
    fn re_exports_self_super_and_the_package_name_are_followed() {
        let lib = "pub mod alpha;\npub mod outer {\n    pub use crate::alpha::helper as renamed;\n    pub mod inner {\n        pub fn call() -> u8 { super::renamed(1) }\n    }\n}\n";
        let bin = "fn main() {\n    demo_pkg::outer::renamed(2);\n}\n";
        let manifest = "[package]\nname = \"demo-pkg\"\nversion = \"0.1.0\"\n";
        let mut sources = files(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/alpha.rs", ALPHA),
            ("src/bin/tool.rs", bin),
        ]);
        let expected = "src/lib.rs::alpha::helper src/alpha.rs:1:8-1:14";
        assert_eq!(target(&bind(&mut sources, "src/lib.rs", 5, 38)), expected);
        assert_eq!(
            target(&bind(&mut sources, "src/bin/tool.rs", 2, 22)),
            expected
        );
    }

    #[test]
    fn two_globs_offering_one_name_are_ambiguous_with_both_candidates() {
        let gamma = "use crate::alpha::*;\nuse crate::beta::*;\n\npub fn run(x: u8) -> u8 {\n    helper(x)\n}\n";
        let mut sources = files(&[
            ("src/lib.rs", LIB),
            ("src/alpha.rs", ALPHA),
            ("src/beta.rs", BETA),
            ("src/gamma.rs", gamma),
        ]);
        match bind(&mut sources, "src/gamma.rs", 5, 5) {
            Binding::Unresolved {
                reason: Reason::Ambiguous,
                candidates,
                ..
            } => {
                let mut names: Vec<_> = candidates.iter().map(|c| c.qualified.clone()).collect();
                names.sort();
                assert_eq!(
                    names,
                    ["src/lib.rs::alpha::helper", "src/lib.rs::beta::helper"]
                );
            }
            other => panic!("expected ambiguity, got {other:?}"),
        }
    }

    /// What storing every binding of a real tree would cost.
    /// `NAV_MEASURE_DIR=/path/to/repo cargo test -- --ignored measure_a_real_tree --nocapture`
    #[test]
    #[ignore = "measurement over a real tree named by NAV_MEASURE_DIR"]
    fn measure_a_real_tree() {
        let root = std::path::PathBuf::from(
            std::env::var("NAV_MEASURE_DIR").unwrap_or_else(|_| ".".to_owned()),
        );
        let mut sources = HashMap::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if path.is_dir() {
                    if !name.starts_with('.') && !name.starts_with("target") {
                        stack.push(path);
                    }
                } else if name.ends_with(".rs") || name == "Cargo.toml" {
                    let relative = path
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    sources.insert(relative, std::fs::read_to_string(&path).unwrap_or_default());
                }
            }
        }
        let paths: Vec<String> = sources
            .keys()
            .filter(|p| p.ends_with(".rs"))
            .cloned()
            .collect();
        let started = std::time::Instant::now();
        let mut resolver = Resolver::new(&mut sources);
        let mut declared = BTreeSet::new();
        let mut all = Vec::new();
        for path in &paths {
            for occurrence in resolver.occurrences(path).unwrap_or_default() {
                if occurrence.role == Role::Definition {
                    declared.insert(occurrence.spelling().to_owned());
                }
                all.push(occurrence);
            }
        }
        let parsed = started.elapsed();
        let mut classes: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
        let (mut intrinsic, mut kept, mut kept_scan, mut dep_total) =
            (0usize, 0usize, 0usize, 0usize);
        for occurrence in &all {
            let (binding, deps) = resolver.resolve_scoped(occurrence);
            let own = deps.is_empty();
            dep_total += deps.len();
            let class = match &binding {
                Binding::Item { .. } => "item".to_owned(),
                Binding::Local { .. } => "local".to_owned(),
                Binding::Unresolved { reason, .. } => reason.name().to_owned(),
            };
            let entry = classes.entry(class).or_default();
            entry.0 += 1;
            if own {
                entry.1 += 1;
                intrinsic += 1;
            }
            let keep = matches!(binding, Binding::Local { .. })
                || declared.contains(occurrence.spelling());
            if keep {
                kept += 1;
                if !own {
                    kept_scan += 1;
                }
            }
        }
        println!(
            "files {} occurrences {} declared-names {} parse {:?} total {:?}",
            paths.len(),
            all.len(),
            declared.len(),
            parsed,
            started.elapsed()
        );
        println!("intrinsic {intrinsic} kept {kept} kept-environment-dependent {kept_scan} dependencies {dep_total}");
        for (class, (count, own)) in classes {
            println!("  {class:<16} {count:>8}  own-file {own:>8}");
        }
    }

    #[test]
    fn a_definition_site_binds_to_itself_and_a_method_of_the_same_name_does_not() {
        let alpha = "pub struct S;\nimpl S {\n    pub fn helper(&self) {}\n}\npub fn helper(x: u8) -> u8 {\n    x\n}\n";
        let mut sources = files(&[("src/lib.rs", "pub mod alpha;\n"), ("src/alpha.rs", alpha)]);
        assert_eq!(
            target(&bind(&mut sources, "src/alpha.rs", 5, 8)),
            "src/lib.rs::alpha::helper src/alpha.rs:5:8-5:14"
        );
        let mut resolver = Resolver::new(&mut sources);
        assert!(resolver
            .occurrence_at(
                "src/alpha.rs",
                Pos {
                    line: 3,
                    column: 12
                }
            )
            .is_none());
    }
}
