//! Discord presentation over completed native observations.
use super::operations::*;
use crate::out::Out;
use anyhow::Result;

pub fn auth(status: &super::AuthStatus, notes: &[String], out: &mut Out<'_>) -> Result<()> {
    for note in notes {
        out.note(note.clone())?;
    }
    out.line(if status.heads.is_empty() {
        "Discord authentication: unset"
    } else if status.selected().is_ok() {
        "Discord authentication: settled"
    } else {
        "Discord authentication: unsettled"
    })?;
    for revision in &status.heads {
        out.line(format!("auth revision: {revision:X}"))?;
    }
    for secret in &status.secret_versions {
        out.line(format!("Secrets version: {secret:X}"))?;
    }
    Ok(())
}

pub fn sent(receipt: &SendReceipt, out: &mut Out<'_>) -> Result<()> {
    // What Discord's returned message says it replies to is what was stored
    // and what a read shows; a send that asked for a reply and got back a
    // message naming another target, or none, says so, and a relation that
    // could not be read is said as that, with why, never as no target.
    let asked = receipt.requested_reply_to.as_deref();
    let reply = match (asked, &receipt.reply) {
        (None, ReplyRelation::NotReply) => String::new(),
        (Some(asked), ReplyRelation::Reply(stored)) if asked == stored => {
            format!(" as a reply to {stored}")
        }
        (asked, ReplyRelation::Unreadable(reason)) => format!(
            "; {}the reply relation in Discord's returned message is unreadable ({reason}), so \
             it was stored without one",
            asked
                .map(|asked| format!("asked to reply to {asked}, but "))
                .unwrap_or_default()
        ),
        (asked, relation) => format!(
            "; asked to reply to {}, and Discord's returned message names {} as its reply target",
            asked.unwrap_or("nothing"),
            relation.target().unwrap_or("nothing")
        ),
    };
    out.line(format!(
        "Sent and stored message {} in channel {}{reply}",
        receipt.message_id, receipt.channel_id
    ))
}

/// The Discord ids of a message as a read line carries them: `id=` and every
/// id its anchor asserts (ordinarily one), the id a send names to reply.
fn ids_label(ids: &[String]) -> String {
    format!("id={}", ids.join("/"))
}

/// What a message replies to, as its read line says it: the target's id,
/// and who wrote it and how it begins when it is stored here, or that it is
/// not.
fn reply_label(target: &ReplyTarget) -> String {
    let id = if target.message_ids.is_empty() {
        format!("anchor {:x}", target.anchor)
    } else {
        ids_label(&target.message_ids)
    };
    if target.quotes.is_empty() {
        return format!("reply to {id}, not stored here");
    }
    let quotes = target
        .quotes
        .iter()
        .map(|quote| format!("{}: \"{}\"", quote.author, quote.snippet))
        .collect::<Vec<_>>()
        .join(" / ");
    format!("reply to {id} by {quotes}")
}

/// The same parent pointer for history, live news and stream delivery.
pub(crate) fn reply_context(targets: &[ReplyTarget]) -> String {
    if targets.is_empty() {
        return String::new();
    }
    let labels = targets.iter().map(reply_label).collect::<Vec<_>>();
    format!(" ({})", labels.join("; "))
}

