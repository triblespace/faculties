//! Teams presentation shared where the frontend semantics really agree.
use super::operations::*;
use crate::out::Out;
use crate::storage::Noted;
use anyhow::Result;

pub fn context_banner(context: &PresentationContext) -> String {
    let name = context
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let boundary = context
        .boundary
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let title = match name {
        Some(name) => format!("TEAMS · PRESENT AS {name} · PROFESSIONAL WORK CONTEXT"),
        None => "TEAMS · CONTEXT UNSET".to_owned(),
    };
    format!("{title}\nBOUNDARY · {}\n", boundary.unwrap_or("UNSET"))
}

pub fn activity<T>(value: &Activity<T>, out: &mut Out<'_>) -> Result<()> {
    out.notes(&value.notes)?;
    out.text(context_banner(&value.context))?;
    for notice in &value.notices {
        out.line(notice)?;
    }
    Ok(())
}

pub fn context(value: &PresentationContext, out: &mut Out<'_>) -> Result<()> {
    out.line(format!(
        "present_as: {}",
        value.name.as_deref().unwrap_or("(unset)")
    ))?;
    out.line("context: professional/work-only")?;
    out.line(format!(
        "boundary: {}",
        value.boundary.as_deref().unwrap_or("(unset)")
    ))
}

pub fn search(read: &Noted<Vec<super::index::SearchHit>>, out: &mut Out<'_>) -> Result<()> {
    out.notes(&read.notes)?;
    for hit in &read.value {
        let score = hit
            .score
            .map(|score| format!("{score:.3}  "))
            .unwrap_or_default();
        let time = hit.created_at.as_deref().unwrap_or("time unknown");
        out.line(format!(
            "{score}[{time}] ({}) {}: {}",
            hit.chat, hit.author, hit.content
        ))?;
    }
    Ok(())
}

pub fn indexed(documents: [usize; 2], out: &mut Out<'_>) -> Result<()> {
    let [word_docs, trigram_docs] = documents;
    out.line(format!(
        "indexed words: {word_docs} bodies; trigrams: {trigram_docs} bodies"
    ))
}

pub fn messages(values: &[ArchivedMessage], out: &mut Out<'_>) -> Result<()> {
    for message in values {
        let time = |at: Option<_>| at.map_or_else(|| "time unknown".to_owned(), format_interval);
        // Versions nothing orders are all shown, each said to be one of them.
        let conflict = if message.version_count <= 1 {
            String::new()
        } else {
            format!(
                " [CONFLICTING {}/{} of message {:x}, modified {}]",
                message.version_index + 1,
                message.version_count,
                message.id,
                time(message.modified_at)
            )
        };
        out.line(format!(
            "[{}]{conflict} ({}) {}: {}",
            time(message.created_at),
            message.chat,
            message.author,
            message.content.as_deref().unwrap_or("(deleted)")
        ))?;
    }
    Ok(())
}

pub fn users(values: &[DirectoryUser], out: &mut Out<'_>) -> Result<()> {
    for user in values {
        out.line(format!("{}  {}  {}", user.id, user.name, user.contact))?;
    }
    Ok(())
}

pub fn presence(values: &[Presence], out: &mut Out<'_>) -> Result<()> {
    for value in values {
        out.line(format!(
            "{}  {}  {}",
            value.id, value.availability, value.activity
        ))?;
    }
    Ok(())
}

/// A shown value, marked when writers gave others: `a (+2 other names: b, c)`.
fn with_alternatives(shown: Option<&str>, others: &[String], noun: &str) -> String {
    let shown = shown.unwrap_or("-");
    match others.len() {
        0 => shown.to_owned(),
        1 => format!("{shown} (+1 other {noun}: {})", others[0]),
        count => format!("{shown} (+{count} other {noun}s: {})", others.join(", ")),
    }
}

pub fn attachments(values: &[AttachmentInfo], out: &mut Out<'_>) -> Result<()> {
    for row in values {
        out.line(format!(
            "[{}] ({}) msg={} attachment={} name={} mime={} size={} source={}",
            format_interval(row.created_at),
            row.chat,
            row.message,
            row.reference,
            with_alternatives(row.name.as_deref(), &row.other_names, "name"),
            with_alternatives(
                row.media_type.as_deref(),
                &row.other_media_types,
                "media type"
            ),
            row.size
                .map(|size| size.to_string())
                .as_deref()
                .unwrap_or("-"),
            if row.source_pointers.is_empty() {
                "-".to_owned()
            } else {
                row.source_pointers.join(" | ")
            }
        ))?;
    }
    Ok(())
}

pub fn attachment_missing(reference: &str, out: &mut Out<'_>) -> Result<()> {
    out.line(format!("No stored attachment bytes found for {reference}."))
}

pub fn attachment_matches(matches: &[AttachmentMatch], out: &mut Out<'_>) -> Result<()> {
    for value in matches {
        out.line(format!(
            "- chat={} message={} attachment={}",
            value.chat, value.message, value.reference
        ))?;
    }
    Ok(())
}

pub fn auth_set(receipt: &AuthSet, out: &mut Out<'_>) -> Result<()> {
    out.line(format!("auth_profile: {:x}", receipt.profile))
}

pub fn sent(receipt: &SentMessage, out: &mut Out<'_>) -> Result<()> {
    if let Some(id) = &receipt.message_id {
        out.line(format!("message_id: {id}"))?;
    }
    out.line(format!("sent_to: {}", receipt.chat_id))?;
    for attachment in &receipt.attachments {
        out.line(format!(
            "attachment: {} id={} drive_item={} shared_with={} url={}",
            attachment.filename,
            attachment.attachment_id,
            attachment.drive_item_id,
            attachment.shared_with.join(","),
            attachment.content_url,
        ))?;
    }
    Ok(())
}

pub fn login(receipt: &LoginReceipt, out: &mut Out<'_>) -> Result<()> {
    out.line(format!("auth_profile: {:x}", receipt.profile))?;
    out.line(format!(
        "delegated_token_version: {:x}",
        receipt.delegated_token_version
    ))?;
    if let Some(version) = receipt.client_secret_version {
        out.line(format!("client_secret_version: {version:x}"))?;
    }
    Ok(())
}
