//! Git parentage is observed. Declaration continuity is a projection for
//! one name, so a better matching rule never requires another Git import.

use super::*;
use std::fmt::Write;

#[derive(Default)]
pub struct HistoryImport {
    pub repo: String,
    pub tip: String,
    pub imported: usize,
    pub reused: usize,
    pub parsed: usize,
    pub publications: usize,
}

pub(super) fn tree_fragment(
    scan: Id,
    parents: &[Id],
    units: &HashMap<String, Id>,
    skipped: usize,
) -> Fragment {
    let mut links = Fragment::empty();
    for (position, parent) in parents.iter().enumerate() {
        links += entity! {
            attrs::git_parent: parent,
            attrs::parent_position: position as u64,
        };
    }
    entity! {
        attrs::git_scan: &scan,
        attrs::parent_link*: links,
        attrs::holds*: units.values(),
        attrs::skipped_files: skipped as u64,
    }
}

impl Code {
    /// Import one explicit local ref. Each completed tree is a retry point.
    pub fn git_import(&self, dir: &Path, reference: &str) -> Result<HistoryImport> {
        let dir = dir.canonicalize()?;
        if !git::is_repository(&dir) || !reference.starts_with("refs/") {
            bail!("expected a local working copy and full ref such as refs/heads/main");
        }
        let repo = repo_name(&dir);
        let repo_handle = code::text_handle(&repo);
        self.with_operation(|code| {
            // Release the shared session between commits. Git traversal and
            // object reads can be long, and neither needs the store lock.
            let initial = code.with_writer(|writer| Ok(writer.published().clone()))?;
            let mut report = HistoryImport {
                repo,
                ..Default::default()
            };
            // Only the translation from Git object names to opaque tree ids.
            let mut trees = HashMap::new();
            git::walk_history(&dir, reference, |oid, parents, tip| {
                let mut refs = vec![];
                if tip {
                    report.tip = oid.clone();
                    refs.push(
                        reference
                            .strip_prefix("refs/heads/")
                            .unwrap_or(reference)
                            .to_owned(),
                    );
                }
                let existing: Vec<_> = find!(
                    (tree: Id, scan: Id),
                    pattern!(&initial, [
                        { ?scan @ metadata::tag: &KIND_SCAN, attrs::repo: repo_handle,
                          attrs::commit: code::text_handle(&oid) },
                        { ?tree @ attrs::git_scan: ?scan },
                    ])
                )
                .collect();
                let tree = match existing.as_slice() {
                    [(tree, scan)] => {
                        if tip {
                            report.publications += code.with_writer(|writer| {
                                stage_refs(writer, repo_handle, *scan, &refs)?;
                                Ok(usize::from(writer.commit_unit()?.is_some()))
                            })?;
                        }
                        report.reused += 1;
                        *tree
                    }
                    [] => {
                        let parents = parents
                            .iter()
                            .map(|parent| {
                                trees.get(parent).copied().with_context(|| {
                                    format!("missing Git parent {parent} of {oid}")
                                })
                            })
                            .collect::<Result<Vec<_>>>()?;
                        let plan = plan_repository(
                            &dir,
                            &IngestOptions {
                                commit: Some(oid.clone()),
                                refs,
                                ..Default::default()
                            },
                        )?;
                        // Code represents paths as text. Never let a lossy
                        // decoding collision silently replace a tree member.
                        if plan.sources.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                            bail!("ambiguous decoded Git paths at {oid}");
                        }
                        let (row, tree) = code.with_writer(|writer| {
                            ingest_repository(writer, plan, false, Some(&parents))
                        })?;
                        report.imported += 1;
                        report.parsed += row.files_parsed;
                        report.publications += row.commits;
                        tree.context("Git observation has no root")?
                    }
                    _ => bail!("ambiguous Git observations at {oid}"),
                };
                trees.insert(oid, tree);
                Ok(())
            })?;
            Ok(report)
        })
    }

    fn with_writer<T>(
        &self,
        write: impl FnOnce(
            &mut ingest::CodeImportWriter<&mut crate::storage::FacultyStore>,
        ) -> Result<T>,
    ) -> Result<T> {
        self.storage.with_authored(|author, runtime| {
            let mut writer =
                ingest::CodeImportWriter::selected(author, runtime.clone(), &self.storage)?;
            write(&mut writer)
        })
    }

    /// Show both the ordered Git edges and the inferred versions. No checkout.
    pub fn history(&self, name: &str, filter: &Filter) -> Result<String> {
        self.with_operation(|code| {
            let observed = code.observe()?;
            let (facts, unread) = read_facts(&observed)?;
            if let Some(note) = crate::storage::unread_foundations_note("Code", &unread) {
                bail!("cannot infer history from partial facts: {note}");
            }
            let mut texts = Texts::new(observed.snapshot());
            let scans = select_scans(&facts, &mut texts, filter)?;
            let [tip] = scans.as_slice() else {
                bail!("history needs one revision, selected {}", scans.len());
            };
            let roots: Vec<_> = find!(
                tree: Id, pattern!(&facts, [{ ?tree @ attrs::git_scan: tip.id }])
            ).collect();
            let [root] = roots.as_slice() else {
                bail!("expected one imported Git tree at {}, found {}. Use code_git_import",
                    tip.label(), roots.len());
            };
            let mut out = format!(
                "Rust name {name:?}. Inferred by unique file/name/kind. No rename, scope or binding tracking.\n\
                 p1, p2, ... compare bodies in Git parent order. A gap means no match. \
                 A possible copy or move uses the sole candidate version.\n"
            );
            let name = code::text_handle(name);
            let mut stack = vec![(*root, None)];
            let mut visiting = BTreeSet::new();
            let mut done = HashMap::new();
            while let Some((tree, expanded)) = stack.pop() {
                if done.contains_key(&tree) {
                    continue;
                }
                let Some(parents) = expanded else {
                    let parents = parents_of(&facts, tree)?;
                    if !visiting.insert(tree) {
                        bail!("cycle in Git tree observations at {tree:x}");
                    }
                    stack.push((tree, Some(parents.clone())));
                    stack.extend(parents.into_iter().rev().map(|id| (id, None)));
                    continue;
                };
                visiting.remove(&tree);
                let mut current = matches_in(&facts, &mut texts, tree, name)?;
                let prior: Vec<&Matches> = parents.iter().map(|parent| &done[parent]).collect();
                writeln!(out, "commit {} parents [{}] skipped={} parse_errors={} matches={}",
                    current.oid, prior.iter().map(|p| p.oid.as_str()).collect::<Vec<_>>().join(","),
                    current.skipped, current.errors, current.rows.len())?;
                for i in 0..current.rows.len() {
                    let version = infer(&current, i, &prior, &mut out)?;
                    current.rows[i].version = version;
                }
                done.insert(tree, current);
            }
            writeln!(out, "{}@{}: {} reachable Git commits (parents first), rust-syn-v2",
                tip.repo, tip.commit, done.len())?;
            Ok(out)
        })
    }
}

