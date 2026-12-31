//! Shared text presentation of owned Message operation results.
use super::operations::interval_key;
use super::{
    AcknowledgedMessages, Acknowledgement, MessageList, MessageStatus, MessageText, SentMessage,
};
use crate::out::Out;
use anyhow::Result;

fn format_age(now_key: i128, past_key: i128) -> String {
    let seconds = (now_key.saturating_sub(past_key) / 1_000_000_000).max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

fn truncate_single_line(text: &str, max: usize) -> String {
    let mut output = String::with_capacity(max);
    for character in text.chars() {
        if output.len() >= max {
            output.push_str("...");
            break;
        }
        if matches!(character, '\n' | '\r') {
            output.push(' ');
        } else {
            output.push(character);
        }
    }
    output
}

fn render_list_body(body: &MessageText) -> String {
    match body {
        MessageText::Text(text) => text.replace('\r', "").replace('\n', "\\n"),
        // Named by handle, so a reader can ask a peer for exactly these bytes.
        MessageText::Unavailable(handle) => {
            format!("[text not here yet: blake3:{}]", hex::encode(handle.raw))
        }
        MessageText::Undecodable(handle) => {
            format!("[text is not UTF-8: blake3:{}]", hex::encode(handle.raw))
        }
    }
}

/// Deliver the notes of what a read could not load beside its answer.
fn notes(notes: &[String], out: &mut Out<'_>) -> Result<()> {
    for note in notes {
        out.note(note.clone())?;
    }
    Ok(())
}

pub(super) fn sent(sent: &SentMessage, text: &str, out: &mut Out<'_>) -> Result<()> {
    notes(&sent.notes, out)?;
    out.line(format!(
        "[{:x}] {:x} -> {:x}: {}",
        sent.id,
        sent.from,
        sent.recipient.anchor(),
        truncate_single_line(text, 120),
    ))
}

pub(super) fn acknowledged(ack: &Acknowledgement, out: &mut Out<'_>) -> Result<()> {
    notes(&ack.notes, out)?;
    if ack.already_read {
        out.line(format!(
            "Message {:x} was already read by {:x}.",
            ack.message, ack.reader
        ))
    } else {
        out.line(format!(
            "Marked {:x} as read by {:x}.",
            ack.message, ack.reader
        ))
    }
}

pub(super) fn acknowledged_all(ack: &AcknowledgedMessages, out: &mut Out<'_>) -> Result<()> {
    notes(&ack.notes, out)?;
    if ack.message_ids.is_empty() {
        out.line(format!("No unread messages for {:x}.", ack.reader))
    } else {
        out.line(format!(
            "Marked {} message(s) as read by {:x}.",
            ack.message_ids.len(),
            ack.reader
        ))
    }
}

pub(super) fn list(list: &MessageList, out: &mut Out<'_>) -> Result<()> {
    notes(&list.notes, out)?;
    if list.entries.is_empty() {
        return out.line("No messages.");
    }
    let now = interval_key(list.observed_at);
    for entry in &list.entries {
        let status = match entry.status {
            MessageStatus::Unread => "unread".to_owned(),
            MessageStatus::Read => "read".to_owned(),
            MessageStatus::Sent => "sent".to_owned(),
            MessageStatus::ReadByRecipient => format!("read-by:{}", entry.to_label),
        };
        out.line(format!(
            "[{:x}] {} {} -> {} ({}) {}",
            entry.id,
            format_age(now, interval_key(entry.created_at)),
            entry.from_label,
            entry.to_label,
            status,
            render_list_body(&entry.body),
        ))?;
    }
    if list.truncated {
        out.line(format!(
            "(showing newest {} matching message(s); more exist — pass a larger limit or limit=0 for all)",
            list.entries.len(),
        ))?;
    }
    Ok(())
}
