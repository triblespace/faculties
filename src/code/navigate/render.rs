//! Output for `code def` and `code refs`: short, one line per fact, and the
//! revision and the kind of evidence on every answer.

use anyhow::Result;

use super::resolve::{Binding, Site};
use super::{Definition, References, ScanSummary, EVIDENCE};
use crate::out::Out;

/// `faculties@f18da9a3`, or `demo@worktree:1a2b3c4d5e6f` so two saved states differ.
fn revision(scan: &ScanSummary) -> String {
    match scan.commit.strip_prefix("worktree:") {
        Some(digest) => format!("{}@worktree:{}", scan.repo, &digest[..digest.len().min(12)]),
        None => scan.label(),
    }
}

fn selection_line(definition: &Definition, out: &mut Out<'_>) -> Result<()> {
    match &definition.occurrence {
        Some(occurrence) => out.line(format!(
            "at {} {} `{}`",
            occurrence.site.label(),
            occurrence.role.name(),
            occurrence.segments.join("::")
        )),
        None => out.line(format!(
            "at {}:{}:{}",
            definition.selection.path, definition.selection.line, definition.selection.column
        )),
    }
}

fn footer(scan: &ScanSummary, notes: &[String], out: &mut Out<'_>) -> Result<()> {
    out.notes(notes)?;
    out.line(format!("revision {} · evidence {EVIDENCE}", revision(scan)))
}

/// The verdict of a definition question, and its binding steps.
pub fn definition(definition: &Definition, out: &mut Out<'_>) -> Result<()> {
    verdict(definition, out)?;
    footer(&definition.scan, &definition.notes, out)
}

fn verdict(definition: &Definition, out: &mut Out<'_>) -> Result<()> {
    match &definition.binding {
        None => {
            out.line("NO IDENTIFIER at the selected position")?;
            selection_line(definition, out)?;
            if definition.on_line.is_empty() {
                out.line("  (no identifier on that line)")?;
            } else {
                let listed: Vec<String> = definition
                    .on_line
                    .iter()
                    .map(|(column, spelling)| format!("{spelling}@{column}"))
                    .collect();
                out.line(format!("  on that line: {}", listed.join(" ")))?;
            }
        }
        Some(Binding::Item { target, steps }) => {
            out.line(format!(
                "{} {}  {}",
                target.kind,
                target.name,
                target.site.label()
            ))?;
            selection_line(definition, out)?;
            for step in steps {
                out.line(format!("  via {step}"))?;
            }
            out.line(format!("  path {}", target.qualified))?;
            match &definition.catalogued {
                Some(placed) => out.line(format!(
                    "  catalogue item {} {} lines {}-{}",
                    &format!("{:x}", placed.item)[..8],
                    placed.kind.as_deref().unwrap_or("?"),
                    placed.line,
                    placed.end_line
                ))?,
                None => out.line("  catalogue: no placement holds this declaration")?,
            }
        }
        Some(Binding::Local { site }) => {
            out.line(format!("LOCAL binding  {}", site.label()))?;
            selection_line(definition, out)?;
            out.line("  a parameter, `let`, pattern or generic, not an item")?;
        }
        Some(Binding::Unresolved {
            reason,
            detail,
            candidates,
        }) => {
            out.line(format!("UNRESOLVED ({}): {detail}", reason.name()))?;
            selection_line(definition, out)?;
            for candidate in candidates {
                out.line(format!(
                    "  could be {} {}  {}",
                    candidate.kind,
                    candidate.qualified,
                    candidate.site.label()
                ))?;
            }
        }
    }
    Ok(())
}

fn sites(sites: &[Site], limit: usize) -> String {
    let mut shown: Vec<String> = sites.iter().take(limit).map(Site::label).collect();
    if sites.len() > limit {
        shown.push(format!("+{}", sites.len() - limit));
    }
    shown.join(" ")
}

/// References, then what was not bound and where it was looked.
pub fn references(references: &References, limit: usize, out: &mut Out<'_>) -> Result<()> {
    let definition = &references.definition;
    let Some(target) = definition.target() else {
        verdict(definition, out)?;
        out.line("no references: the selection does not bind to a declaration")?;
        return footer(&definition.scan, &definition.notes, out);
    };
    out.line(format!(
        "{} reference(s) to {} {}  {}",
        references.references.len(),
        target.kind,
        target.name,
        target.site.label()
    ))?;
    for reference in references.references.iter().take(limit) {
        out.line(format!(
            "  {:<28} {:<10} {}",
            format!(
                "{}:{}:{}",
                reference.site.path, reference.site.start.line, reference.site.start.column
            ),
            reference.role.name(),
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
            "same spelling bound to another declaration: {}",
            references.elsewhere.len()
        ))?;
        for (site, qualified) in references.elsewhere.iter().take(limit.min(5)) {
            out.line(format!("  {} -> {qualified}", site.label()))?;
        }
    }
    if !references.unbound.is_empty() {
        out.line("same spelling NOT bound (could still be callers):")?;
        for (reason, at) in &references.unbound {
            out.line(format!("  {reason} {}: {}", at.len(), sites(at, 4)))?;
        }
    }
    let spellings: Vec<&str> = references.spellings.iter().map(String::as_str).collect();
    out.line(format!(
        "searched {} of {} unit(s) of this revision: those spelling {}",
        references.searched_units,
        references.units_in_scan,
        spellings.join(" or ")
    ))?;
    footer(&definition.scan, &definition.notes, out)
}