fn parents_of(facts: &FactArchive, tree: Id) -> Result<Vec<Id>> {
    let mut links: Vec<_> = find!(
        (position: u64, parent: Id),
        pattern!(facts, [
            { tree @ attrs::parent_link: _?link },
            { _?link @ attrs::parent_position: ?position, attrs::git_parent: ?parent },
        ])
    )
    .collect();
    links.sort();
    let count = find!(link: Id, pattern!(facts, [{ tree @ attrs::parent_link: ?link }])).count();
    if links.len() != count
        || links
            .iter()
            .enumerate()
            .any(|(i, (pos, _))| *pos != i as u64)
    {
        bail!("missing or ambiguous Git parent link at {tree:x}");
    }
    Ok(links.into_iter().map(|(_, parent)| parent).collect())
}

// Scratch results for this name alone. An ambiguous row has no version.
struct Matches {
    oid: String,
    skipped: u64,
    errors: usize,
    rows: Vec<Declaration>,
}

struct Declaration {
    path: String,
    kind: String,
    line: u64,
    item: Id,
    placement: Id,
    version: Option<Id>,
}

fn matches_in(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    tree: Id,
    name: TextHandle,
) -> Result<Matches> {
    let commits: Vec<_> = find!(
        (oid: TextHandle, skipped: u64),
        pattern!(facts, [
            { tree @ attrs::git_scan: _?scan, attrs::skipped_files: ?skipped },
            { _?scan @ attrs::commit: ?oid },
        ])
    )
    .collect();
    let [(oid, skipped)] = commits.as_slice() else {
        bail!("missing or ambiguous Git observation {tree:x}");
    };
    let mut rows = Vec::new();
    for (path, kind, range, item, placement) in find!(
        (path: TextHandle, kind: TextHandle, range: code::SpanValue, item: Id, placement: Id),
        pattern!(facts, [
            { tree @ attrs::holds: _?unit },
            { _?unit @ attrs::path: ?path, attrs::language: "rust" },
            { ?placement @ attrs::unit: _?unit, attrs::item: ?item, attrs::source_range: ?range },
            { ?item @ metadata::name: name, attrs::kind: ?kind },
        ])
    ) {
        rows.push(Declaration {
            path: texts.get(path)?,
            kind: texts.get(kind)?,
            line: code::span_parts(range).0,
            item,
            placement,
            version: None,
        });
    }
    rows.sort_by(|a, b| (&a.path, a.line, a.placement).cmp(&(&b.path, b.line, b.placement)));
    Ok(Matches {
        oid: texts.get(*oid)?,
        skipped: *skipped,
        errors: code::parse_failures_in_scan(facts, tree).len(),
        rows,
    })
}