pub fn history(value: &History, out: &mut Out<'_>) -> Result<()> {
    for note in &value.notes {
        out.note(note.clone())?;
    }
    if value.messages.is_empty() {
        return out.line(match value.channel_id.as_deref() {
            Some(channel) => format!("(no messages in collection for channel {channel})"),
            None => "(no messages in collection)".to_owned(),
        });
    }
    for message in &value.messages {
        // A record asserting several edit times shows all of them.
        let edited = if message.edited_at.is_empty() {
            String::new()
        } else {
            format!(
                " (edited {})",
                message
                    .edited_at
                    .iter()
                    .map(|at| format_interval(*at))
                    .collect::<Vec<_>>()
                    .join(" / ")
            )
        };
        let channel = if value.channel_id.is_some() {
            String::new()
        } else {
            message
                .channel_name
                .as_ref()
                .map(|name| format!(" #{name}"))
                .unwrap_or_default()
        };
        // Alternatives one observation carries are labelled as that
        // observation's, so they never read as divergent observations.
        let conflict = if message.variant_count <= 1 {
            String::new()
        } else if message.alternative_count == message.variant_count {
            format!(
                " [alternative {}/{} of one observation {:x}]",
                message.alternative_index + 1,
                message.alternative_count,
                message.observation
            )
        } else if message.alternative_count > 1 {
            format!(
                " [DIVERGENT {}/{}; alternative {}/{} of observation {:x}]",
                message.variant_index + 1,
                message.variant_count,
                message.alternative_index + 1,
                message.alternative_count,
                message.observation
            )
        } else {
            format!(
                " [DIVERGENT {}/{}]",
                message.variant_index + 1,
                message.variant_count
            )
        };
        // Somebody coming into or leaving a voice channel is an event, never
        // something they said or wrote.
        let said = match message.presence {
            Some(presence) => format!(" {} the voice channel", presence.verb()),
            None => format!(": {}", message.content),
        };
        // The message's own Discord id, which a reply names; something said
        // in a voice channel or a presence notice has none.
        let id = if message.message_ids.is_empty() {
            String::new()
        } else {
            format!(" {}", ids_label(&message.message_ids))
        };
        let replying = reply_context(&message.replies_to);
        let speaker = message
            .speaker
            .as_ref()
            .map(|speaker| format!(" {}", speaker.format_badge()))
            .unwrap_or_default();
        out.line(format!(
            "[{}]{channel}{edited}{conflict}{id} {}{speaker}{replying}{said}",
            format_interval(message.created_at),
            message.author,
        ))?;
        // Each attachment on its own line under the message, with what
        // resolves it: the stored content handle, and the message it came
        // with (Discord id and anchor). A missing name or content is said.
        for attachment in &message.attached {
            let names = if attachment.names.is_empty() {
                "(no name)".to_owned()
            } else {
                attachment
                    .names
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            let contents = if attachment.contents.is_empty() {
                "(no stored content)".to_owned()
            } else {
                attachment
                    .contents
                    .iter()
                    .map(|handle| hex::encode_upper(handle.raw))
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            let ids = if message.message_ids.is_empty() {
                "(no message id)".to_owned()
            } else {
                message
                    .message_ids
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            out.line(format!(
                "  attachment {:x}: {names}; content {contents}; message {ids}, anchor {:x}",
                attachment.attachment, message.anchor
            ))?;
        }
    }
    Ok(())
}
pub fn channel_receipt(value: &ChannelReceipt, out: &mut Out<'_>) -> Result<()> {
    channel_receipt_counts(value, out)?;
    for note in &value.notes {
        out.note(format!("{}: {note}", value.channel_id))?;
    }
    for unreadable in &value.unreadable_replies {
        out.line(format!(
            "  ! {}: message {} stored without its reply relation, which is unreadable ({})",
            unreadable.channel_id, unreadable.message_id, unreadable.reason
        ))?;
    }
    Ok(())
}

fn channel_receipt_counts(value: &ChannelReceipt, out: &mut Out<'_>) -> Result<()> {
    if value.observations == 0 {
        return out.line(format!("  {}: no observations", value.channel_id));
    }
    match value.coverage {
        Some(interval) => out.line(format!(
            "  {}: {} observations; covered ({}, {}]{}",
            value.channel_id,
            value.observations,
            interval.after_exclusive,
            interval.through_inclusive,
            if interval.baseline {
                " (bounded baseline)"
            } else {
                ""
            }
        )),
        None => out.line(format!(
            "  {}: {} reconciled observations",
            value.channel_id, value.observations
        )),
    }
}
pub fn pull_header(report: &PullReport, out: &mut Out<'_>) -> Result<()> {
    if report.all_visible {
        if report.channels.is_empty() {
            out.line("Bot is not in any guilds or has no text-capable channels.")?;
        } else {
            out.line(format!(
                "Polling {} channels across {} guilds…",
                report.channels.len(),
                report.guilds
            ))?;
        }
    }
    Ok(())
}
pub fn pull(report: &PullReport, out: &mut Out<'_>) -> Result<()> {
    pull_header(report, out)?;
    for channel in &report.channels {
        match &channel.result {
            Ok(receipt) => channel_receipt(receipt, out)?,
            Err(error) => out.line(format!(
                "  ! {} ({}): {error}",
                channel.channel_id, channel.name
            ))?,
        }
    }
    Ok(())
}
pub fn channels(value: &ChannelListing, out: &mut Out<'_>) -> Result<()> {
    if !value.bot_in_any_guild {
        return out.line("Bot is not a member of any guilds. Invite it to a server first.");
    }
    for guild in &value.guilds {
        out.line(format!("{}  ({})", guild.name, guild.id))?;
        for channel in &guild.channels {
            out.line(format!(
                "  {:<12} #{:<30} {}",
                channel_type_label(channel.kind),
                channel.name,
                channel.id
            ))?;
        }
        out.line("")?;
    }
    Ok(())
}

fn channel_type_label(kind: i64) -> &'static str {
    match kind {
        0 => "text",
        1 => "dm",
        2 => "voice",
        3 => "group-dm",
        4 => "category",
        5 => "announcement",
        10 => "announce-thread",
        11 => "public-thread",
        12 => "private-thread",
        13 => "stage",
        14 => "directory",
        15 => "forum",
        16 => "media",
        _ => "other",
    }
}

/// One line per channel: who it is addressed to, and the addressing a call
/// published when it had to publish one.
pub fn addressed(channels: &[AddressedChannel], notes: &[String], out: &mut Out<'_>) -> Result<()> {
    for note in notes {
        out.note(note.clone())?;
    }
    if channels.is_empty() {
        return out.line("(no channel is addressed to anybody)");
    }
    for channel in channels {
        let whom = if channel.addressees.is_empty() {
            "nobody in particular".to_owned()
        } else {
            channel
                .addressees
                .iter()
                .map(|(id, label)| format!("{label} [{id:X}]"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let published = match channel.published {
            Some(addressing) => format!(" (addressing {addressing:X})"),
            None => String::new(),
        };
        out.line(format!(
            "channel {} is addressed to {whom}{published}",
            channel.channel_id
        ))?;
    }
    Ok(())
}

/// Exclusive voice notification periods
/// ([`crate::discord::operations::ExclusiveVoice`]): for each, whom it is
/// for in which channel and its state: requested (pending: no `discord live`
/// has applied it, so voice there is still shared), active (applied, by
/// which publisher, since when) or ended; and how many lines `discord live`
/// published in it. `defaulted` says the end was the default, not one asked
/// for. Nothing is called active before a publisher applied it.
pub fn exclusive_voice(
    periods: &[crate::discord::operations::ExclusiveVoice],
    notes: &[String],
    defaulted: Option<&str>,
    out: &mut Out<'_>,
) -> Result<()> {
    use hifitime::TimeScale;
    for note in notes {
        out.note(note.clone())?;
    }
    if periods.is_empty() {
        return out.line("(no exclusive voice period: voice notifies everyone)");
    }
    let now = crate::clock::now()?;
    let time = |at: hifitime::Epoch| at.to_gregorian_str(TimeScale::UTC);
    for period in periods {
        let whom = period
            .recipients
            .iter()
            .map(|(id, label)| format!("{label} [{id:X}]"))
            .collect::<Vec<_>>()
            .join(", ");
        let ended = if period.ended_by.is_empty() {
            String::new()
        } else {
            format!(
                ", ended by {}",
                period
                    .ended_by
                    .iter()
                    .map(|id| format!("{id:X}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let tail = format!(
            "(period {:X}{ended}; {} line(s) published in it)",
            period.period, period.lines
        );
        let line = match (&period.applied, period.end > now) {
            (None, true) if !period.behind.is_empty() => format!(
                "requested: channel {} for {whom} until {}, pending behind the period of {} \
                 that holds the channel now {tail}",
                period.channel_id,
                time(period.end),
                period.behind.join(", "),
            ),
            (None, true) => format!(
                "requested: channel {} for {whom} until {}, pending: no discord live has applied \
                 it yet, so voice there is still shared {tail}",
                period.channel_id,
                time(period.end),
            ),
            (Some((at, by)), true) => format!(
                "active: channel {} notifies only {whom} since {} until {} (applied by discord \
                 user {}) {tail}",
                period.channel_id,
                time(*at),
                time(period.end),
                by.join(", "),
            ),
            (Some((at, by)), false) => format!(
                "ended: channel {} notified only {whom} from {} until {} (applied by discord \
                 user {}) {tail}",
                period.channel_id,
                time(*at),
                time(period.end),
                by.join(", "),
            ),
            (None, false) => format!(
                "ended: channel {} for {whom}, requested {} and ended {} without being applied \
                 {tail}",
                period.channel_id,
                time(period.start),
                time(period.end),
            ),
        };
        out.line(line)?;
    }
    if let Some(default) = defaulted {
        out.line(format!(
            "no --for given: the period ends after the default {default}"
        ))?;
    }
    out.line(
        "an exclusive period routes nothing until discord live has applied it; from then it \
         narrows whom orient notifies of what discord live publishes in the channel, a line \
         keeps the recipients it was published with, and discord read and the pile are the \
         same for every reader",
    )
}

pub fn search(
    hits: &crate::storage::Noted<Vec<super::index::SearchHit>>,
    out: &mut Out<'_>,
) -> Result<()> {
    out.notes(&hits.notes)?;
    if hits.value.is_empty() {
        return out.line("No matching Discord messages.");
    }
    for hit in &hits.value {
        let score = hit
            .score
            .map(|value| format!(" (score {value:.3})"))
            .unwrap_or_default();
        out.line(format!(
            "[{}] #{} id={} {}: {}{score}",
            hit.created_at, hit.channel, hit.message, hit.author, hit.content
        ))?;
    }
    Ok(())
}

pub fn indexed(docs: [usize; 2], out: &mut Out<'_>) -> Result<()> {
    out.line(format!(
        "Indexed Discord: {} word document(s), {} trigram document(s).",
        docs[0], docs[1]
    ))
}
