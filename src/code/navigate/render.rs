//! Output for `code def` and `code refs`: short, one line per fact, and the
//! revision and the kind of evidence on every answer.

use anyhow::Result;

use super::resolve::Site;
use super::{
    Answer, Bound, Definition, References, ScanSummary, EVIDENCE, EVIDENCE_RUSTC, EVIDENCE_V2,
};
use crate::out::Out;
use crate::schemas::code::{
    RESOLVER_RUSTC_V1, RESOLVER_RUSTC_V1_NAME, RESOLVER_RUST_NAV_V2, RESOLVER_RUST_NAV_V2_NAME,
};

/// `faculties@f18da9a3`, or `demo@worktree:1a2b3c4d5e6f` so two saved states differ.
fn revision(scan: &ScanSummary) -> String {
    match scan.commit.strip_prefix("worktree:") {
        Some(digest) => format!("{}@worktree:{}", scan.repo, &digest[..digest.len().min(12)]),
        None => scan.label(),
    }
}

fn spot_line(definition: &Definition, out: &mut Out<'_>) -> Result<()> {
    match &definition.spot {
        Some(spot) => out.line(format!(
            "at {} {} `{}`",
            spot.site.label(),
            spot.role,
            spot.spelling
        )),
        None => out.line(format!(
            "at {}:{}:{}",
            definition.selection.path, definition.selection.line, definition.selection.column
        )),
    }
}

fn footer(
    scan: &ScanSummary,
    v2_covered: bool,
    rustc_covered: bool,
    notes: &[String],
    out: &mut Out<'_>,
) -> Result<()> {
    out.notes(notes)?;
    let evidence = if rustc_covered {
        EVIDENCE_RUSTC
    } else if v2_covered {
        EVIDENCE_V2
    } else {
        EVIDENCE
    };
    out.line(format!("revision {} · evidence {evidence}", revision(scan)))
}

fn environment(answer: &Answer, out: &mut Out<'_>) -> Result<()> {
    match answer.binding {
        None => out.line("  depends on this file alone"),
        Some(binding) if answer.resolver == Some(RESOLVER_RUSTC_V1) => out.line(format!(
            "  compiler-checked in this revision ({RESOLVER_RUSTC_V1_NAME}; binding {})",
            &format!("{binding:x}")[..8]
        )),
        Some(binding) if answer.resolver == Some(RESOLVER_RUST_NAV_V2) => out.line(format!(
            "  unique syntactic candidate in this revision ({RESOLVER_RUST_NAV_V2_NAME} Avalanche; binding {}, not compiler-checked)",
            &format!("{binding:x}")[..8]
        )),
        Some(binding) => {
            out.line(format!(
                "  relies on (binding {}):",
                &format!("{binding:x}")[..8]
            ))?;
            for fact in &answer.reads {
                out.line(format!("    {fact}"))?;
            }
            if !answer.present.is_empty() {
                out.line(format!(
                    "  and on these existing: {}",
                    answer.present.join(", ")
                ))?;
            }
            if !answer.absent.is_empty() {
                out.line(format!(
                    "  and on these missing: {}",
                    answer.absent.join(", ")
                ))?;
            }
            Ok(())
        }
    }
}

/// The verdict of a definition question.
pub fn definition(definition: &Definition, out: &mut Out<'_>) -> Result<()> {
    verdict(definition, out)?;
    footer(
        &definition.scan,
        definition.v2_covered,
        definition.rustc_covered,
        &definition.notes,
        out,
    )
}

