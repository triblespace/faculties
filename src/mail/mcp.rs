//! Independent Mail MCP schemas, literal prose, exact encrypted credentials, and resident attachments.
use super::{operations::*, render};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;
use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::path::PathBuf;
use triblespace::prelude::Id;

const TOOLS: &[Tool] = &[
    Tool { name: "mail_account_set", description: "Publish a full-state mail-account configuration, or reconcile every current fork. Accept only exact existing encrypted Secrets versions; omit credential_version only to inherit one settled current credential. No password or host-path input.", input_schema: r#"{"type":"object","properties":{"account":{"type":"string"},"address":{"type":"string"},"display_name":{"type":"string"},"imap_endpoint":{"type":"string","description":"Implicit-TLS IMAP endpoint as host:port, normally port 993."},"smtp_endpoint":{"type":"string","description":"Implicit-TLS SMTP endpoint as host:port."},"username":{"type":"string"},"credential_version":{"type":"string"},"disabled":{"type":"boolean","default":false},"quiet":{"type":"boolean","default":false,"description":"Store inbound mail without making it attention for anyone (an archive fetched for bookkeeping)."}},"required":["address","display_name","imap_endpoint","smtp_endpoint"],"additionalProperties":false}"# },
    Tool { name: "mail_account_list", description: "List resident account identities, configuration heads and disabled/quiet/forked state without opening credential plaintext.", input_schema: r#"{"type":"object","properties":{},"required":[],"additionalProperties":false}"# },
    Tool { name: "mail_fetch", description: "Observe every enabled account read-only over IMAP: EXAMINE each selected mailbox (default INBOX), UID SEARCH it, and fetch with BODY.PEEK[] only the UIDs not yet observed under its current UIDVALIDITY. Nothing on the server is flagged, moved or deleted. Optional criteria are ANDed IMAP SEARCH keys; dates are YYYY-MM-DD or D-Mon-YYYY and compare against the server's received date.", input_schema: r#"{"type":"object","properties":{"mailboxes":{"type":"array","items":{"type":"string"},"default":[],"description":"Exact server mailbox names; empty means INBOX."},"all_mailboxes":{"type":"boolean","default":false,"description":"Examine every selectable mailbox the server lists; excludes mailboxes."},"from":{"type":"string","description":"IMAP SEARCH FROM substring."},"subject":{"type":"string","description":"IMAP SEARCH SUBJECT substring."},"since":{"type":"string","description":"IMAP SEARCH SINCE date."},"before":{"type":"string","description":"IMAP SEARCH BEFORE date."}},"required":[],"additionalProperties":false}"# },
    Tool { name: "mail_draft", description: "Create one immutable draft and its deterministic Decide authorization proposal. Text is literal. Attach stored files by exact Files entity or single-file import ID (file_ids), and/or host files by absolute path on the host the MCP server runs on, read with the server process's permissions, which are a capability, not authority: pass only paths the user or task authorizes, and workspace selection authorizes none (attachments). A folder import is refused. Does not send mail.", input_schema: r#"{"type":"object","properties":{"account":{"type":"string"},"to":{"type":"array","items":{"type":"string"},"default":[]},"cc":{"type":"array","items":{"type":"string"},"default":[]},"bcc":{"type":"array","items":{"type":"string"},"default":[]},"subject":{"type":"string"},"body":{"type":"string"},"file_ids":{"type":"array","items":{"type":"string"},"default":[],"description":"Exact 32-hex Files entity IDs or single-file import IDs."},"attachments":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string"},"mime":{"type":"string"},"path":{"type":"string","description":"Absolute path of the attachment on the MCP server's host."}},"required":["name","mime","path"],"additionalProperties":false},"default":[]}},"required":["account","subject","body"],"additionalProperties":false,"anyOf":[{"required":["to"],"properties":{"to":{"minItems":1}}},{"required":["cc"],"properties":{"cc":{"minItems":1}}},{"required":["bcc"],"properties":{"bcc":{"minItems":1}}}]}"# },
    Tool { name: "mail_reply", description: "Create a reply draft using one unambiguous existing wire message and explicit sending account. Addresses Reply-To, or else From; all=true also addresses the parent's To and Cc, minus the sending account's own addresses. Body is literal, including @-; does not send mail. Returns the draft's recipients.", input_schema: r#"{"type":"object","properties":{"account":{"type":"string"},"message":{"type":"string"},"body":{"type":"string"},"all":{"type":"boolean"}},"required":["account","message","body"],"additionalProperties":false}"# },
    Tool { name: "mail_send", description: "Submit one Decide-authorized immutable draft under host-serialized per-account execution. Persist its send attempt before SMTP and acceptance afterward. Never automatically retry an uncertain attempt; host must serialize other processes/replicas too.", input_schema: r#"{"type":"object","properties":{"draft":{"type":"string"}},"required":["draft"],"additionalProperties":false}"# },
    Tool { name: "mail_outbox", description: "List resident draft intents and their pending, accepted, or uncertain delivery state.", input_schema: r#"{"type":"object","properties":{},"required":[],"additionalProperties":false}"# },
    Tool { name: "mail_list", description: "List resident inbound projections for an explicit active Relations persona. This is not a fetch and does not mark messages read.", input_schema: r#"{"type":"object","properties":{"persona":{"type":"string"},"unread":{"type":"boolean","default":false},"spam":{"type":"boolean","default":false}},"required":["persona"],"additionalProperties":false}"# },
    Tool { name: "mail_read", description: "Publish intrinsic read/seen evidence for an explicit active Relations persona and wire message. This marks read; use mail_show to display contents.", input_schema: r#"{"type":"object","properties":{"persona":{"type":"string"},"message":{"type":"string"}},"required":["persona","message"],"additionalProperties":false}"# },
    Tool { name: "mail_show", description: "Display every resident parser projection for one wire message, without marking it read or fetching mail.", input_schema: r#"{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false}"# },
    Tool { name: "mail_attachments", description: "List the attachments of one wire message: ordinal, original filename, media type, size, BLAKE3 content handle and occurrence id, or what is not resident. Returns no bytes and records nothing; the host CLI `mail attachments --save <dir>` writes the files.", input_schema: r#"{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false}"# },
    Tool { name: "mail_search", description: "Search resident projected subjects/bodies; does not fetch or mark read. By default ranks by BM25 word tokens (subject 1.0, body 0.5). literal=true instead returns every message whose subject or body contains the query as a case-insensitive substring (invoice numbers, address fragments, parts of compound words), unranked.", input_schema: r#"{"type":"object","properties":{"query":{"type":"string"},"literal":{"type":"boolean","default":false}},"required":["query"],"additionalProperties":false}"# },
    Tool { name: "mail_similar", description: "Rank resident messages by meaning to a text in the WeMM space, over parsed subjects and bodies. Scores are reconstructed cosines, not calibrated relevance. Requires the wemm build; the query is embedded by the resident `faculties maintain` (this process loads no model) and that maintainer derives the rows in the background; a partial index says so. Reports truncation when capped; limit=0 returns all scored messages.", input_schema: r#"{"type":"object","properties":{"text":{"type":"string"},"limit":{"type":"integer","minimum":0,"default":10,"description":"Maximum hits (0 = unlimited)."}},"required":["text"],"additionalProperties":false}"# },
];
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountSet {
    account: Option<String>,
    address: String,
    display_name: String,
    imap_endpoint: String,
    smtp_endpoint: String,
    username: Option<String>,
    credential_version: Option<String>,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    quiet: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fetch {
    #[serde(default)]
    mailboxes: Vec<String>,
    #[serde(default)]
    all_mailboxes: bool,
    from: Option<String>,
    subject: Option<String>,
    since: Option<String>,
    before: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostAttachment {
    name: String,
    mime: String,
    path: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    account: String,
    #[serde(default)]
    to: Vec<String>,
    #[serde(default)]
    cc: Vec<String>,
    #[serde(default)]
    bcc: Vec<String>,
    subject: String,
    body: String,
    #[serde(default)]
    file_ids: Vec<String>,
    #[serde(default, deserialize_with = "crate::mcp::object::vec")]
    attachments: Vec<HostAttachment>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    account: String,
    message: String,
    body: String,
    #[serde(default)]
    all: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Send {
    draft: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    persona: String,
    #[serde(default)]
    unread: bool,
    #[serde(default)]
    spam: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    persona: String,
    message: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    message: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    #[serde(default)]
    literal: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Similar {
    text: String,
    #[serde(default = "default_similar_limit")]
    limit: usize,
}
fn default_similar_limit() -> usize {
    10
}

fn text(value: &str, field: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(invalid_arguments(format!("{field} must not contain NUL")));
    }
    Ok(())
}
fn nonempty(value: &str, field: &str) -> Result<()> {
    text(value, field)?;
    if value.trim().is_empty() {
        return Err(invalid_arguments(format!("{field} must not be empty")));
    }
    Ok(())
}
fn exact_id(value: &str) -> Result<Id> {
    if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid_arguments(
            "expected one exact nonzero 32-digit hexadecimal id",
        ));
    }
    Id::from_hex(value)
        .ok_or_else(|| invalid_arguments("expected one exact nonzero 32-digit hexadecimal id"))
}

fn line_text(value: &str, field: &str) -> Result<()> {
    nonempty(value, field)?;
    if value.contains(['\r', '\n']) {
        return Err(invalid_arguments(format!("{field} must be one line")));
    }
    Ok(())
}
fn fetch_request(args: Fetch) -> Result<FetchRequest> {
    if args.all_mailboxes && !args.mailboxes.is_empty() {
        return Err(invalid_arguments(
            "all_mailboxes and mailboxes are mutually exclusive",
        ));
    }
    for mailbox in &args.mailboxes {
        line_text(mailbox, "mailboxes")?;
    }
    for (field, value) in [("from", &args.from), ("subject", &args.subject)] {
        if let Some(value) = value {
            line_text(value, field)?;
        }
    }
    let date = |field: &str, value: Option<String>| -> Result<Option<super::SearchDate>> {
        value
            .map(|value| {
                super::SearchDate::parse(&value).ok_or_else(|| {
                    invalid_arguments(format!("{field} must be YYYY-MM-DD or D-Mon-YYYY"))
                })
            })
            .transpose()
    };
    Ok(FetchRequest {
        mailboxes: if args.all_mailboxes {
            super::MailboxSelection::All
        } else if args.mailboxes.is_empty() {
            super::MailboxSelection::Inbox
        } else {
            super::MailboxSelection::Named(args.mailboxes)
        },
        criteria: super::SearchCriteria {
            from: args.from,
            subject: args.subject,
            since: date("since", args.since)?,
            before: date("before", args.before)?,
        },
    })
}

#[derive(Clone, Debug)]
pub struct Mail {
    operations: super::operations::Mail,
    files: crate::files::operations::Files,
}
impl Mail {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            operations: super::operations::Mail::with_storage(storage.clone()),
            files: crate::files::operations::Files::with_storage(storage),
        }
    }
}
impl Faculty for Mail {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::mail::DEFAULT_SCOPE_ID]
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "mail_account_set" => {
                let args: AccountSet = decode_arguments(arguments)?;
                for (field, value) in [
                    ("address", &args.address),
                    ("display_name", &args.display_name),
                    ("imap_endpoint", &args.imap_endpoint),
                    ("smtp_endpoint", &args.smtp_endpoint),
                ] {
                    nonempty(value, field)?;
                }
                if let Some(username) = &args.username {
                    nonempty(username, "username")?;
                }
                if let Some(account) = &args.account {
                    nonempty(account, "account")?;
                }
                let credential_version = args
                    .credential_version
                    .as_deref()
                    .map(exact_id)
                    .transpose()?;
                if args.account.is_none() && credential_version.is_none() {
                    return Err(invalid_arguments(
                        "a new account requires one exact credential_version",
                    ));
                }
                let value = self.operations.account_set(AccountOptions {
                    account: args.account,
                    address: args.address,
                    display_name: args.display_name,
                    imap_endpoint: args.imap_endpoint,
                    smtp_endpoint: args.smtp_endpoint,
                    username: args.username,
                    credential_version,
                    disabled: args.disabled,
                    quiet: args.quiet,
                })?;
                for notice in &value.notices {
                    out.line(notice)?;
                }
                render::account_set(&value, out)
            }
            "mail_account_list" => {
                let _: Empty = decode_arguments(arguments)?;
                render::accounts(&self.operations.account_list()?, out)
            }
            "mail_fetch" => {
                let args: Fetch = decode_arguments(arguments)?;
                render::fetched(&self.operations.fetch(fetch_request(args)?)?, out)
            }
            "mail_draft" => {
                let args: Draft = decode_arguments(arguments)?;
                nonempty(&args.account, "account")?;
                text(&args.subject, "subject")?;
                text(&args.body, "body")?;
                if args.to.is_empty() && args.cc.is_empty() && args.bcc.is_empty() {
                    return Err(invalid_arguments("draft requires at least one recipient"));
                }
                for value in args.to.iter().chain(&args.cc).chain(&args.bcc) {
                    nonempty(value, "recipient")?;
                }
                let mut attachments = args
                    .file_ids
                    .iter()
                    .map(|id| {
                        exact_id(id)?;
                        Ok(DraftAttachment::File(self.files.file_entity(id)?))
                    })
                    .collect::<Result<Vec<_>>>()?;
                // Path attachments share one budget for the whole call.
                let mut budget = crate::mcp::input::InputBudget::per_call();
                for value in args.attachments {
                    text(&value.name, "attachment name")?;
                    let media_type = crate::files::normalize_media_type(&value.mime)
                        .map_err(invalid_arguments)?;
                    let bytes = budget.host_file(&value.path)?.to_vec();
                    attachments.push(DraftAttachment::Resident(super::AttachmentData {
                        filename: value.name,
                        media_type,
                        bytes,
                    }));
                }
                render::draft(
                    &self.operations.draft(DraftRequest {
                        account: args.account,
                        to: args.to,
                        cc: args.cc,
                        bcc: args.bcc,
                        subject: args.subject,
                        body: args.body,
                        attachments,
                    })?,
                    out,
                )
            }
            "mail_reply" => {
                let args: Reply = decode_arguments(arguments)?;
                nonempty(&args.account, "account")?;
                nonempty(&args.message, "message")?;
                text(&args.body, "body")?;
                render::draft(
                    &self.operations.reply(ReplyRequest {
                        account: args.account,
                        message: args.message,
                        body: args.body,
                        all: args.all,
                    })?,
                    out,
                )
            }
            "mail_send" => {
                let args: Send = decode_arguments(arguments)?;
                nonempty(&args.draft, "draft")?;
                render::sent(&self.operations.send(&args.draft)?, out)
            }
            "mail_outbox" => {
                let _: Empty = decode_arguments(arguments)?;
                render::outbox(&self.operations.outbox()?, out)
            }
            "mail_list" => {
                let args: List = decode_arguments(arguments)?;
                nonempty(&args.persona, "persona")?;
                render::inbox(
                    &self
                        .operations
                        .list(&args.persona, args.unread, args.spam)?,
                    out,
                )
            }
            "mail_read" => {
                let args: Read = decode_arguments(arguments)?;
                nonempty(&args.persona, "persona")?;
                nonempty(&args.message, "message")?;
                render::read(&self.operations.read(&args.persona, &args.message)?, out)
            }
            "mail_show" => {
                let args: Show = decode_arguments(arguments)?;
                nonempty(&args.message, "message")?;
                render::show(&self.operations.show(&args.message)?, out)
            }
            "mail_attachments" => {
                let args: Show = decode_arguments(arguments)?;
                nonempty(&args.message, "message")?;
                render::attachments(&self.operations.attachments(&args.message)?, out)
            }
            "mail_search" => {
                let args: Search = decode_arguments(arguments)?;
                text(&args.query, "query")?;
                render::search(&self.operations.search(&args.query, args.literal)?, out)
            }
            "mail_similar" => {
                let args: Similar = decode_arguments(arguments)?;
                text(&args.text, "text")?;
                render::search(&self.operations.similar(&args.text, args.limit)?, out)
            }
            _ => bail!("unknown Mail MCP tool {name:?}"),
        }
    }
}