fn infer(current: &Matches, i: usize, prior: &[&Matches], out: &mut String) -> Result<Option<Id>> {
    let row = &current.rows[i];
    let same_slot = |other: &&Declaration| row.path == other.path && row.kind == other.kind;
    write!(
        out,
        "  {:?}:{} {} placement={:x} body={:x}",
        row.path, row.line, row.kind, row.placement, row.item
    )?;
    if current.rows.iter().filter(same_slot).count() != 1 {
        writeln!(out, " ambiguous current slot, version unknown")?;
        return Ok(None);
    }
    let mut predecessors = BTreeSet::new();
    let mut unchanged = true;
    let mut ambiguous = false;
    for (index, parent) in prior.iter().enumerate() {
        write!(out, " p{}=", index + 1)?;
        let mut matches = parent.rows.iter().filter(same_slot);
        match (matches.next(), matches.next()) {
            (Some(old), None) if old.version.is_some() => {
                let version = old.version.unwrap();
                predecessors.insert(version);
                let equal = old.item == row.item;
                unchanged &= equal;
                write!(
                    out,
                    "{}({version:x})",
                    if equal { "same" } else { "different" }
                )?;
            }
            (None, _) => {
                let candidates: BTreeSet<_> = parent
                    .rows
                    .iter()
                    .filter(|other| other.item == row.item)
                    .map(|other| other.version)
                    .collect();
                match (candidates.len(), candidates.first()) {
                    (0, _) => write!(out, "gap")?,
                    (1, Some(Some(version))) => {
                        write!(out, "possible-copy-or-move({version:x})")?;
                        predecessors.insert(*version);
                    }
                    _ => {
                        write!(out, "ambiguous-copy")?;
                        ambiguous = true;
                    }
                }
            }
            _ => {
                write!(out, "ambiguous-parent")?;
                ambiguous = true;
            }
        }
    }
    if ambiguous {
        writeln!(out, " version unknown")?;
        return Ok(None);
    }
    // A merge joining distinct versions records both, even when its text
    // matches one side. A sole unchanged version simply continues.
    let version = if unchanged && predecessors.len() == 1 {
        write!(out, " inherited")?;
        *predecessors.first().unwrap()
    } else {
        write!(
            out,
            " predecessors=[{}]",
            predecessors
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(",")
        )?;
        entity! {
            attrs::version_body: &row.item,
            attrs::predecessor*: predecessors.iter(),
        }
        .root()
        .expect("one version")
    };
    writeln!(out, " version={version:x}")?;
    Ok(Some(version))
}