fn verdict(definition: &Definition, out: &mut Out<'_>) -> Result<()> {
    if definition.spot.is_none() {
        out.line("NO STORED OCCURRENCE at the selected position")?;
        spot_line(definition, out)?;
        out.line(
            "  occurrences are stored where the spelling names a declaration of this revision; \
             std, dependency names and whitespace have none",
        )?;
        if !definition.on_line.is_empty() {
            let listed: Vec<String> = definition
                .on_line
                .iter()
                .map(|(column, spelling)| format!("{spelling}@{column}"))
                .collect();
            out.line(format!("  stored on that line: {}", listed.join(" ")))?;
        }
        return Ok(());
    }
    match definition.answers.as_slice() {
        [] => {
            out.line("NO BINDING stored for this occurrence in this revision")?;
            spot_line(definition, out)?;
        }
        [answer] => match &answer.bound {
            Bound::Declaration(declaration) if declaration.kind == "local" => {
                out.line(format!("LOCAL binding  {}", declaration.site.label()))?;
                spot_line(definition, out)?;
                out.line("  a parameter, `let`, pattern or generic, not an item")?;
            }
            Bound::Declaration(declaration) => {
                out.line(format!(
                    "{} {}  {}",
                    declaration.kind,
                    declaration.name.as_deref().unwrap_or("?"),
                    declaration.site.label()
                ))?;
                spot_line(definition, out)?;
                environment(answer, out)?;
                match &definition.catalogued {
                    Some(placed) => out.line(format!(
                        "  catalogue item {} {} lines {}-{}",
                        &format!("{:x}", placed.item)[..8],
                        placed.kind.as_deref().unwrap_or("?"),
                        placed.line,
                        placed.end_line
                    ))?,
                    None => out.line("  catalogue: no placement of that name holds it")?,
                }
            }
            Bound::External(ext) => {
                out.line(format!(
                    "EXTERNAL {} {}  (crate {})",
                    ext.kind, ext.qualified, ext.crate_name
                ))?;
                spot_line(definition, out)?;
                environment(answer, out)?;
            }
            Bound::Unresolved(reason) => {
                out.line(format!("UNRESOLVED ({reason})"))?;
                spot_line(definition, out)?;
                out.line(format!("  {}", reason_text(reason)))?;
                environment(answer, out)?;
            }
        },
        answers => {
            out.line(format!(
                "CONFLICTING stored answers ({}); not choosing between them",
                answers.len()
            ))?;
            spot_line(definition, out)?;
            for answer in answers {
                match &answer.bound {
                    Bound::Declaration(declaration) => out.line(format!(
                        "  {} {} {}",
                        declaration.kind,
                        declaration.name.as_deref().unwrap_or("?"),
                        declaration.site.label()
                    ))?,
                    Bound::External(ext) => out.line(format!(
                        "  external {} {} (crate {})",
                        ext.kind, ext.qualified, ext.crate_name
                    ))?,
                    Bound::Unresolved(reason) => out.line(format!("  unresolved ({reason})"))?,
                }
            }
        }
    }
    Ok(())
}

fn reason_text(reason: &str) -> &'static str {
    match reason {
        "method" => "a method call: binding it needs the receiver's type",
        "method-ambiguous" => {
            "a method call with competing syntactic candidates in this revision (rust-nav-v2)"
        }
        "macro" => "inside a macro invocation, which is not expanded",
        "ambiguous" => "more than one declaration fits (two globs, or two items of one name)",
        "glob" => "may come in through a glob import from outside this revision",
        "external" => "names another crate or the prelude",
        "associated" => "an associated item, `Self` or `<T as Trait>`: needs type information",
        "path-attribute" => "a module with #[path], not followed",
        "not-found" => "nothing of that name is in scope by these rules",
        _ => "not bound by the rules of this law",
    }
}

fn sites(sites: &[Site], limit: usize) -> String {
    let mut shown: Vec<String> = sites
        .iter()
        .take(limit)
        .map(|site| format!("{}:{}:{}", site.path, site.start.line, site.start.column))
        .collect();
    if sites.len() > limit {
        shown.push(format!("+{}", sites.len() - limit));
    }
    shown.join(" ")
}

/// References, then the same spelling bound elsewhere or not at all.
pub fn references(references: &References, limit: usize, out: &mut Out<'_>) -> Result<()> {
    let definition = &references.definition;
    let Some(declaration) = definition.declaration() else {
        verdict(definition, out)?;
        out.line("no references: the selection does not bind to one declaration")?;
        return footer(
            &definition.scan,
            definition.v2_covered,
            definition.rustc_covered,
            &definition.notes,
            out,
        );
    };
    out.line(format!(
        "{} reference(s) to {} {}  {}",
        references.references.len(),
        declaration.kind,
        declaration.name.as_deref().unwrap_or("?"),
        declaration.site.label()
    ))?;
    for reference in references.references.iter().take(limit) {
        let site = &reference.spot.site;
        out.line(format!(
            "  {:<30} {:<10} {}",
            format!("{}:{}:{}", site.path, site.start.line, site.start.column),
            reference.spot.role,
            reference
                .within
                .as_deref()
                .map(|within| format!("in {within}"))
                .unwrap_or_default()
        ))?;
    }
    if references.references.len() > limit {
        out.line(format!(
            "  … {} more (raise --limit)",
            references.references.len() - limit
        ))?;
    }
    if !references.elsewhere.is_empty() {
        out.line(format!(
            "same spelling, bound to another declaration: {}",
            references.elsewhere.len()
        ))?;
        for (site, declaration) in references.elsewhere.iter().take(limit.min(5)) {
            out.line(format!(
                "  {}:{}:{} -> {declaration}",
                site.path, site.start.line, site.start.column
            ))?;
        }
    }
    if !references.unbound.is_empty() {
        out.line("same spelling, NOT bound (methods and macros could still be callers):")?;
        for (reason, at) in &references.unbound {
            out.line(format!("  {reason} {}: {}", at.len(), sites(at, 4)))?;
        }
    }
    let spellings: Vec<&str> = references.spellings.iter().map(String::as_str).collect();
    out.line(format!(
        "spelled {} · {} unit(s) in this revision",
        spellings.join(" or "),
        references.units_in_scan
    ))?;
    footer(
        &definition.scan,
        definition.v2_covered,
        definition.rustc_covered,
        &definition.notes,
        out,
    )
}
