//! `mail` — collection-native RFC 5322 evidence, intent, and receipt faculty.

#[cfg(test)]
use crate::storage::FactRead;
use std::cell::RefCell;
use std::collections::BTreeSet;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};

use crate::clock;
#[cfg(test)]
use crate::collection_names::open_configured;
use crate::files;
use crate::mail::{self, AccountConfigInput, DraftInput, Head, SendAttemptInput};
use crate::mail_imap;
use crate::relations;
use crate::schemas::{
    decide as decide_schema, files as files_schema, mail as mail_schema,
    relations as relations_schema,
};
#[cfg(test)]
use crate::secrets::storage as secret_storage;
use crate::secrets::SecretsSnapshot;
#[cfg(test)]
use crate::storage::{load_signer, open_pile_strict_as};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, Noted};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use lettre::address::{Address as SmtpAddress, Envelope as LettreEnvelope};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{SmtpTransport, Transport};
use triblespace::core::blob::encodings::succinctarchive::Rank9AcceleratedSuccinctArchiveBlob;
use triblespace::core::collection::Collection;
#[cfg(test)]
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
type PileSnapshot = AcquiringReader<FacultySnapshot>;
use triblespace::prelude::*;

#[derive(Clone, Debug)]
pub struct AccountOptions {
    pub account: Option<String>,
    pub address: String,
    pub display_name: String,
    /// Implicit-TLS IMAP endpoint as `host:port` (normally port 993).
    pub imap_endpoint: String,
    pub smtp_endpoint: String,
    pub username: Option<String>,
    pub credential_version: Option<Id>,
    pub disabled: bool,
    /// Store this mailbox's inbound mail without making it attention.
    pub quiet: bool,
}
#[derive(Clone, Debug)]
pub struct AccountSetReceipt {
    pub account: Id,
    pub config: Id,
    pub credential: Id,
    pub changed: bool,
    pub notices: Vec<String>,
}
#[derive(Clone, Debug)]
pub enum AccountState {
    Missing,
    Forked(Vec<Id>),
    Configured {
        config: Id,
        address: String,
        enabled: bool,
        quiet: bool,
    },
}
#[derive(Clone, Debug)]
pub struct AccountSummary {
    pub account: Id,
    pub state: AccountState,
}
#[derive(Clone, Debug)]
pub enum DraftAttachment {
    File(Id),
    Resident(mail::AttachmentData),
}
#[derive(Clone, Debug)]
pub struct DraftRequest {
    pub account: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<DraftAttachment>,
}
#[derive(Clone, Debug)]
pub struct ReplyRequest {
    pub message: String,
    pub account: String,
    pub body: String,
    /// Reply to every original recipient (the parent's To and Cc) as well as
    /// its Reply-To or From, minus the sending account's own addresses.
    pub all: bool,
}
#[derive(Clone, Debug)]
pub struct DraftReceipt {
    pub draft: Id,
    pub decision: Id,
    /// The draft's exact recipients, shown before the Decisions gate.
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}
#[derive(Clone, Debug)]
pub enum SendStatus {
    AlreadyAccepted,
    Accepted(mail::AcceptedReply),
}
#[derive(Clone, Debug)]
pub struct SendReceipt {
    pub draft: Id,
    pub attempt: Id,
    pub status: SendStatus,
}
#[derive(Clone, Debug)]
pub enum DraftDelivery {
    Pending,
    Uncertain(Id),
    Accepted(Id),
    MultipleAttempts,
}
#[derive(Clone, Debug)]
pub struct DraftStatus {
    pub draft: Id,
    pub subject: String,
    pub delivery: DraftDelivery,
}
#[derive(Clone, Debug)]
pub struct InboxMessage {
    pub projection: mail::ProjectionView,
    pub unread: bool,
}
#[derive(Clone, Debug)]
pub struct ReadReceipt {
    pub wire: Id,
    pub observation: Id,
    pub reader: Id,
}
/// One inbound attachment occurrence of a wire message, read without
/// publishing anything.
#[derive(Clone, Debug)]
pub struct AttachmentListing {
    pub occurrence: Id,
    pub ordinal: Option<u64>,
    pub file: Option<Id>,
    pub state: AttachmentState,
}
#[derive(Clone, Debug)]
pub enum AttachmentState {
    /// The exact bytes and the name and media type the Files record carries.
    Resident {
        filename: String,
        media_type: String,
        content: [u8; 32],
        bytes: anybytes::Bytes,
    },
    /// What is not resident here (the occurrence, its Files record, or a blob).
    NotResident(String),
}
#[derive(Clone, Debug)]
pub struct AccountFetched {
    pub account: Id,
    pub config: Id,
    pub address: String,
    /// Messages newly observed, summed over `mailboxes`.
    pub fetched: usize,
    pub mailboxes: Vec<mail::MailboxFetched>,
}
/// What one read-only fetch looks at. The default is every unseen-by-us
/// message in `INBOX` of every enabled account.
#[derive(Clone, Debug, Default)]
pub struct FetchRequest {
    pub mailboxes: mail::MailboxSelection,
    pub criteria: mail::SearchCriteria,
}

/// Configured direct Mail operations. Each call observes maintained Mail, Files,
/// Decide, Relations and Secrets through one shared store snapshot.
/// Text and attachments are resident values; no argv, host-path expansion, or ambient persona.
#[derive(Clone, Debug)]
pub struct Mail {
    storage: crate::storage::Storage,
}
impl Mail {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self { storage }
    }
    fn with_operation<T>(&self, execute: impl FnOnce(&Storage) -> Result<T>) -> Result<T> {
        self.storage.scope(|storage| {
            let context = Storage::from_storage(storage.clone(), Scopes::FIXED)?;
            let result = execute(&context);
            let result = match result {
                Ok(value) => Ok(value),
                Err(error) if context.published.get() => Err(error.context(
                    "Mail action failed after facts were committed; publication was not rolled back",
                )),
                Err(error) => Err(error),
            };
            let notices = context.notices.take();
            match result {
                Err(error) if !notices.is_empty() => Err(error.context(notices.join("\n"))),
                other => other,
            }
        })
    }
    /// [`Self::with_operation`] over what is here: `execute` reads through
    /// [`Storage::views_read`], and the answer carries a note naming each
    /// foundation the read could not load. Not finding something while one
    /// is away refuses with the note. Everything that selects an account
    /// configuration or credential, supersedes one, or sends decides on a
    /// complete read instead ([`Storage::views`]): a newer, disabled or
    /// revoked binding may be held in the unread foundation.
    fn with_read_operation<T>(
        &self,
        execute: impl FnOnce(&Storage) -> Result<T>,
    ) -> Result<Noted<T>> {
        let notes = std::cell::RefCell::new(Vec::new());
        let result = self.with_operation(|storage| {
            let result = execute(storage);
            *notes.borrow_mut() = storage.notes.take();
            result
        });
        let notes = notes.into_inner();
        match result {
            Ok(value) => Ok(Noted { value, notes }),
            Err(error) => Err(crate::storage::with_unread_notes(error, &notes)),
        }
    }
    pub fn account_set(&self, input: AccountOptions) -> Result<AccountSetReceipt> {
        self.update_account(input, None)
    }
    /// Host credential-provisioning interface. MCP accepts exact Secrets versions instead.
    pub fn account_set_with_password(
        &self,
        input: AccountOptions,
        password: String,
    ) -> Result<AccountSetReceipt> {
        self.update_account(input, Some(password))
    }
    fn update_account(
        &self,
        input: AccountOptions,
        password: Option<String>,
    ) -> Result<AccountSetReceipt> {
        self.with_operation(|storage| {
            account_set(
                storage,
                input.account,
                input.address,
                input.display_name,
                input.imap_endpoint,
                input.smtp_endpoint,
                input.username,
                password,
                input.credential_version,
                input.disabled,
                input.quiet,
            )
        })
    }
    pub fn account_list(&self) -> Result<Noted<Vec<AccountSummary>>> {
        self.with_read_operation(account_list)
    }
    /// Observe every enabled account's selected mailboxes read-only over IMAP:
    /// EXAMINE, UID SEARCH, and BODY.PEEK[] for each UID not yet observed under
    /// the mailbox's current UIDVALIDITY. Nothing on the server is changed.
    pub fn fetch(&self, request: FetchRequest) -> Result<Vec<AccountFetched>> {
        self.with_operation(|storage| cmd_fetch(storage, request))
    }
    pub fn draft(&self, input: DraftRequest) -> Result<DraftReceipt> {
        self.with_operation(|storage| cmd_draft(storage, input))
    }
    pub fn reply(&self, input: ReplyRequest) -> Result<DraftReceipt> {
        self.with_operation(|storage| cmd_reply(storage, input))
    }
    /// Submit one authorized immutable draft. Deployments MUST externally serialize
    /// SMTP execution per account, including other processes/replicas. An uncertain
    /// durable attempt is never retried automatically.
    pub fn send(&self, draft: &str) -> Result<SendReceipt> {
        self.with_operation(|storage| cmd_send(storage, draft))
    }
    pub fn outbox(&self) -> Result<Noted<Vec<DraftStatus>>> {
        self.with_read_operation(cmd_outbox)
    }
    pub fn list(
        &self,
        persona: &str,
        unread: bool,
        spam: bool,
    ) -> Result<Noted<Vec<InboxMessage>>> {
        self.with_read_operation(|storage| cmd_list(storage, persona, unread, spam))
    }
    /// Add intrinsic seen evidence; this does not display the message. The
    /// evidence is one more record beside the message, so it is written over
    /// what is here.
    pub fn read(&self, persona: &str, message: &str) -> Result<Noted<ReadReceipt>> {
        self.with_read_operation(|storage| cmd_read(storage, message, persona))
    }
    pub fn show(&self, message: &str) -> Result<Noted<Vec<mail::ProjectionView>>> {
        self.with_read_operation(|storage| cmd_show(storage, message))
    }
    /// List every attachment occurrence of one wire message with its exact
    /// bytes. A pure read: publishes nothing, records no read evidence.
    pub fn attachments(&self, message: &str) -> Result<Noted<Vec<AttachmentListing>>> {
        self.with_read_operation(|storage| cmd_attachments(storage, message))
    }
    /// Ranked word search over projected subjects and bodies (BM25), or with
    /// `literal` every projection whose subject or body contains `query` as a
    /// case-insensitive substring (trigram prefilter, then confirmed). See
    /// [`mail::index`].
    pub fn search(&self, query: &str, literal: bool) -> Result<Noted<Vec<mail::index::SearchHit>>> {
        self.storage
            .scope(|storage| mail::index::search(storage, query, literal))
    }
    /// Observe one synthetic raw message as IMAP UID `uid` of a fixed test
    /// account and return its wire id: what a fetch publishes, with no
    /// account configuration or server.
    #[cfg(test)]
    pub(crate) fn observe_synthetic(&self, uid: u32, raw: &[u8]) -> Result<Id> {
        let account = Id::new([0x5a; 16]).expect("nonzero id");
        let config = Id::new([0x5b; 16]).expect("nonzero id");
        let publication = mail::imap_publication(account, config, "INBOX", 1, uid, raw)?;
        self.with_operation(|storage| {
            publish_source_publication_with(
                &publication,
                storage.scopes,
                |scope, fragment, description| storage.publish(scope, fragment, description),
            )
        })?;
        Ok(publication.wire)
    }
    /// [`Self::search`]'s ranked words as one source of the universal search.
    pub fn search_hits(
        &self,
        query: &str,
    ) -> Result<crate::search::SourceRead<mail::index::SearchHit>> {
        self.storage
            .scope(|storage| mail::index::search_hits(storage, query))
    }
    /// Register the search covers and bring them up to date over the mail
    /// already held; later writes keep them current.
    pub fn index(&self) -> Result<[usize; 4]> {
        self.storage.scope(mail::index::index)
    }
    /// Projections ranked by meaning to `text` (WeMM), embedded by the
    /// resident maintainer (`crate::wemm::resident`): this process binds no
    /// model.
    #[cfg(feature = "wemm")]
    pub fn similar(&self, text: &str, limit: usize) -> Result<Noted<Vec<mail::index::SearchHit>>> {
        anyhow::ensure!(!text.trim().is_empty(), "mail similar requires a query");
        self.storage.require_ambient_models("mail similar")?;
        let asked =
            crate::wemm::Asked::text(&self.storage, text, crate::wemm::resident::SIMILAR_WAIT)?;
        self.storage.scope(|storage| {
            mail::index::similar(storage, crate::wemm::Scorer::Asked(&asked), text, limit)
        })
    }
    /// [`Self::similar`] with a model already bound in this process.
    #[cfg(feature = "wemm")]
    pub fn similar_with(
        &self,
        session: &crate::wemm::Session,
        text: &str,
        limit: usize,
    ) -> Result<Noted<Vec<mail::index::SearchHit>>> {
        self.storage.scope(|storage| {
            mail::index::similar(storage, crate::wemm::Scorer::Bound(session), text, limit)
        })
    }
    #[cfg(not(feature = "wemm"))]
    pub fn similar(
        &self,
        _text: &str,
        _limit: usize,
    ) -> Result<Noted<Vec<mail::index::SearchHit>>> {
        crate::wemm_unavailable()
    }
    /// Derive the WeMM rows Mail's subjects and bodies are missing, with a
    /// model already bound: what `faculties maintain` runs whenever the pile
    /// grows. Fetching never embeds.
    #[cfg(feature = "wemm")]
    pub fn derive_wemm(&self, session: &crate::wemm::Session) -> Result<crate::wemm::Derived> {
        self.storage
            .scope(|storage| mail::index::derive_wemm(storage, session))
    }
}

#[derive(Clone, Copy)]
struct Scopes {
    mail: Id,
    files: Id,
    decisions: Id,
    relations: Id,
}

impl Scopes {
    const FIXED: Self = Self {
        mail: mail_schema::DEFAULT_SCOPE_ID,
        files: files_schema::DEFAULT_SCOPE_ID,
        decisions: decide_schema::DEFAULT_SCOPE_ID,
        relations: relations_schema::DEFAULT_SCOPE_ID,
    };
}

struct CollectionView {
    facts: FactArchive,
    reader: PileSnapshot,
}

struct Views {
    mail: CollectionView,
    files: CollectionView,
    decisions: CollectionView,
    relations: CollectionView,
    secrets: SecretsSnapshot<PileSnapshot>,
}

struct Storage {
    storage: crate::storage::Storage,
    scopes: Scopes,
    notices: RefCell<Vec<String>>,
    /// What reads through [`Self::views_read`] could not load.
    notes: RefCell<Vec<String>>,
    // Whether this action already committed, so a later failure reports that
    // its publication was not rolled back.
    published: std::cell::Cell<bool>,
}

impl Storage {
    fn from_storage(storage: crate::storage::Storage, scopes: Scopes) -> Result<Self> {
        let node = storage.node_key()?.id();
        Ok(Self {
            storage: storage.with_expected_signer(node),
            scopes,
            notices: RefCell::new(Vec::new()),
            notes: RefCell::new(Vec::new()),
            published: std::cell::Cell::new(false),
        })
    }

    #[cfg(test)]
    fn open(pile: &Path, key: Option<&Path>, scopes: Scopes) -> Result<Self> {
        Self::from_storage(
            crate::storage::Storage::shared(pile.to_owned(), key.map(Path::to_owned)),
            scopes,
        )
    }

    /// Every view read completely, or refused.
    fn views(&self) -> Result<Views> {
        self.views_in(false)
    }

    /// Every view over what is here; a note in [`Self::notes`] names each
    /// foundation that could not be loaded.
    fn views_read(&self) -> Result<Views> {
        self.views_in(true)
    }

    fn views_in(&self, partial: bool) -> Result<Views> {
        let read = |snapshot: &PileSnapshot,
                    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
                    label: &str| {
            if partial {
                crate::storage::acquire_facts_noted(
                    snapshot,
                    rank9,
                    label,
                    &mut self.notes.borrow_mut(),
                )
            } else {
                crate::storage::acquire_facts(snapshot, rank9)
            }
        };
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let mail_collection = self.storage.open_collection_read_as(
                writer.store(),
                self.scopes.mail,
                &node,
                runtime,
            )?;
            let files_collection = self.storage.open_collection_read_as(
                writer.store(),
                self.scopes.files,
                &node,
                runtime,
            )?;
            let decisions_collection = self.storage.open_collection_read_as(
                writer.store(),
                self.scopes.decisions,
                &node,
                runtime,
            )?;
            let relations_collection = self.storage.open_collection_read_as(
                writer.store(),
                self.scopes.relations,
                &node,
                runtime,
            )?;
            let secrets_collection =
                self.storage
                    .open_secrets_read_as(writer.store(), &node, runtime)?;
            let (_, mail_rank9) =
                crate::storage::attach_fact_indexes(writer.store(), mail_collection)?;
            let (_, files_rank9) =
                crate::storage::attach_fact_indexes(writer.store(), files_collection)?;
            let (_, decisions_rank9) =
                crate::storage::attach_fact_indexes(writer.store(), decisions_collection)?;
            let (_, relations_rank9) =
                crate::storage::attach_fact_indexes(writer.store(), relations_collection)?;
            // Select the stored Mail/Files/Decide/Relations cover through
            // the same final snapshot as the explicit Secrets upkeep below.
            // Raw residual foundations stay pending; writers attach their
            // source's frontier after publication.
            let secrets = writer
                .observe_secrets(secrets_collection, runtime)
                .context("observe configured Secrets collection")?;
            // Secrets attachment owns the final immutable pile snapshot. Attach
            // every maintained view through that same world so Mail
            // facts, file payloads, decisions, relations, and credentials can
            // never be assembled from different store prefixes.
            let store_snapshot = secrets.store_snapshot().clone();
            let mail_facts = read(&store_snapshot, mail_rank9, "Mail")
                .context("read maintained Mail fact collection")?;
            let files_facts = read(&store_snapshot, files_rank9, "Files")
                .context("read maintained Files fact collection")?;
            let decisions_facts = read(&store_snapshot, decisions_rank9, "Decisions")
                .context("read maintained Decide fact collection")?;
            let relations_facts = read(&store_snapshot, relations_rank9, "Relations")
                .context("read maintained Relations fact collection")?;
            Ok(Views {
                mail: CollectionView {
                    facts: mail_facts,
                    reader: store_snapshot.clone(),
                },
                files: CollectionView {
                    facts: files_facts,
                    reader: store_snapshot.clone(),
                },
                decisions: CollectionView {
                    facts: decisions_facts,
                    reader: store_snapshot.clone(),
                },
                relations: CollectionView {
                    facts: relations_facts,
                    reader: store_snapshot,
                },
                secrets,
            })
        })
    }

    fn add_login_item(&self, name: &str, username: &str, password: &str) -> Result<Id> {
        self.storage.with_authored(|writer, runtime| {
            let collection = match writer.key() {
                crate::storage::NodeKey::Legacy(signer) => self.storage.open_secrets_collection(
                    writer.store(),
                    signer.verifying_key(),
                    runtime,
                    true,
                )?,
                crate::storage::NodeKey::Keyed(_) => {
                    let node = writer.key().id();
                    let c = self
                        .storage
                        .open_secrets_read_as(writer.store(), &node, runtime)?;
                    writer.preflight_write(c.source(), runtime)?;
                    c
                }
            };
            let fields = [
                crate::secrets::item::FieldInput {
                    role: crate::secrets::schema::ROLE_USERNAME,
                    label: None,
                    value: crate::secrets::item::FieldValue::Text(username),
                },
                crate::secrets::item::FieldInput {
                    role: crate::secrets::schema::ROLE_PASSWORD,
                    label: None,
                    value: crate::secrets::item::FieldValue::Text(password),
                },
            ];
            let id = crate::secrets::add_item_to_colony_authored(
                &self.storage,
                writer,
                collection,
                runtime,
                name,
                crate::secrets::item::ItemInput {
                    fields: &fields,
                    attachments: &[],
                },
            )
            .context("publish mailbox Login item to configured Secrets collection")?;
            writer
                .ensure_downstream(collection.source())
                .context("Mailbox Login item committed, but ensuring its views failed")?;
            Ok(id)
        })
    }

    fn publish(&self, scope: Id, fragment: Fragment, description: &str) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection =
                self.storage
                    .open_collection_write_as(writer.store(), scope, &node, runtime)?;
            let mut fragment = fragment;
            fragment.describe_with(entity! { metadata::description: description.to_owned() });
            writer
                .commit(collection, fragment)
                .with_context(|| format!("commit collection {scope:x}"))?;
            self.published.set(true);
            writer
                .ensure_downstream(collection)
                .context("Mail facts were committed, but ensuring their derived views failed")
        })
    }

    #[cfg(test)]
    fn close(self) -> Result<()> {
        self.storage.close()
    }
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn point_now() -> Result<mail::IntervalValue> {
    clock::point_now()
}

fn relation_persona(views: &Views, raw: &str) -> Result<Id> {
    relations::resolve_person(&views.relations.reader, &views.relations.facts, raw, false)?
        .require_unique("active Relations person", &raw)
}

fn mailbox_secret_name(account: Id) -> String {
    format!("mail/{}", URL_SAFE_NO_PAD.encode(account.raw()))
}

fn resolve_account(views: &Views, input: &str) -> Result<Id> {
    let anchors = mail::account_anchors(&views.mail.facts);
    if let Some(id) = Id::from_hex(input.trim()) {
        if anchors.contains(&id) {
            return Ok(id);
        }
        bail!("unknown mail account {id:x}");
    }
    let lowered = input.trim().to_ascii_lowercase();
    let mut matches = BTreeSet::new();
    for anchor in anchors {
        if fmt_id(anchor).starts_with(&lowered) {
            matches.insert(anchor);
            continue;
        }
        let config = match mail::account_head(&views.mail.facts, anchor)? {
            Head::Unique(id) => mail::account_config(&views.mail.facts, id)?,
            Head::Missing | Head::Forked(_) => continue,
        };
        if mail::read_text(&views.mail.reader, config.address)?.eq_ignore_ascii_case(input.trim()) {
            matches.insert(anchor);
        }
    }
    match matches.len() {
        0 => bail!("no mail account matches {input:?}"),
        1 => Ok(matches.pop_first().unwrap()),
        count => bail!("{count} mail accounts match {input:?}"),
    }
}

fn resolve_draft<P>(facts: &P, input: &str) -> Result<Id>
where
    P: TriblePattern,
{
    let candidates: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{ ?id @ metadata::tag: &mail_schema::KIND_DRAFT_INTENT }])
    )
    .collect();
    crate::resolve_id_prefix(input, candidates)
}

fn wire_candidates<P>(facts: &P) -> BTreeSet<Id>
where
    P: TriblePattern,
{
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &mail_schema::KIND_WIRE_MESSAGE }]))
        .collect()
}

fn resolve_wire<P>(facts: &P, input: &str) -> Result<Id>
where
    P: TriblePattern,
{
    crate::resolve_id_prefix(input, wire_candidates(facts))
}

fn account_set(
    storage: &Storage,
    account_selector: Option<String>,
    address: String,
    display_name: String,
    imap_endpoint: String,
    smtp_endpoint: String,
    username: Option<String>,
    password: Option<String>,
    credential_version: Option<Id>,
    disabled: bool,
    quiet: bool,
) -> Result<AccountSetReceipt> {
    let mut views = storage.views()?;
    let (anchor, predecessors, old_credential, replacing_fork) =
        if let Some(selector) = account_selector {
            let anchor = resolve_account(&views, &selector)?;
            match mail::account_head(&views.mail.facts, anchor)? {
                Head::Unique(head) => {
                    let config = mail::account_config(&views.mail.facts, head)?;
                    (anchor, vec![head], Some(config.credential), false)
                }
                Head::Missing => bail!("account {anchor:x} has no configuration"),
                // A complete new snapshot can reconcile every observed branch,
                // but no branch may be selected as the credential donor.
                Head::Forked(heads) => (anchor, heads, None, true),
            }
        } else {
            (genid().id, Vec::new(), None, false)
        };

    if let Some(id) = credential_version {
        if !views.secrets.contains_item(id) {
            if views.secrets.contains(id) {
                bail!(
                    "Secrets credential {id:x} is a legacy raw secret; Mail requires a structured Secrets Login item"
                );
            }
            bail!("unknown Secrets credential version {id:x}");
        }
    }

    // Canonicalize every account field before a supplied password can cause
    // an immutable secret publication. The temporary credential is replaced
    // below; it does not escape this in-memory validation step.
    let username = username.unwrap_or_else(|| address.clone());
    let mut input = AccountConfigInput {
        address,
        display_name,
        imap_endpoint,
        smtp_endpoint,
        username,
        credential: credential_version.or(old_credential).unwrap_or(anchor),
        enabled: !disabled,
        quiet,
        predecessors,
    }
    .canonicalized()?;

    let credential_id = match (password, credential_version, old_credential) {
        (None, None, Some(id)) => id,
        (None, None, None) if replacing_fork => {
            bail!("--credential-version or MAIL_PASS/--password is required to reconcile a forked account")
        }
        (None, None, None) => {
            bail!("--credential-version or MAIL_PASS/--password is required for a new account")
        }
        (None, Some(id), _) => id,
        (Some(value), None, _) => {
            let id =
                storage.add_login_item(&mailbox_secret_name(anchor), &input.username, &value)?;
            storage.notices.borrow_mut().push(format!(
                "Published mailbox credential {id:x}; if Mail publication is interrupted, retry with --credential-version {id:x}"
            ));
            views = storage.views()?;
            if !views.secrets.contains_item(id) {
                bail!("published mailbox Login item {id:x} did not materialize");
            }
            id
        }
        (Some(_), Some(_), _) => {
            bail!("--password cannot be combined with --credential-version")
        }
    };
    input.credential = credential_id;
    if let [predecessor] = input.predecessors.as_slice() {
        let previous = mail::account_config(&views.mail.facts, *predecessor)?;
        let same = mail::read_text(&views.mail.reader, previous.address)? == input.address
            && mail::read_text(&views.mail.reader, previous.display_name)? == input.display_name
            && previous.pop_endpoint.is_none()
            && previous
                .imap_endpoint
                .map(|handle| mail::read_text(&views.mail.reader, handle))
                .transpose()?
                .as_deref()
                == Some(input.imap_endpoint.as_str())
            && mail::read_text(&views.mail.reader, previous.smtp_endpoint)? == input.smtp_endpoint
            && mail::read_text(&views.mail.reader, previous.username)? == input.username
            && previous.credential == input.credential
            && previous.enabled == input.enabled
            && previous.quiet == input.quiet;
        if same {
            return Ok(AccountSetReceipt {
                account: anchor,
                config: *predecessor,
                changed: false,
                credential: credential_id,
                notices: storage.notices.borrow().clone(),
            });
        }
    }

    let mut fragment = Fragment::empty();
    let (config_fragment, config_id) = mail::account_config_fragment(anchor, input)?;
    fragment += config_fragment;
    storage.publish(
        storage.scopes.mail,
        fragment,
        "mail: account full-state config",
    )?;
    Ok(AccountSetReceipt {
        account: anchor,
        config: config_id,
        changed: true,
        credential: credential_id,
        notices: storage.notices.borrow().clone(),
    })
}

fn account_list(storage: &Storage) -> Result<Vec<AccountSummary>> {
    let views = storage.views_read()?;
    let mut result = Vec::new();
    for account in mail::account_anchors(&views.mail.facts) {
        let state = match mail::account_head(&views.mail.facts, account)? {
            Head::Missing => AccountState::Missing,
            Head::Forked(ids) => AccountState::Forked(ids),
            Head::Unique(id) => {
                let config = mail::account_config(&views.mail.facts, id)?;
                AccountState::Configured {
                    config: id,
                    address: mail::read_text(&views.mail.reader, config.address)?,
                    enabled: config.enabled,
                    quiet: config.quiet,
                }
            }
        };
        result.push(AccountSummary { account, state });
    }
    Ok(result)
}

fn stage_attachments(
    views: &Views,
    attachments: Vec<DraftAttachment>,
) -> Result<(Fragment, Vec<Id>)> {
    let mut fragment = Fragment::empty();
    let mut ids = Vec::new();
    for attachment in attachments {
        match attachment {
            DraftAttachment::File(id) => {
                if !exists!(
                    pattern!(&views.files.facts, [{ id @ metadata::tag: &files_schema::KIND_FILE }])
                ) {
                    bail!("unknown Files attachment {id:x}");
                }
                // An attachment needs bytes, a name and a media type to be
                // sent; a file observed with several of any is still one.
                if !exists!(
                    (
                        content: files::ContentHandle,
                        name: files::NameHandle,
                        media: files::NameHandle
                    ),
                    pattern!(&views.files.facts, [
                        { id @
                            files_schema::file::content: ?content,
                            files_schema::file::name: ?name,
                            files_schema::file::media_type: _?media_type,
                        },
                        { _?media_type @
                            metadata::tag: &files_schema::KIND_MEDIA_TYPE,
                            metadata::name: ?media,
                        }
                    ])
                ) {
                    bail!("incomplete Files attachment {id:x}");
                }
                ids.push(id);
            }
            DraftAttachment::Resident(value) => {
                let file = files::stage(value.bytes, value.filename, &value.media_type)?;
                ids.push(file.root().expect("canonical file root"));
                fragment += file;
            }
        }
    }
    Ok((fragment, ids))
}

#[allow(clippy::too_many_arguments)]
fn create_draft(
    storage: &Storage,
    views: &Views,
    account_id: Id,
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    subject: String,
    body: String,
    attachments: Vec<DraftAttachment>,
    in_reply_to: Vec<Id>,
    references: Vec<Id>,
) -> Result<DraftReceipt> {
    let account = match mail::account_head(&views.mail.facts, account_id)? {
        Head::Unique(id) => mail::account_config(&views.mail.facts, id)?,
        Head::Missing => bail!("account {account_id:x} has no configuration"),
        Head::Forked(ids) => bail!("account {account_id:x} has forked configurations {ids:?}"),
    };
    if !account.enabled {
        bail!("account {account_id:x} is disabled");
    }
    let envelope_from = mail::read_text(&views.mail.reader, account.address)?;
    let (files_fragment, attachment_ids) = stage_attachments(views, attachments)?;
    let draft = mail::draft_publication(DraftInput {
        nonce: genid().id,
        account: account_id,
        envelope_from,
        to: to.clone(),
        cc: cc.clone(),
        bcc: bcc.clone(),
        subject,
        body,
        attachments: attachment_ids,
        in_reply_to,
        references,
        created_at: point_now()?,
    })?;
    if !files_fragment.facts().is_empty() {
        storage.publish(
            storage.scopes.files,
            files_fragment,
            "mail: draft attachments",
        )?;
    }
    storage.publish(
        storage.scopes.decisions,
        draft.decisions,
        "mail: draft send decision",
    )?;
    storage.publish(
        storage.scopes.mail,
        draft.mail,
        "mail: immutable draft intent",
    )?;
    Ok(DraftReceipt {
        draft: draft.draft,
        decision: draft.decision,
        to,
        cc,
        bcc,
    })
}

fn cmd_draft(storage: &Storage, args: DraftRequest) -> Result<DraftReceipt> {
    let views = storage.views()?;
    let account_id = resolve_account(&views, &args.account)?;
    create_draft(
        storage,
        &views,
        account_id,
        args.to,
        args.cc,
        args.bcc,
        args.subject,
        args.body,
        args.attachments,
        Vec::new(),
        Vec::new(),
    )
}

fn projection_for_wire(views: &Views, wire_id: Id) -> Result<mail::ProjectionView> {
    let ids: BTreeSet<Id> = find!(
        projection_id: Id,
        pattern!(&views.mail.facts, [
            { _?source @ observation::wire: &wire_id },
            { ?projection_id @ projection::source: _?source, projection::recipe: &mail_schema::RECIPE_RFC5322_V1 }
        ])
    )
    .collect();
    let candidates = ids
        .into_iter()
        .map(|id| mail::projection_view(&views.mail.reader, &views.mail.facts, id))
        .collect::<Result<Vec<_>>>()?;
    let Some(chosen) = candidates.first().cloned() else {
        bail!("wire message {wire_id:x} has no parser projection");
    };
    // Re-observing byte-identical mail creates another source/projection pair
    // but must not make the WireMessage unusable.  The source-local attachment
    // occurrence ids legitimately differ, so reply arbitration compares the
    // semantic fields a reply consumes and rejects only a real conflict.
    let agrees = |other: &mail::ProjectionView| {
        chosen.wire == other.wire
            && chosen.message_id == other.message_id
            && chosen.from == other.from
            && chosen.to == other.to
            && chosen.cc == other.cc
            && chosen.bcc == other.bcc
            && chosen.subject == other.subject
            && chosen.body == other.body
            && chosen.claimed_date == other.claimed_date
            && chosen.in_reply_to == other.in_reply_to
            && chosen.references == other.references
            && chosen.spam == other.spam
    };
    if candidates.iter().skip(1).all(agrees) {
        Ok(chosen)
    } else {
        bail!(
            "wire message {wire_id:x} has conflicting parser projections; choose an exact source before replying"
        )
    }
}

/// The Reply-To claims of a wire message, read from the raw bytes of every
/// observation of it. Observations without raw bytes (legacy imports) carry
/// no evidence either way; observations that disagree are a real conflict.
fn reply_to_for_wire(views: &Views, wire_id: Id) -> Result<Vec<String>> {
    let raws: BTreeSet<mail::BytesHandle> = find!(
        raw: mail::BytesHandle,
        pattern!(&views.mail.facts, [{ _?source @ observation::wire: &wire_id, observation::raw: ?raw }])
    )
    .collect();
    let mut claims: Option<Vec<String>> = None;
    for raw in raws {
        let bytes: anybytes::Bytes = views
            .mail
            .reader
            .get(raw)
            .with_context(|| format!("read raw bytes of wire message {wire_id:x}"))?;
        let these = mail::reply_to_claims(bytes.as_ref())?;
        match &claims {
            None => claims = Some(these),
            Some(chosen) if *chosen == these => {}
            Some(_) => bail!(
                "wire message {wire_id:x} has observations with different Reply-To fields; choose an exact source before replying"
            ),
        }
    }
    Ok(claims.unwrap_or_default())
}

/// Every address any configuration of the account has claimed for itself,
/// lowercased: its address and its login name.
fn own_addresses(views: &Views, account_id: Id) -> Result<BTreeSet<String>> {
    let facts = &views.mail.facts;
    find!(
        value: mail::TextHandle,
        pattern!(facts, [{ _?config @ mail_schema::account::of: &account_id, mail_schema::account::address: ?value }])
    )
    .chain(find!(
        value: mail::TextHandle,
        pattern!(facts, [{ _?config @ mail_schema::account::of: &account_id, mail_schema::account::username: ?value }])
    ))
    .map(|handle| Ok(mail::read_text(&views.mail.reader, handle)?.trim().to_ascii_lowercase()))
    .collect()
}

fn cmd_reply(storage: &Storage, args: ReplyRequest) -> Result<DraftReceipt> {
    let views = storage.views()?;
    let account_id = resolve_account(&views, &args.account)?;
    let wire_id = resolve_wire(&views.mail.facts, &args.message)?;
    let parent = projection_for_wire(&views, wire_id)?;
    // A Reply-To field names where replies go instead of From (RFC 5322
    // 3.6.2), which is how a ticket system receives answers.
    let reply_to = reply_to_for_wire(&views, wire_id)?;
    let primary = if reply_to.is_empty() {
        vec![parent
            .from
            .clone()
            .ok_or_else(|| anyhow!("parent message has no From mailbox claim"))?]
    } else {
        reply_to
    };
    let (to, cc) = if args.all {
        (
            mail::reply_mailboxes(primary.into_iter().chain(parent.to.iter().cloned()))?,
            mail::reply_mailboxes(parent.cc.iter().cloned())?,
        )
    } else {
        (mail::reply_mailboxes(primary)?, Vec::new())
    };
    // Each address once, To before Cc; with --all, never the sender itself.
    let mut seen = if args.all {
        own_addresses(&views, account_id)?
    } else {
        BTreeSet::new()
    };
    let mut keep = |mailboxes: Vec<mail::ReplyMailbox>| -> Vec<String> {
        mailboxes
            .into_iter()
            .filter(|mailbox| seen.insert(mailbox.address.to_ascii_lowercase()))
            .map(|mailbox| mailbox.rendered)
            .collect()
    };
    let to = keep(to);
    let cc = keep(cc);
    let (to, cc) = if to.is_empty() {
        (cc, Vec::new())
    } else {
        (to, cc)
    };
    if to.is_empty() {
        bail!("the reply has no recipient besides the sending account itself");
    }
    let subject = if parent.subject.to_ascii_lowercase().starts_with("re:") {
        parent.subject
    } else {
        format!("Re: {}", parent.subject)
    };
    let mut references = parent.references;
    let in_reply_to = if parent.message_id.is_some() {
        references.push(wire_id);
        vec![wire_id]
    } else {
        // A digest-only parent did not claim an RFC Message-ID. It is a valid
        // local WireMessage identity, but cannot honestly appear in a remote
        // In-Reply-To or References header.
        Vec::new()
    };
    create_draft(
        storage,
        &views,
        account_id,
        to,
        cc,
        Vec::new(),
        subject,
        args.body,
        Vec::new(),
        in_reply_to,
        references,
    )
}

struct LettreSubmit {
    transport: SmtpTransport,
}

impl mail::SmtpSubmit for LettreSubmit {
    fn submit(&mut self, envelope: &mail::SmtpEnvelope, raw: &[u8]) -> Result<mail::AcceptedReply> {
        let from: SmtpAddress = envelope.from.parse().context("parse SMTP reverse path")?;
        let recipients = envelope
            .recipients
            .iter()
            .map(|value| {
                value
                    .parse()
                    .with_context(|| format!("parse SMTP recipient {value:?}"))
            })
            .collect::<Result<Vec<SmtpAddress>>>()?;
        let envelope =
            LettreEnvelope::new(Some(from), recipients).context("construct SMTP envelope")?;
        let response = self
            .transport
            .send_raw(&envelope, raw)
            .context("SMTP submission is uncertain; the durable SendAttempt must not be retried")?;
        let code: u16 = response.code().into();
        let message = response.message().collect::<Vec<_>>().join(" ");
        Ok(mail::AcceptedReply {
            code,
            message: if message.is_empty() {
                code.to_string()
            } else {
                message
            },
        })
    }
}

fn endpoint<'a>(value: &'a str, label: &str) -> Result<(&'a str, u16)> {
    let (host, port) = value
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("{label} endpoint must be host:port"))?;
    if host.is_empty() {
        bail!("{label} endpoint has an empty host");
    }
    Ok((
        host,
        port.parse()
            .with_context(|| format!("parse {label} port"))?,
    ))
}

fn cmd_send(storage: &Storage, selector: &str) -> Result<SendReceipt> {
    cmd_send_with(
        storage,
        selector,
        mail::MAX_DRAFT_ATTACHMENT_BYTES,
        |account| {
            let (host, port) = endpoint(&account.smtp_endpoint, "SMTP")?;
            let creds = Credentials::new(account.username.clone(), account.password.clone());
            let transport = SmtpTransport::relay(host)
                .with_context(|| format!("configure SMTP relay {host}"))?
                .port(port)
                .credentials(creds)
                .build();
            Ok(LettreSubmit { transport })
        },
    )
}

/// [`cmd_send`] with its attachment budget and its SMTP connection supplied.
/// `connect` is called only once the attempt is prepared and its Files
/// evidence published, immediately before the attempt is published and
/// submitted.
fn cmd_send_with<S: mail::SmtpSubmit>(
    storage: &Storage,
    selector: &str,
    attachment_limit: u64,
    connect: impl FnOnce(&mail::OpenAccount) -> Result<S>,
) -> Result<SendReceipt> {
    let views = storage.views()?;
    let draft_id = resolve_draft(&views.mail.facts, selector)?;
    let existing = mail::attempts_for_draft(&views.mail.facts, draft_id);
    if let Some(&attempt) = existing.first() {
        if mail::acceptances_for_attempt(&views.mail.facts, attempt).is_empty() {
            bail!("draft {draft_id:x} already has uncertain attempt {attempt:x}; never retry automatically");
        }
        return Ok(SendReceipt {
            draft: draft_id,
            attempt,
            status: SendStatus::AlreadyAccepted,
        });
    }
    let record = mail::draft_value(&views.mail.facts, draft_id)?;
    let current_config = match mail::account_head(&views.mail.facts, record.account)? {
        Head::Unique(id) => mail::account_config(&views.mail.facts, id)?,
        Head::Missing => bail!("draft account {:x} has no configuration", record.account),
        Head::Forked(ids) => bail!(
            "draft account {:x} has forked configuration heads: {ids:?}",
            record.account
        ),
    };
    if !current_config.enabled {
        bail!("draft account {} is disabled", fmt_id(record.account));
    }
    // An over-budget draft is refused here: before its credential is opened,
    // before it is rendered and before Decide is consulted.
    let draft = mail::materialize_draft(
        &views.mail.reader,
        &views.mail.facts,
        &views.files.facts,
        draft_id,
        attachment_limit,
    )?;
    let opening_key = storage.storage.envelope_key()?;
    let account = mail::open_account(
        &views.mail.reader,
        &views.mail.facts,
        &views.secrets,
        record.account,
        &opening_key,
    )?;
    let envelope_from = draft.envelope_from.clone();
    let (to, cc, bcc) = (draft.to.clone(), draft.cc.clone(), draft.bcc.clone());
    let rendered = mail::render_draft(draft, &account)?;
    let (decision, heads) =
        mail::authorized_send(&views.decisions.reader, &views.decisions.facts, draft_id)?;
    let prepared = mail::prepare_send(
        &views.mail.reader,
        &views.decisions.reader,
        &views.mail.facts,
        &views.files.facts,
        &views.decisions.facts,
        SendAttemptInput {
            draft: draft_id,
            config: account.config,
            decision,
            decision_heads: heads,
            raw: rendered.raw,
            envelope_from,
            to,
            cc,
            bcc,
        },
        attachment_limit,
    )?;
    let attempt_id = prepared.attempt_id();
    // Any Files evidence needed by the post-effect outgoing projection is
    // durable before SMTP. Most drafts reuse already-published file values.
    if !prepared.outgoing_files().facts().is_empty() {
        storage.publish(
            storage.scopes.files,
            prepared.outgoing_files().clone(),
            "mail: outgoing attachment evidence",
        )?;
    }
    let mut submitter = connect(&account)?;
    let response = mail::submit_once(
        &mut submitter,
        &prepared,
        |fragment| {
            storage.publish(
                storage.scopes.mail,
                fragment.clone(),
                "mail: send attempt before SMTP",
            )
        },
        |fragment| {
            storage.publish(
                storage.scopes.mail,
                fragment.clone(),
                "mail: SMTP acceptance and outgoing evidence",
            )
        },
    )?;
    Ok(SendReceipt {
        draft: draft_id,
        attempt: attempt_id,
        status: SendStatus::Accepted(response),
    })
}

fn cmd_outbox(storage: &Storage) -> Result<Vec<DraftStatus>> {
    let views = storage.views_read()?;
    let drafts: BTreeSet<Id> = find!(
        id: Id,
        pattern!(&views.mail.facts, [{ ?id @ metadata::tag: &mail_schema::KIND_DRAFT_INTENT }])
    )
    .collect();
    let mut result = Vec::new();
    for id in drafts {
        // The outbox shows each draft's subject, so it reads the subject
        // alone and none of the draft's attachments.
        let draft = mail::draft_value(&views.mail.facts, id)?;
        let attempts = mail::attempts_for_draft(&views.mail.facts, id);
        let state = match attempts.as_slice() {
            [] => DraftDelivery::Pending,
            [attempt] if mail::acceptances_for_attempt(&views.mail.facts, *attempt).is_empty() => {
                DraftDelivery::Uncertain(*attempt)
            }
            [attempt] => DraftDelivery::Accepted(*attempt),
            _ => DraftDelivery::MultipleAttempts,
        };
        result.push(DraftStatus {
            draft: id,
            subject: mail::read_text(&views.mail.reader, draft.subject)?,
            delivery: state,
        });
    }
    Ok(result)
}

fn cmd_list(
    storage: &Storage,
    persona: &str,
    unread_only: bool,
    spam_only: bool,
) -> Result<Vec<InboxMessage>> {
    let views = storage.views_read()?;
    let persona = relation_persona(&views, persona)?;
    let mut result = Vec::new();
    for row in mail::inbox_projection(&views.mail.facts, &views.relations.facts, persona)? {
        if unread_only && !row.unread {
            continue;
        }
        let view = mail::projection_view(&views.mail.reader, &views.mail.facts, row.projection)?;
        if spam_only && !view.spam {
            continue;
        }
        result.push(InboxMessage {
            projection: view,
            unread: row.unread,
        });
    }
    Ok(result)
}

fn cmd_read(storage: &Storage, selector: &str, persona: &str) -> Result<ReadReceipt> {
    let views = storage.views_read()?;
    let wire = resolve_wire(&views.mail.facts, selector)?;
    let reader = relation_persona(&views, persona)?;
    let (fragment, id) = mail::read_observation_fragment(wire, reader);
    storage.publish(storage.scopes.mail, fragment, "mail: read observation")?;
    Ok(ReadReceipt {
        wire,
        observation: id,
        reader,
    })
}

/// Every parser projection of the wire message `selector` names.
fn wire_projections(views: &Views, selector: &str) -> Result<BTreeSet<Id>> {
    let wire = resolve_wire(&views.mail.facts, selector)?;
    let projections: BTreeSet<Id> = find!(
        id: Id,
        pattern!(&views.mail.facts, [
            { _?source @ observation::wire: &wire },
            { ?id @ projection::source: _?source, projection::recipe: &mail_schema::RECIPE_RFC5322_V1 }
        ])
    )
    .collect();
    if projections.is_empty() {
        bail!("wire message {wire:x} has no parser projection");
    }
    Ok(projections)
}

fn cmd_show(storage: &Storage, selector: &str) -> Result<Vec<mail::ProjectionView>> {
    let views = storage.views_read()?;
    wire_projections(&views, selector)?
        .into_iter()
        .map(|id| mail::projection_view(&views.mail.reader, &views.mail.facts, id))
        .collect()
}

fn cmd_attachments(storage: &Storage, selector: &str) -> Result<Vec<AttachmentListing>> {
    let views = storage.views_read()?;
    let reader = &views.files.reader;
    let mut result = Vec::new();
    for projection in wire_projections(&views, selector)? {
        for row in
            mail::projection_attachment_rows(&views.mail.facts, &views.files.facts, projection)
        {
            let state = match (row.named_file, row.file) {
                (None, _) => AttachmentState::NotResident("occurrence facts".into()),
                (Some(file), None) => {
                    AttachmentState::NotResident(format!("Files record {file:x}"))
                }
                (Some(_), Some(file)) => resident_attachment(reader, file),
            };
            result.push(AttachmentListing {
                occurrence: row.occurrence,
                ordinal: row.ordinal,
                file: row.named_file,
                state,
            });
        }
    }
    Ok(result)
}

fn resident_attachment(reader: &PileSnapshot, file: mail::OccurrenceFile) -> AttachmentState {
    let content = file.content.raw;
    let Ok(bytes) = reader.get::<anybytes::Bytes, _>(file.content) else {
        return AttachmentState::NotResident(format!("content blob {}", hex::encode(content)));
    };
    let Ok(filename) = reader.get::<anybytes::View<str>, _>(file.name) else {
        return AttachmentState::NotResident(format!("name blob {}", hex::encode(file.name.raw)));
    };
    let Ok(media_type) = reader.get::<anybytes::View<str>, _>(file.media_type) else {
        return AttachmentState::NotResident(format!(
            "media type blob {}",
            hex::encode(file.media_type.raw)
        ));
    };
    AttachmentState::Resident {
        filename: filename.to_string(),
        media_type: media_type.to_string(),
        content,
        bytes,
    }
}

#[cfg(test)]
fn fragment_is_materialized(facts: &FactArchive, fragment: &Fragment) -> bool {
    fragment
        .facts()
        .iter()
        .all(|expected| facts.iter().any(|actual| &actual == expected))
}

fn publish_source_publication_with<P>(
    publication: &mail::SourcePublication,
    scopes: Scopes,
    mut publish: P,
) -> Result<()>
where
    P: FnMut(Id, Fragment, &str) -> Result<()>,
{
    // Both fragments were constructed locally by typed APIs. Publish Files
    // before Mail so every referenced attachment blob is durable before the
    // source observation that names it. Replaying either intrinsic fragment
    // is harmless and needs no derived-id lookup against the current union.
    if !publication.files.facts().is_empty() {
        publish(
            scopes.files,
            publication.files.clone(),
            "mail: IMAP attachment evidence",
        )?;
    }

    publish(
        scopes.mail,
        publication.mail.clone(),
        "mail: IMAP source evidence and parser projection",
    )?;

    Ok(())
}

fn cmd_fetch(storage: &Storage, request: FetchRequest) -> Result<Vec<AccountFetched>> {
    cmd_fetch_with(storage, request, |account, host, port| {
        mail_imap::connect_implicit_tls(host, port, &account.username, &account.password)
            .with_context(|| format!("connect IMAP account {}", account.address))
    })
}

fn cmd_fetch_with<S, F>(
    storage: &Storage,
    request: FetchRequest,
    mut connect: F,
) -> Result<Vec<AccountFetched>>
where
    S: mail::ImapSource,
    F: FnMut(&mail::OpenAccount, &str, u16) -> Result<S>,
{
    let views = storage.views()?;
    let mut accounts = Vec::new();
    for anchor in mail::account_anchors(&views.mail.facts) {
        let config_id = match mail::account_head(&views.mail.facts, anchor)? {
            Head::Unique(id) => id,
            Head::Missing => bail!("mail account {anchor:x} has no configuration"),
            Head::Forked(ids) => {
                bail!("mail account {anchor:x} has forked configuration heads: {ids:?}")
            }
        };
        let config = mail::account_config(&views.mail.facts, config_id)?;
        if !config.enabled {
            continue;
        }
        let Some(endpoint_handle) = config.imap_endpoint else {
            let address = mail::read_text(&views.mail.reader, config.address)?;
            bail!(
                "mail account {address} ({anchor:x}) has a POP-era configuration {config_id:x} with no IMAP endpoint and cannot fetch. POP was removed so that no mailbox is ever drained; re-set the account with `mail account set --account {anchor:x} --imap-endpoint <host>:993 ...` (MCP: mail_account_set with imap_endpoint)"
            );
        };
        let opening_key = storage.storage.envelope_key()?;
        let account = mail::open_account(
            &views.mail.reader,
            &views.mail.facts,
            &views.secrets,
            anchor,
            &opening_key,
        )
        .with_context(|| format!("open IMAP account {anchor:x}"))?;
        accounts.push((account, endpoint_handle, config.username));
    }
    drop(views);

    let mut result = Vec::new();
    for (account, endpoint_handle, username_handle) in accounts {
        let endpoint_text = account
            .imap_endpoint
            .clone()
            .expect("an account with an IMAP endpoint handle opens with its text");
        let (host, port) = endpoint(&endpoint_text, "IMAP")?;
        let session = connect(&account, host, port)?;
        let mailboxes = mail::fetch_imap(
            session,
            account.anchor,
            account.config,
            &request.mailboxes,
            &request.criteria,
            |mailbox, uidvalidity| {
                // Asked once per mailbox at the point of use, so it also sees
                // what this fetch published in earlier mailboxes.
                let views = storage.views()?;
                Ok(mail::imap_held_uids(
                    &views.mail.facts,
                    account.anchor,
                    endpoint_handle,
                    username_handle,
                    mailbox,
                    uidvalidity,
                ))
            },
            |publication| {
                publish_source_publication_with(
                    publication,
                    storage.scopes,
                    |scope, fragment, description| storage.publish(scope, fragment, description),
                )
            },
        )
        .with_context(|| format!("fetch IMAP account {}", account.address))?;
        let fetched = mailboxes.iter().map(|mailbox| mailbox.fetched).sum();
        {
            let mut notices = storage.notices.borrow_mut();
            for mailbox in &mailboxes {
                for (uid, size) in &mailbox.oversized {
                    notices.push(format!(
                        "{} {:?}: UID {uid} is {size} bytes, over the {}-byte cap; left unread on the server",
                        account.address,
                        mailbox.mailbox,
                        mail::MAX_MESSAGE_BYTES
                    ));
                }
                for (uid, reason) in &mailbox.unparsed {
                    notices.push(format!(
                        "{} {:?}: UID {uid} was not recorded: {reason}",
                        account.address, mailbox.mailbox
                    ));
                }
            }
        }
        result.push(AccountFetched {
            account: account.anchor,
            config: account.config,
            address: account.address,
            fetched,
            mailboxes,
        });
    }
    Ok(result)
}

use crate::schemas::mail::{observation, projection};

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs::File;
    use std::rc::Rc;

    use crate::secrets::item::{rows as item_rows, FieldInput, FieldValue, ItemInput};
    use crate::secrets::schema::{ROLE_PASSWORD, ROLE_USERNAME};
    use crate::storage::open_secrets_collection;
    use crate::storage::{initialize_signer, publish_fragment};
    use triblespace::core::repo::StoreSnapshot;

    fn id(byte: u8) -> Id {
        Id::new([byte; 16]).unwrap()
    }

    fn scopes() -> Scopes {
        Scopes {
            mail: mail_schema::DEFAULT_SCOPE_ID,
            files: files_schema::DEFAULT_SCOPE_ID,
            decisions: decide_schema::DEFAULT_SCOPE_ID,
            relations: relations_schema::DEFAULT_SCOPE_ID,
        }
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
        account: Id,
        config: Id,
        credential: Id,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let pile = directory.path().join("mail-cli.pile");
            let key = directory.path().join("mail-cli.key");
            File::create(&pile).unwrap();
            initialize_signer(&pile, Some(&key)).unwrap();

            let account = id(70);
            let signer = load_signer(&pile, Some(&key)).unwrap();
            let mut store = open_pile_strict_as(&pile, signer.verifying_key()).unwrap();
            let collection = open_secrets_collection(&mut store, signer.verifying_key()).unwrap();
            let fields = [
                FieldInput {
                    role: ROLE_USERNAME,
                    label: None,
                    value: FieldValue::Text("me@example.test"),
                },
                FieldInput {
                    role: ROLE_PASSWORD,
                    label: None,
                    value: FieldValue::Text("mailbox password"),
                },
            ];
            let credential_id = secret_storage::add_item(
                &mut store,
                &signer,
                collection,
                &mailbox_secret_name(account),
                ItemInput {
                    fields: &fields,
                    attachments: &[],
                },
                point_now().unwrap(),
            )
            .unwrap();
            store.close().unwrap();
            let mut fragment = Fragment::empty();
            let (config_fragment, config) = mail::account_config_fragment(
                account,
                AccountConfigInput {
                    address: "me@example.test".into(),
                    display_name: "Me".into(),
                    imap_endpoint: "imap.example.test:993".into(),
                    smtp_endpoint: "smtp.example.test:465".into(),
                    username: "me@example.test".into(),
                    credential: credential_id,
                    enabled: true,
                    quiet: false,
                    predecessors: Vec::new(),
                },
            )
            .unwrap();
            fragment += config_fragment;
            publish_fragment(&pile, Some(&key), mail_schema::DEFAULT_SCOPE_ID, fragment).unwrap();

            let fixture = Self {
                _directory: directory,
                pile,
                key,
                account,
                config,
                credential: credential_id,
            };
            let storage = fixture.storage();
            storage.views().unwrap();
            storage.close().unwrap();
            fixture
        }

        fn storage(&self) -> Storage {
            Storage::open(&self.pile, Some(&self.key), scopes()).unwrap()
        }
    }

    fn raw(message_id: &str) -> Vec<u8> {
        format!(
            "From: Sender <sender@example.test>\r\nTo: me@example.test\r\nMessage-ID: <{message_id}>\r\nDate: Sat, 8 Aug 2026 00:00:01 +0000\r\nSubject: Hello\r\nContent-Type: multipart/mixed; boundary=test\r\n\r\n--test\r\nContent-Type: text/plain\r\n\r\nbody\r\n--test\r\nContent-Type: application/octet-stream; name=note.bin\r\nContent-Disposition: attachment; filename=note.bin\r\nContent-Transfer-Encoding: base64\r\n\r\nAQID\r\n--test--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn a_mail_action_commits_every_written_scope_for_a_preparing_reader() {
        let fixture = Fixture::new();
        let marker = *fucid();
        let facade = Mail::new(fixture.pile.clone(), Some(fixture.key.clone()));
        facade
            .with_operation(|storage| {
                storage.publish(
                    storage.scopes.mail,
                    entity! { metadata::tag: &marker },
                    "first",
                )?;
                storage.publish(
                    storage.scopes.files,
                    entity! { metadata::tag: &marker },
                    "attachment",
                )?;
                Ok(())
            })
            .unwrap();
        let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
        let mut pile = open_pile_strict_as(&fixture.pile, signer.verifying_key()).unwrap();
        for scope in [scopes().mail, scopes().files] {
            let source = open_configured(&mut pile, scope, signer.verifying_key()).unwrap();
            let succinct = pile.attach(source, simple_to_succinct()).unwrap();
            let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
            let facts = pollster::block_on(async {
                drop(pile.maintain_attached(succinct, &signer).await.unwrap());
                pile.maintain_attached(rank9, &signer).await
            })
            .unwrap()
            .read_facts(rank9)
            .unwrap();
            assert!(exists!(
                pattern!(&facts, [{ _?event @ metadata::tag: &marker }])
            ));
        }
        pile.close().unwrap();
    }

    #[test]
    fn failed_mail_action_preserves_and_carries_its_committed_prefix() {
        let fixture = Fixture::new();
        let marker = *fucid();
        let facade = Mail::new(fixture.pile.clone(), Some(fixture.key.clone()));
        let error = facade
            .with_operation(|storage| {
                storage.publish(
                    storage.scopes.mail,
                    entity! { metadata::tag: &marker },
                    "committed prefix",
                )?;
                Err::<(), _>(anyhow!("injected later action failure"))
            })
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("facts were committed"));
        assert!(text.contains("injected later action failure"));
        let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
        let mut pile = open_pile_strict_as(&fixture.pile, signer.verifying_key()).unwrap();
        let source = open_configured(&mut pile, scopes().mail, signer.verifying_key()).unwrap();
        let succinct = pile.attach(source, simple_to_succinct()).unwrap();
        let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
        let facts = pollster::block_on(async {
            drop(pile.maintain_attached(succinct, &signer).await.unwrap());
            pile.maintain_attached(rank9, &signer).await
        })
        .unwrap()
        .read_facts(rank9)
        .unwrap();
        assert!(exists!(
            pattern!(&facts, [{ _?event @ metadata::tag: &marker }])
        ));
        pile.close().unwrap();
    }

    #[test]
    fn a_mailbox_credential_is_born_in_the_colony_vault() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let id = storage
            .add_login_item("mail/colony", "me@example.test", "colony credential")
            .unwrap();
        storage.close().unwrap();
        let secrets = crate::secrets::Secrets::new(fixture.pile.clone(), Some(fixture.key.clone()));
        let plan = secrets.adopt_colony(false).unwrap();
        // The fixture's old credential is sealed signer-only on purpose.
        assert!(plan.adopted.iter().any(|a| a.secret == fixture.credential));
        assert!(!plan.adopted.iter().any(|a| a.secret == id));
        let opened = secrets.open_item(id).unwrap();
        assert_eq!(opened.len(), 1);
    }

    #[test]
    fn views_share_the_final_secrets_snapshot() {
        let fixture = Fixture::new();
        let storage = fixture.storage();

        // Leave one secret commit without its maintained representations. This
        // makes Secrets attachment advance the pile after the ordinary Mail
        // collections have been maintained and catches cross-watermark views.
        storage
            .add_login_item("snapshot-regression", "me@example.test", "new secret")
            .unwrap();

        let views = storage.views().unwrap();
        let secrets_snapshot = views.secrets.store_snapshot();
        for reader in [
            &views.mail.reader,
            &views.files.reader,
            &views.decisions.reader,
            &views.relations.reader,
        ] {
            assert!(reader.changes_since(secrets_snapshot).is_empty());
            assert!(secrets_snapshot.changes_since(reader).is_empty());
        }
    }

    #[test]
    fn account_config_update_reuses_exact_secret_without_opening_it() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let before = storage.views().unwrap();
        let items_before: Vec<Id> = item_rows(before.secrets.facts().unwrap())
            .into_iter()
            .map(|r| r.id)
            .collect();

        account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "me@example.test".into(),
            "Renamed".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();

        let after = storage.views().unwrap();
        let items_after: Vec<Id> = item_rows(after.secrets.facts().unwrap())
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(items_after, items_before);
        let head = match mail::account_head(&after.mail.facts, fixture.account).unwrap() {
            Head::Unique(id) => id,
            other => panic!("expected unique account head, got {other:?}"),
        };
        assert_ne!(head, fixture.config);
        assert_eq!(
            mail::account_config(&after.mail.facts, head)
                .unwrap()
                .credential,
            fixture.credential
        );
    }

    #[test]
    fn supplied_password_always_seals_a_fresh_version_before_mail() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let before = storage.views().unwrap();
        let versions_before = item_rows(before.secrets.facts().unwrap()).len();

        account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "me@example.test".into(),
            "Me".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            Some("mailbox password".into()),
            None,
            false,
            false,
        )
        .unwrap();

        let after = storage.views().unwrap();
        assert_eq!(
            item_rows(after.secrets.facts().unwrap()).len(),
            versions_before + 1
        );
        let head = match mail::account_head(&after.mail.facts, fixture.account).unwrap() {
            Head::Unique(id) => id,
            other => panic!("expected unique account head, got {other:?}"),
        };
        let credential = mail::account_config(&after.mail.facts, head)
            .unwrap()
            .credential;
        assert_ne!(credential, fixture.credential);
        assert!(after.secrets.contains_item(credential));
    }

    #[test]
    fn password_account_write_is_readable_without_reader_upkeep() {
        let fixture = Fixture::new();
        let facade = Mail::new(fixture.pile.clone(), Some(fixture.key.clone()));
        let receipt = facade
            .account_set_with_password(
                AccountOptions {
                    account: Some(format!("{:x}", fixture.account)),
                    address: "me@example.test".into(),
                    display_name: "Me".into(),
                    imap_endpoint: "imap.example.test:993".into(),
                    smtp_endpoint: "smtp.example.test:465".into(),
                    username: None,
                    credential_version: None,
                    disabled: false,
                    quiet: false,
                },
                "fresh mailbox password".into(),
            )
            .unwrap();
        assert!(receipt.changed);
        assert_ne!(receipt.credential, fixture.credential);

        // Reopen as the actual host and read only persisted attachments. Calling
        // Storage::views here would run Secrets upkeep and hide a writer omission.
        let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
        let mut pile = open_pile_strict_as(&fixture.pile, signer.verifying_key()).unwrap();
        let secrets_collection =
            crate::storage::open_secrets_collection_read(&mut pile, signer.verifying_key())
                .unwrap();
        let mail = open_configured(&mut pile, scopes().mail, signer.verifying_key()).unwrap();
        let succinct = pile.attach(mail, simple_to_succinct()).unwrap();
        let rank9 = pile.attach(mail, raw_to_rank9(succinct)).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let before = snapshot
            .records()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let secrets = secret_storage::snapshot(snapshot.clone(), secrets_collection).unwrap();
        assert!(secrets.lag().is_current());
        assert!(secrets.contains_item(receipt.credential));
        let facts = snapshot.read_facts(rank9).unwrap();
        let account =
            mail::open_account(&snapshot, &facts, &secrets, receipt.account, &signer).unwrap();
        assert_eq!(account.config, receipt.config);
        assert_eq!(account.password, "fresh mailbox password");
        assert_eq!(
            pile.snapshot()
                .unwrap()
                .records()
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            before,
            "verification must not publish missing indexes",
        );
        pile.close().unwrap();
    }

    #[test]
    fn interrupted_secrets_first_update_has_an_exact_repair_path() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let credential = storage
            .add_login_item(
                &mailbox_secret_name(fixture.account),
                "me@example.test",
                "replacement password",
            )
            .unwrap();
        let views = storage.views().unwrap();
        let versions = item_rows(views.secrets.facts().unwrap()).len();
        drop(views);

        account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "  me@example.test  ".into(),
            "  Me  ".into(),
            "  imap.example.test:993  ".into(),
            "  smtp.example.test:465  ".into(),
            None,
            None,
            Some(credential),
            false,
            false,
        )
        .unwrap();

        let after = storage.views().unwrap();
        assert_eq!(item_rows(after.secrets.facts().unwrap()).len(), versions);
        let head = match mail::account_head(&after.mail.facts, fixture.account).unwrap() {
            Head::Unique(id) => id,
            other => panic!("expected unique account head, got {other:?}"),
        };
        assert_eq!(
            mail::account_config(&after.mail.facts, head)
                .unwrap()
                .credential,
            credential
        );
        let mail_after_first_repair = after.mail.facts.iter().collect::<Vec<_>>();
        drop(after);
        account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "  me@example.test  ".into(),
            "  Me  ".into(),
            "  imap.example.test:993  ".into(),
            "  smtp.example.test:465  ".into(),
            None,
            None,
            Some(credential),
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            storage
                .views()
                .unwrap()
                .mail
                .facts
                .iter()
                .collect::<Vec<_>>(),
            mail_after_first_repair
        );
    }

    #[test]
    fn invalid_account_input_does_not_publish_the_staged_secret() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let views = storage.views().unwrap();
        let items_before: Vec<Id> = item_rows(views.secrets.facts().unwrap())
            .into_iter()
            .map(|r| r.id)
            .collect();
        drop(views);

        let error = account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "   ".into(),
            "Me".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            Some("replacement password".into()),
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("account address"));
        let after = storage.views().unwrap();
        let items_after: Vec<Id> = item_rows(after.secrets.facts().unwrap())
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(items_after, items_before);
    }

    #[test]
    fn new_account_uses_the_configured_secrets_collection() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        account_set(
            &storage,
            None,
            "other@example.test".into(),
            "Other".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            Some("new password".into()),
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            mail::account_anchors(&storage.views().unwrap().mail.facts).len(),
            2
        );
        let views = storage.views().unwrap();
        assert_eq!(
            resolve_account(&views, "me@example.test").unwrap(),
            fixture.account
        );
        assert_ne!(
            resolve_account(&views, "other@example.test").unwrap(),
            fixture.account
        );
    }

    #[test]
    fn fetch_skips_disabled_accounts_before_credential_open() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "me@example.test".into(),
            "Me".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            None,
            None,
            true,
            false,
        )
        .unwrap();

        // Disabled accounts do not participate in the all-enabled credential
        // opening preflight.
        cmd_fetch(&storage, FetchRequest::default()).unwrap();
    }

    #[test]
    fn disabled_send_refuses_before_credential_access() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        cmd_draft(
            &storage,
            DraftRequest {
                account: format!("{:x}", fixture.account),
                to: vec!["recipient@example.test".into()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Disabled account".into(),
                body: "must not send".into(),
                attachments: Vec::new(),
            },
        )
        .unwrap();
        let views = storage.views().unwrap();
        let drafts: Vec<Id> = find!(
            draft: Id,
            pattern!(&views.mail.facts, [{ ?draft @ metadata::tag: &mail_schema::KIND_DRAFT_INTENT }])
        )
        .collect();
        assert_eq!(drafts.len(), 1);
        drop(views);

        account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "me@example.test".into(),
            "Me".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            None,
            None,
            true,
            false,
        )
        .unwrap();
        let error = cmd_send(&storage, &format!("{:x}", drafts[0])).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("disabled"), "{message}");
        assert!(!message.contains("open secret"), "{message}");
    }

    /// A test transport that records what it is given and accepts it. It
    /// never opens a connection.
    struct RecordingSmtp {
        submitted: Rc<RefCell<Vec<Vec<u8>>>>,
    }

    impl mail::SmtpSubmit for RecordingSmtp {
        fn submit(
            &mut self,
            _envelope: &mail::SmtpEnvelope,
            raw: &[u8],
        ) -> Result<mail::AcceptedReply> {
            self.submitted.borrow_mut().push(raw.to_vec());
            Ok(mail::AcceptedReply {
                code: 250,
                message: "accepted by the test transport".into(),
            })
        }
    }

    fn never_connect(_: &mail::OpenAccount) -> Result<RecordingSmtp> {
        panic!("an over-budget draft must not reach the SMTP transport")
    }

    fn draft_with_attachment(storage: &Storage, fixture: &Fixture, bytes: usize) -> Id {
        cmd_draft(
            storage,
            DraftRequest {
                account: format!("{:x}", fixture.account),
                to: vec!["recipient@example.test".into()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Large attachment".into(),
                body: "attached".into(),
                attachments: vec![DraftAttachment::Resident(mail::AttachmentData {
                    filename: "payload.bin".into(),
                    media_type: "application/octet-stream".into(),
                    bytes: vec![42; bytes],
                })],
            },
        )
        .unwrap()
        .draft
    }

    fn pile_len(fixture: &Fixture) -> u64 {
        std::fs::metadata(&fixture.pile).unwrap().len()
    }

    fn assert_over_budget(error: &anyhow::Error, draft: Id, total: u64, limit: u64) {
        let refused = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<mail::DraftOverBudget>())
            .unwrap_or_else(|| panic!("not an attachment budget refusal: {error:#}"));
        assert_eq!(
            refused,
            &mail::DraftOverBudget {
                draft,
                attachments: 1,
                total,
                complete: true,
                limit,
            }
        );
    }

    #[test]
    fn an_over_budget_draft_is_refused_before_decide_rendering_and_transport() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let draft = draft_with_attachment(&storage, &fixture, 1000);
        let selector = format!("{draft:x}");

        // No send resolution exists yet, so consulting Decide would fail
        // with "has no resolution": the budget refusal comes before it.
        storage.views().unwrap();
        let before = pile_len(&fixture);
        let error = cmd_send_with(&storage, &selector, 999, never_connect).unwrap_err();
        assert_over_budget(&error, draft, 1000, 999);
        assert!(!format!("{error:#}").contains("resolution"));
        assert_eq!(pile_len(&fixture), before, "a refused send published");

        // Authorized, the draft is still refused over budget: nothing is
        // published and the transport is never created.
        let (resolution, _) = crate::decisions::resolution_fragment(
            mail::draft_decision_id(draft),
            "send",
            None,
            true,
            &[],
            &[],
            point_now().unwrap(),
        )
        .unwrap();
        storage
            .publish(storage.scopes.decisions, resolution, "test: authorize send")
            .unwrap();
        storage.views().unwrap();
        let before = pile_len(&fixture);
        let error = cmd_send_with(&storage, &selector, 999, never_connect).unwrap_err();
        assert_over_budget(&error, draft, 1000, 999);
        assert_eq!(pile_len(&fixture), before, "a refused send published");
        let views = storage.views().unwrap();
        assert!(mail::attempts_for_draft(&views.mail.facts, draft).is_empty());
        drop(views);

        // Within the budget the same draft reaches the test transport once.
        let submitted = Rc::new(RefCell::new(Vec::new()));
        let receipt = cmd_send_with(&storage, &selector, 1000, |_| {
            Ok(RecordingSmtp {
                submitted: submitted.clone(),
            })
        })
        .unwrap();
        assert!(matches!(receipt.status, SendStatus::Accepted(_)));
        assert_eq!(submitted.borrow().len(), 1);
        let views = storage.views().unwrap();
        assert_eq!(
            mail::attempts_for_draft(&views.mail.facts, draft),
            vec![receipt.attempt]
        );
    }

    #[test]
    fn the_outbox_reads_no_attachment_bytes() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        // A Files record whose blobs this pile does not hold: the outbox
        // can list a draft naming it only if it reads none of its bytes.
        let file = files::stage(vec![9; 64], "absent.bin", "application/octet-stream").unwrap();
        let file_id = file.root().unwrap();
        storage
            .publish(
                storage.scopes.files,
                Fragment::new(file.exports(), file.facts().clone()),
                "test: a file without its blobs",
            )
            .unwrap();
        let draft = cmd_draft(
            &storage,
            DraftRequest {
                account: format!("{:x}", fixture.account),
                to: vec!["recipient@example.test".into()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Absent attachment".into(),
                body: "attached".into(),
                attachments: vec![DraftAttachment::File(file_id)],
            },
        )
        .unwrap()
        .draft;

        let outbox = cmd_outbox(&storage).unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].draft, draft);
        assert_eq!(outbox[0].subject, "Absent attachment");
        assert!(matches!(outbox[0].delivery, DraftDelivery::Pending));
    }

    #[test]
    fn reply_to_digest_only_wire_omits_remote_thread_headers() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let publication = mail::imap_publication(
            fixture.account,
            fixture.config,
            "INBOX",
            1,
            1,
            b"From: Sender <sender@example.test>\r\nTo: me@example.test\r\nSubject: No remote identity\r\n\r\nbody",
        )
        .unwrap();
        let wire = publication.wire;
        publish_source_publication_with(
            &publication,
            storage.scopes,
            |scope, fragment, description| storage.publish(scope, fragment, description),
        )
        .unwrap();

        cmd_reply(
            &storage,
            ReplyRequest {
                message: format!("{wire:x}"),
                account: format!("{:x}", fixture.account),
                body: "reply without invented Message-ID".into(),
                all: false,
            },
        )
        .unwrap();

        let views = storage.views().unwrap();
        let drafts: Vec<Id> = find!(
            draft: Id,
            pattern!(&views.mail.facts, [{ ?draft @ metadata::tag: &mail_schema::KIND_DRAFT_INTENT }])
        )
        .collect();
        assert_eq!(drafts.len(), 1);
        let draft = mail::draft_value(&views.mail.facts, drafts[0]).unwrap();
        assert!(draft.in_reply_to.is_empty());
        assert!(draft.references.is_empty());
    }

    /// Observe `raw` as IMAP UID `uid` and return its wire message id.
    fn observe(storage: &Storage, fixture: &Fixture, uid: u32, raw: &[u8]) -> Id {
        let publication =
            mail::imap_publication(fixture.account, fixture.config, "INBOX", 1, uid, raw).unwrap();
        publish_source_publication_with(
            &publication,
            storage.scopes,
            |scope, fragment, description| storage.publish(scope, fragment, description),
        )
        .unwrap();
        publication.wire
    }

    fn reply(storage: &Storage, fixture: &Fixture, wire: Id, all: bool) -> Result<DraftReceipt> {
        cmd_reply(
            storage,
            ReplyRequest {
                message: format!("{wire:x}"),
                account: format!("{:x}", fixture.account),
                body: "reply".into(),
                all,
            },
        )
    }

    /// The stored draft's (To, Cc) claims, read back from the pile.
    fn draft_recipients(storage: &Storage, draft: Id) -> (Vec<String>, Vec<String>) {
        let views = storage.views().unwrap();
        let record = mail::draft_value(&views.mail.facts, draft).unwrap();
        let read = |handles: &[mail::TextHandle]| -> Vec<String> {
            let mut values: Vec<String> = handles
                .iter()
                .map(|&handle| mail::read_text(&views.mail.reader, handle).unwrap())
                .collect();
            values.sort();
            values
        };
        (read(&record.to), read(&record.cc))
    }

    fn sorted(values: &[String]) -> Vec<String> {
        let mut values = values.to_vec();
        values.sort();
        values
    }

    // A person's message to a ticket system, copying the agent's mailbox:
    // the shape of a support-ticket confirmation.
    const TICKET_COPY: &[u8] = b"Message-ID: <ticket-copy@example.test>\r\nFrom: Owner <owner@example.test>\r\nTo: reply-123@support.example.test\r\nCc: Me <ME@Example.test>, Other <other@example.test>, owner@EXAMPLE.test\r\nSubject: Missing invoices\r\n\r\nbody";

    #[test]
    fn reply_addresses_reply_to_instead_of_from() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let wire = observe(
            &storage,
            &fixture,
            1,
            b"Message-ID: <ticket@example.test>\r\nFrom: Support Agent <agent@support.example.test>\r\nReply-To: Ticket 123 <reply-123@support.example.test>\r\nTo: me@example.test\r\nSubject: Your ticket\r\n\r\nbody",
        );
        let receipt = reply(&storage, &fixture, wire, false).unwrap();
        assert_eq!(receipt.to, ["Ticket 123 <reply-123@support.example.test>"]);
        assert!(receipt.cc.is_empty() && receipt.bcc.is_empty());
        assert_eq!(
            draft_recipients(&storage, receipt.draft),
            (receipt.to.clone(), Vec::new())
        );
    }

    #[test]
    fn plain_reply_addresses_from_only() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let wire = observe(&storage, &fixture, 1, TICKET_COPY);
        let receipt = reply(&storage, &fixture, wire, false).unwrap();
        assert_eq!(receipt.to, ["Owner <owner@example.test>"]);
        assert!(receipt.cc.is_empty());
    }

    #[test]
    fn reply_all_reaches_every_recipient_but_the_sending_account() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let wire = observe(&storage, &fixture, 1, TICKET_COPY);
        let receipt = reply(&storage, &fixture, wire, true).unwrap();
        // From and To stay To; the account's own mailbox (any case) leaves
        // Cc, and an address already in To is not repeated in Cc.
        assert_eq!(
            receipt.to,
            [
                "Owner <owner@example.test>",
                "reply-123@support.example.test"
            ]
        );
        assert_eq!(receipt.cc, ["Other <other@example.test>"]);
        assert_eq!(
            draft_recipients(&storage, receipt.draft),
            (sorted(&receipt.to), sorted(&receipt.cc))
        );
        let mut printed = String::new();
        crate::mail::render::draft(
            &receipt,
            &mut crate::out::Out::new(&mut |part| {
                if let crate::out::Part::Text { text } = part {
                    printed.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
        assert!(
            printed.contains("To: Owner <owner@example.test>, reply-123@support.example.test\n")
        );
        assert!(printed.contains("Cc: Other <other@example.test>\n"));
    }

    #[test]
    fn reply_all_with_only_the_account_left_is_refused() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let wire = observe(
            &storage,
            &fixture,
            1,
            b"Message-ID: <note-to-self@example.test>\r\nFrom: me@example.test\r\nTo: Me <me@example.test>\r\nSubject: Note\r\n\r\nbody",
        );
        let error = reply(&storage, &fixture, wire, true).unwrap_err();
        assert!(format!("{error:#}").contains("no recipient besides the sending account"));
    }

    #[test]
    fn reply_refuses_observations_that_disagree_on_reply_to() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let head = "Message-ID: <same@example.test>\r\nFrom: sender@example.test\r\nTo: me@example.test\r\nSubject: Same\r\n";
        let first = observe(
            &storage,
            &fixture,
            1,
            format!("{head}Reply-To: one@example.test\r\n\r\nbody").as_bytes(),
        );
        let second = observe(
            &storage,
            &fixture,
            2,
            format!("{head}Reply-To: two@example.test\r\n\r\nbody").as_bytes(),
        );
        assert_eq!(first, second);
        let error = reply(&storage, &fixture, first, false).unwrap_err();
        assert!(format!("{error:#}").contains("different Reply-To fields"));
        // Byte-identical re-observation is not a conflict.
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let raw = format!("{head}Reply-To: one@example.test\r\n\r\nbody");
        let wire = observe(&storage, &fixture, 1, raw.as_bytes());
        observe(&storage, &fixture, 2, raw.as_bytes());
        assert_eq!(
            reply(&storage, &fixture, wire, false).unwrap().to,
            ["one@example.test"]
        );
    }

    /// A scripted read-only IMAP server: mailboxes of (UIDVALIDITY, messages).
    /// It records every call so tests can see exactly what a fetch asked for.
    struct FakeImap {
        events: Rc<RefCell<Vec<String>>>,
        mailboxes: Vec<(String, u32, Vec<(u32, Vec<u8>)>)>,
        examined: Option<usize>,
    }

    impl mail::ImapSource for FakeImap {
        fn mailboxes(&mut self) -> Result<Vec<String>> {
            self.events.borrow_mut().push("list".into());
            Ok(self
                .mailboxes
                .iter()
                .map(|(name, ..)| name.clone())
                .collect())
        }

        fn examine(&mut self, mailbox: &str) -> Result<u32> {
            self.events.borrow_mut().push(format!("examine:{mailbox}"));
            let index = self
                .mailboxes
                .iter()
                .position(|(name, ..)| name == mailbox)
                .ok_or_else(|| anyhow!("scripted NO for {mailbox}"))?;
            self.examined = Some(index);
            Ok(self.mailboxes[index].1)
        }

        fn search(&mut self, _criteria: &mail::SearchCriteria) -> Result<Vec<u32>> {
            let index = self.examined.expect("search after examine");
            Ok(self.mailboxes[index]
                .2
                .iter()
                .map(|(uid, _)| *uid)
                .collect())
        }

        fn sizes(&mut self, uids: &[u32]) -> Result<Vec<(u32, u64)>> {
            self.events.borrow_mut().push(format!("sizes:{uids:?}"));
            let index = self.examined.expect("sizes after examine");
            Ok(self.mailboxes[index]
                .2
                .iter()
                .filter(|(uid, _)| uids.contains(uid))
                .map(|(uid, raw)| (*uid, raw.len() as u64))
                .collect())
        }

        fn fetch(&mut self, uid: u32) -> Result<Option<Vec<u8>>> {
            self.events.borrow_mut().push(format!("fetch:{uid}"));
            let index = self.examined.expect("fetch after examine");
            Ok(self.mailboxes[index]
                .2
                .iter()
                .find(|(candidate, _)| *candidate == uid)
                .map(|(_, raw)| raw.clone()))
        }

        fn logout(self) -> Result<()> {
            self.events.borrow_mut().push("logout".into());
            Ok(())
        }
    }

    /// One fetch through the real pile-backed `held` query and publisher,
    /// exactly as `cmd_fetch` composes them, minus the socket.
    fn fetch_through(
        storage: &Storage,
        fixture: &Fixture,
        mailboxes: Vec<(&str, u32, Vec<(u32, Vec<u8>)>)>,
        selection: mail::MailboxSelection,
    ) -> (Vec<mail::MailboxFetched>, Vec<String>) {
        let events = Rc::new(RefCell::new(Vec::new()));
        let source = FakeImap {
            events: events.clone(),
            mailboxes: mailboxes
                .into_iter()
                .map(|(name, validity, messages)| (name.to_owned(), validity, messages))
                .collect(),
            examined: None,
        };
        let views = storage.views().unwrap();
        let config = mail::account_config(&views.mail.facts, fixture.config).unwrap();
        drop(views);
        let reports = mail::fetch_imap(
            source,
            fixture.account,
            fixture.config,
            &selection,
            &mail::SearchCriteria::default(),
            |mailbox, uidvalidity| {
                let views = storage.views()?;
                Ok(mail::imap_held_uids(
                    &views.mail.facts,
                    fixture.account,
                    config.imap_endpoint.unwrap(),
                    config.username,
                    mailbox,
                    uidvalidity,
                ))
            },
            |publication| {
                publish_source_publication_with(
                    publication,
                    storage.scopes,
                    |scope, fragment, description| storage.publish(scope, fragment, description),
                )
            },
        )
        .unwrap();
        let events = events.borrow().clone();
        (reports, events)
    }

    #[test]
    fn a_second_fetch_finds_everything_held_and_fetches_nothing() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let inbox = || {
            vec![(
                "INBOX",
                11,
                vec![(1, raw("one@example.test")), (2, raw("two@example.test"))],
            )]
        };
        let (reports, events) = fetch_through(&storage, &fixture, inbox(), Default::default());
        assert_eq!(reports[0].fetched, 2);
        assert_eq!(
            events,
            [
                "examine:INBOX",
                "sizes:[1, 2]",
                "fetch:1",
                "fetch:2",
                "logout"
            ]
        );
        let expected = mail::imap_publication(
            fixture.account,
            fixture.config,
            "INBOX",
            11,
            2,
            &raw("two@example.test"),
        )
        .unwrap();
        let views = storage.views().unwrap();
        assert!(fragment_is_materialized(&views.mail.facts, &expected.mail));
        assert!(fragment_is_materialized(
            &views.files.facts,
            &expected.files
        ));
        drop(views);

        let (reports, events) = fetch_through(&storage, &fixture, inbox(), Default::default());
        assert_eq!(
            (reports[0].matched, reports[0].held, reports[0].fetched),
            (2, 2, 0)
        );
        assert_eq!(events, ["examine:INBOX", "logout"]);

        // A new message arriving is the only thing the next fetch asks for.
        let mut grown = inbox();
        grown[0].2.push((3, raw("three@example.test")));
        let (reports, events) = fetch_through(&storage, &fixture, grown, Default::default());
        assert_eq!((reports[0].held, reports[0].fetched), (2, 1));
        assert_eq!(events, ["examine:INBOX", "sizes:[3]", "fetch:3", "logout"]);
    }

    #[test]
    fn a_changed_uidvalidity_refetches_into_a_new_namespace_and_keeps_the_old() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let message = raw("renumbered@example.test");
        let before =
            mail::imap_publication(fixture.account, fixture.config, "INBOX", 5, 9, &message)
                .unwrap();
        fetch_through(
            &storage,
            &fixture,
            vec![("INBOX", 5, vec![(9, message.clone())])],
            Default::default(),
        );

        let (reports, events) = fetch_through(
            &storage,
            &fixture,
            vec![("INBOX", 6, vec![(1, message.clone())])],
            Default::default(),
        );
        assert_eq!((reports[0].uidvalidity, reports[0].fetched), (6, 1));
        assert_eq!(events, ["examine:INBOX", "sizes:[1]", "fetch:1", "logout"]);
        let after =
            mail::imap_publication(fixture.account, fixture.config, "INBOX", 6, 1, &message)
                .unwrap();
        assert_eq!(after.wire, before.wire);
        let views = storage.views().unwrap();
        assert!(fragment_is_materialized(&views.mail.facts, &before.mail));
        assert!(fragment_is_materialized(&views.mail.facts, &after.mail));
        // One wire value, two observations of it: the inbox shows it once
        // per observation source, both resolving to the same message.
        let wires: BTreeSet<Id> = find!(
            wire: Id,
            pattern!(&views.mail.facts, [{ _?source @
                metadata::tag: &mail_schema::KIND_IMAP_OBSERVATION,
                observation::wire: ?wire,
            }])
        )
        .collect();
        assert_eq!(wires, BTreeSet::from([before.wire]));
    }

    #[test]
    fn all_mailboxes_are_listed_and_each_keeps_its_own_namespace() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mailboxes = || {
            vec![
                ("INBOX", 1, vec![(1, raw("inbox@example.test"))]),
                ("Archive", 1, vec![(1, raw("archive@example.test"))]),
            ]
        };
        let (reports, events) =
            fetch_through(&storage, &fixture, mailboxes(), mail::MailboxSelection::All);
        assert_eq!(reports.iter().map(|r| r.fetched).sum::<usize>(), 2);
        assert_eq!(
            events,
            [
                "list",
                "examine:INBOX",
                "sizes:[1]",
                "fetch:1",
                "examine:Archive",
                "sizes:[1]",
                "fetch:1",
                "logout"
            ]
        );
        let (reports, _) = fetch_through(
            &storage,
            &fixture,
            mailboxes(),
            mail::MailboxSelection::Named(vec!["Archive".into()]),
        );
        assert_eq!(
            (reports.len(), reports[0].held, reports[0].fetched),
            (1, 1, 0)
        );
    }

    #[test]
    fn a_failed_mail_publication_is_retried_by_the_next_fetch() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let message = raw("retry@example.test");
        let source = FakeImap {
            events: Rc::new(RefCell::new(Vec::new())),
            mailboxes: vec![("INBOX".into(), 3, vec![(4, message.clone())])],
            examined: None,
        };
        let error = mail::fetch_imap(
            source,
            fixture.account,
            fixture.config,
            &Default::default(),
            &mail::SearchCriteria::default(),
            |_, _| Ok(BTreeSet::new()),
            |publication| {
                publish_source_publication_with(
                    publication,
                    storage.scopes,
                    |scope, fragment, description| {
                        if scope == storage.scopes.mail {
                            bail!("scripted mail publication failure");
                        }
                        storage.publish(scope, fragment, description)
                    },
                )
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("scripted mail publication failure"));

        let (reports, _) = fetch_through(
            &storage,
            &fixture,
            vec![("INBOX", 3, vec![(4, message)])],
            Default::default(),
        );
        assert_eq!((reports[0].held, reports[0].fetched), (0, 1));
    }

    #[test]
    fn a_pop_era_account_refuses_to_fetch_with_a_repair_hint() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let views = storage.views().unwrap();
        let current = mail::account_config(&views.mail.facts, fixture.config).unwrap();
        drop(views);
        // A legacy successor: the same snapshot with POP in place of IMAP.
        let mut fragment = Fragment::empty();
        let legacy = entity! {
            metadata::tag: &mail_schema::KIND_ACCOUNT_CONFIG,
            mail_schema::account::of: &fixture.account,
            mail_schema::account::address: current.address,
            mail_schema::account::display_name: current.display_name,
            mail_schema::account::pop_endpoint: fragment.put("pop.example.test:995".to_owned()),
            mail_schema::account::smtp_endpoint: current.smtp_endpoint,
            mail_schema::account::username: current.username,
            mail_schema::account::credential: &current.credential,
            mail_schema::account::enabled: true,
            metadata::supersedes: &fixture.config,
        };
        fragment += legacy;
        storage
            .publish(storage.scopes.mail, fragment, "legacy config")
            .unwrap();
        let error = cmd_fetch(&storage, FetchRequest::default()).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("POP-era configuration"), "{message}");
        assert!(message.contains("--imap-endpoint"), "{message}");
    }

    /// A Mail foundation is stranded on another host: the accounts, outbox
    /// and searches read what is here and name it, while a draft, which
    /// selects the account's current configuration, refuses the incomplete
    /// read: a newer, disabled configuration may be the one away.
    #[test]
    fn reads_go_on_while_a_mail_foundation_is_away() {
        use crate::storage::residual_fixture::{refuses_incomplete, strand_in, unrelated_fragment};
        let fixture = Fixture::new();
        let storage =
            crate::storage::Storage::shared(fixture.pile.clone(), Some(fixture.key.clone()));
        let away = strand_in(
            &storage,
            mail_schema::DEFAULT_SCOPE_ID,
            unrelated_fragment(),
        );
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));
        let facade = Mail::with_storage(storage.clone());

        let accounts = facade.account_list().unwrap();
        assert_eq!(accounts.len(), 1);
        assert!(named(&accounts.notes), "{:?}", accounts.notes);
        assert!(named(&facade.outbox().unwrap().notes));
        assert!(named(&facade.search("Hello", false).unwrap().notes));
        assert!(named(&facade.search("Hello", true).unwrap().notes));
        let error = facade.show(&format!("{:x}", id(71))).err().unwrap();
        assert!(format!("{error:#}").contains(&away), "{error:#}");

        let error = facade
            .draft(DraftRequest {
                account: format!("{:x}", fixture.account),
                to: vec!["recipient@example.test".into()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "while away".into(),
                body: "must not be drafted".into(),
                attachments: Vec::new(),
            })
            .err()
            .unwrap();
        assert!(refuses_incomplete(&error, &away), "{error:#}");
        storage.close().unwrap();
    }

    /// A plain synthetic message with one text part.
    fn plain(message_id: &str, subject: &str, body: &str) -> Vec<u8> {
        format!(
            "From: Sender <sender@example.test>\r\nTo: me@example.test\r\nMessage-ID: <{message_id}>\r\nDate: Sat, 8 Aug 2026 00:00:01 +0000\r\nSubject: {subject}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
        )
        .into_bytes()
    }

    fn messages(hits: &[mail::index::SearchHit]) -> Vec<String> {
        hits.iter().map(|hit| hit.message.clone()).collect()
    }

    /// Ranked search finds a mail by its words in any order and case, which
    /// no substring of the query matches, and ranks a subject match (weight
    /// 1.0) above a body-only one (0.5). A mail fetched after the index was
    /// built is found without building it again: the write keeps it current.
    #[test]
    fn search_ranks_mail_by_words_not_substrings() {
        let fixture = Fixture::new();
        let facade = Mail::new(fixture.pile.clone(), Some(fixture.key.clone()));
        let in_subject = facade
            .observe_synthetic(
                1,
                &plain(
                    "a@example.test",
                    "Invoice for March",
                    "Please find it attached.",
                ),
            )
            .unwrap();
        let in_body = facade
            .observe_synthetic(
                2,
                &plain(
                    "b@example.test",
                    "Notes",
                    "The March invoice was paid in full.",
                ),
            )
            .unwrap();
        facade
            .observe_synthetic(
                3,
                &plain("c@example.test", "Weekly report", "Nothing new this week."),
            )
            .unwrap();
        assert_eq!(facade.index().unwrap(), [3, 3, 3, 3]);

        let found = facade.search("march invoice", false).unwrap();
        assert_eq!(
            messages(&found.value),
            [format!("{in_subject:x}"), format!("{in_body:x}")]
        );
        assert!(found.value[0].score > found.value[1].score);
        assert_eq!(found.value[0].subject, "Invoice for March");
        assert!(found.notes.is_empty(), "{:?}", found.notes);

        let later = facade
            .observe_synthetic(
                4,
                &plain("d@example.test", "Second invoice", "Also for march."),
            )
            .unwrap();
        let found = facade.search("march invoice", false).unwrap();
        assert!(
            messages(&found.value).contains(&format!("{later:x}")),
            "{:?}",
            found.value
        );
        assert!(found.notes.is_empty(), "{:?}", found.notes);
        facade.storage.close().unwrap();
    }

    /// A text blob shared by one mail's subject and another mail's body is
    /// one document in each cover, so each cover's hit joins only through
    /// its own attribute: the subject mail gets the subject weight, the body
    /// mail the body weight, never both.
    #[test]
    fn a_shared_text_is_weighted_by_the_attribute_that_holds_it() {
        let fixture = Fixture::new();
        let facade = Mail::new(fixture.pile.clone(), Some(fixture.key.clone()));
        let as_subject = facade
            .observe_synthetic(
                1,
                &plain("a@example.test", "Quarterly figures", "See below."),
            )
            .unwrap();
        // Written by hand without plain()'s trailing CRLF, so the parsed
        // body can be byte-identical to the other mail's subject.
        let as_body = facade
            .observe_synthetic(
                2,
                b"From: Sender <sender@example.test>\r\nTo: me@example.test\r\nMessage-ID: <b@example.test>\r\nDate: Sat, 8 Aug 2026 00:00:01 +0000\r\nSubject: Notes\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nQuarterly figures",
            )
            .unwrap();
        facade.index().unwrap();

        let found = facade.search("quarterly", false).unwrap();
        assert_eq!(
            messages(&found.value),
            [format!("{as_subject:x}"), format!("{as_body:x}")],
            "{:?}",
            found.value
        );
        assert!(
            found.value[0].score > found.value[1].score,
            "the subject mail must outrank the body mail: {:?}",
            found.value
        );
        facade.storage.close().unwrap();
    }

    /// Literal search keeps the exact semantics word tokens lose: a fragment
    /// inside a compound word or an invoice number, case-insensitively, and
    /// nothing that does not contain it. Ranked word search finds neither.
    #[test]
    fn literal_search_finds_a_fragment_inside_a_compound_word() {
        let fixture = Fixture::new();
        let facade = Mail::new(fixture.pile.clone(), Some(fixture.key.clone()));
        let credit = facade
            .observe_synthetic(
                1,
                &plain(
                    "credit@example.test",
                    "Ihre Gutschriftsanzeige",
                    "Auftrag KN8291734 wurde verbucht.",
                ),
            )
            .unwrap();
        let printing = facade
            .observe_synthetic(
                2,
                &plain("print@example.test", "Druckauftrag", "Fertig zur Abholung."),
            )
            .unwrap();
        facade
            .observe_synthetic(
                3,
                &plain("other@example.test", "Gut gemacht", "Schrift und Bild."),
            )
            .unwrap();
        facade.index().unwrap();

        let literal = |query: &str| messages(&facade.search(query, true).unwrap().value);
        assert_eq!(literal("gutschrift"), [format!("{credit:x}")]);
        assert_eq!(literal("kn829"), [format!("{credit:x}")]);
        assert_eq!(literal("DRUCK"), [format!("{printing:x}")]);
        // Shorter than one trigram: confirmed against every projected text.
        assert_eq!(literal("kn"), [format!("{credit:x}")]);
        assert!(literal("gutschriften").is_empty());
        assert!(facade.search("gutschrift", true).unwrap().value[0]
            .score
            .is_none());

        assert!(facade.search("gutschrift", false).unwrap().value.is_empty());
        assert!(facade.search("kn829", false).unwrap().value.is_empty());
        facade.storage.close().unwrap();
    }

    #[test]
    fn structured_login_binds_in_mail_account_set_and_fetches_over_imap_test_server() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};

        use crate::secrets::item::{FieldInput, FieldValue, ItemInput};
        use crate::secrets::schema::{ROLE_CUSTOM, ROLE_PASSWORD, ROLE_USERNAME};

        let fixture = Fixture::new();
        let storage = fixture.storage();

        // Disable the fixture's default legacy account so cmd_fetch_with exercises
        // only the newly bound structured-Login account against the local IMAP server.
        account_set(
            &storage,
            Some(format!("{:x}", fixture.account)),
            "me@example.test".into(),
            "Legacy Disabled".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            None,
            None,
            true,
            false,
        )
        .unwrap();

        // Save a structured Login item via the exact same Secrets::add_item path as
        // `secrets_enter_local(kind="login")`, including extra custom fields.
        let secrets = crate::secrets::Secrets::new(fixture.pile.clone(), Some(fixture.key.clone()));
        let login_version = secrets
            .add_item(
                "Alice - Mail-Login",
                ItemInput {
                    fields: &[
                        FieldInput {
                            role: ROLE_USERNAME,
                            label: None,
                            value: FieldValue::Text("login-user@example.test"),
                        },
                        FieldInput {
                            role: ROLE_PASSWORD,
                            label: None,
                            value: FieldValue::Text("structured-secret-pass"),
                        },
                        FieldInput {
                            role: ROLE_CUSTOM,
                            label: Some("server"),
                            value: FieldValue::Text("127.0.0.1"),
                        },
                        FieldInput {
                            role: ROLE_CUSTOM,
                            label: Some("port"),
                            value: FieldValue::Text("993"),
                        },
                    ],
                    attachments: &[],
                },
            )
            .unwrap();

        // Confirm the structured version is absent from legacy raw `contains` and
        // present in `contains_item`.
        let views = storage.views().unwrap();
        assert!(!views.secrets.contains(login_version));
        assert!(views.secrets.contains_item(login_version));
        drop(views);

        // Start a real loopback IMAP test server that records the LOGIN wire line
        // and serves one RFC 5322 message read-only via EXAMINE / UID SEARCH / UID FETCH.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let raw_message = concat!(
            "From: \"Sender\" <sender@example.test>\r\n",
            "To: \"Alice\" <alice@example.test>\r\n",
            "Subject: Structured Login IMAP Fetch\r\n",
            "Date: Thu, 10 Dec 2026 20:30:00 +0000\r\n",
            "Message-ID: <structured-login-1@example.test>\r\n",
            "\r\n",
            "Fetched over real IMAP using structured Login roles.\r\n",
        )
        .as_bytes()
        .to_vec();
        let seen_login = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_login_server = seen_login.clone();
        let raw_for_server = raw_message.clone();

        let server = std::thread::spawn(move || {
            for _conn in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                writer.write_all(b"* OK Test IMAP4rev1 ready\r\n").unwrap();
                writer.flush().unwrap();

                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A0");
                    let rest = parts.next().unwrap_or("");
                    if rest.starts_with("LOGIN ") {
                        seen_login_server.lock().unwrap().push(rest.to_owned());
                        writer
                            .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                            .unwrap();
                    } else if rest.starts_with("LIST ") {
                        writer
                            .write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n")
                            .unwrap();
                        writer
                            .write_all(format!("{tag} OK LIST completed\r\n").as_bytes())
                            .unwrap();
                    } else if rest.starts_with("EXAMINE ") {
                        writer
                            .write_all(b"* 1 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n")
                            .unwrap();
                        writer
                            .write_all(
                                format!("{tag} OK [READ-ONLY] EXAMINE completed\r\n").as_bytes(),
                            )
                            .unwrap();
                    } else if rest.starts_with("UID SEARCH ") {
                        writer.write_all(b"* SEARCH 101\r\n").unwrap();
                        writer
                            .write_all(format!("{tag} OK UID SEARCH completed\r\n").as_bytes())
                            .unwrap();
                    } else if rest.starts_with("UID FETCH ") && rest.contains("RFC822.SIZE") {
                        writer
                            .write_all(
                                format!(
                                    "* 1 FETCH (UID 101 RFC822.SIZE {})\r\n{tag} OK UID FETCH completed\r\n",
                                    raw_for_server.len()
                                )
                                .as_bytes(),
                            )
                            .unwrap();
                    } else if rest.starts_with("UID FETCH ") && rest.contains("BODY.PEEK[]") {
                        writer
                            .write_all(
                                format!(
                                    "* 1 FETCH (UID 101 BODY[] {{{}}}\r\n",
                                    raw_for_server.len()
                                )
                                .as_bytes(),
                            )
                            .unwrap();
                        writer.write_all(&raw_for_server).unwrap();
                        writer
                            .write_all(format!(")\r\n{tag} OK UID FETCH completed\r\n").as_bytes())
                            .unwrap();
                    } else if rest.starts_with("LOGOUT") {
                        writer
                            .write_all(
                                format!("* BYE done\r\n{tag} OK LOGOUT completed\r\n").as_bytes(),
                            )
                            .unwrap();
                        writer.flush().unwrap();
                        break;
                    } else {
                        writer
                            .write_all(
                                format!("{tag} BAD unexpected command {rest}\r\n").as_bytes(),
                            )
                            .unwrap();
                    }
                    writer.flush().unwrap();
                    line.clear();
                }
            }
        });

        // Bind the exact structured Login version in the same workspace via account_set.
        let receipt = account_set(
            &storage,
            None,
            "alice@example.test".into(),
            "Alice".into(),
            format!("127.0.0.1:{port}"),
            "smtp.example.test:465".into(),
            None,
            None,
            Some(login_version),
            false,
            false,
        )
        .unwrap();
        assert_eq!(receipt.credential, login_version);

        // First fetch: connects to the test IMAP server using the Login item's typed
        // ROLE_USERNAME and ROLE_PASSWORD, fetches UID 101, and stores it in Mail.
        let connect_plain = |account: &mail::OpenAccount, host: &str, port: u16| {
            let stream = TcpStream::connect((host, port))?;
            let mut session = mail_imap::ImapSession::new(stream)?;
            session.login(&account.username, &account.password)?;
            Ok(session)
        };
        let first = cmd_fetch_with(&storage, FetchRequest::default(), connect_plain).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].fetched, 1);

        // Second fetch: same structured Login account sees UID 101 already held.
        let second = cmd_fetch_with(&storage, FetchRequest::default(), connect_plain).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].fetched, 0);

        server.join().unwrap();

        let logins = seen_login.lock().unwrap();
        assert_eq!(logins.len(), 2);
        for cmd in logins.iter() {
            assert!(
                cmd.contains("login-user@example.test") && cmd.contains("structured-secret-pass"),
                "expected structured Login username & password in IMAP LOGIN command, got: {cmd}"
            );
        }

        // Verify the fetched message materialized cleanly in Mail.
        let views = storage.views().unwrap();
        let subjects: Vec<String> = find!(
            id: Id,
            pattern!(&views.mail.facts, [{ ?id @ metadata::tag: &mail_schema::KIND_PARSED_PROJECTION }])
        )
        .map(|projection| {
            mail::projection_view(&views.mail.reader, &views.mail.facts, projection)
                .unwrap()
                .subject
        })
        .collect();
        assert!(
            subjects
                .iter()
                .any(|subject| subject == "Structured Login IMAP Fetch"),
            "expected fetched message in Mail projections: {subjects:?}"
        );

        // Legacy raw secret is rejected clearly (no raw-secret dual path).
        let raw_secret = secrets.add("legacy/raw", b"legacy-pass").unwrap();
        let raw_err = account_set(
            &storage,
            None,
            "legacy@example.test".into(),
            "Legacy".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            None,
            Some(raw_secret),
            false,
            false,
        )
        .unwrap_err();
        assert!(
            format!("{raw_err:#}").contains("legacy raw secret"),
            "{raw_err:#}"
        );

        // Unknown credential version is still rejected loudly.
        let bogus = Id::from_hex("ffffffffffffffffffffffffffffffff").unwrap();
        let err = account_set(
            &storage,
            None,
            "bogus@example.test".into(),
            "Bogus".into(),
            "imap.example.test:993".into(),
            "smtp.example.test:465".into(),
            None,
            None,
            Some(bogus),
            false,
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown Secrets credential version"),
            "{err:#}"
        );
    }

    #[test]
    fn typed_mail_binds_drafts_opens_delivered_login_and_refuses_plaintext_secrets() -> Result<()> {
        use crate::secrets::item::{FieldInput, FieldValue, ItemInput};
        use crate::secrets::schema::{ROLE_PASSWORD, ROLE_USERNAME};
        use crate::secrets::Secrets;
        use crate::storage::{initialize_signer, Author};
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mail.pile");
        std::fs::File::create(&path)?;
        let owner_key = dir.path().join("owner.key");
        let owner = initialize_signer(&path, Some(&owner_key))?;
        let vault_storage =
            crate::storage::Storage::shared_local(path.clone(), Some(owner_key.clone()));
        let login_version = Secrets::with_storage(vault_storage.clone()).add_item(
            "mail/scratch",
            ItemInput {
                fields: &[
                    FieldInput {
                        role: ROLE_USERNAME,
                        label: None,
                        value: FieldValue::Text("alice@example.test"),
                    },
                    FieldInput {
                        role: ROLE_PASSWORD,
                        label: None,
                        value: FieldValue::Text("scratch-mail-pass"),
                    },
                ],
                attachments: &[],
            },
        )?;
        let vault_root = vault_storage.with_store(|pile, _, runtime| {
            Ok(vault_storage
                .open_secrets_collection(pile, owner.verifying_key(), runtime, false)?
                .source()
                .handle())
        })?;
        vault_storage.close()?;

        let key = dir.path().join("self.key");
        let other = dir.path().join("other.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        signing_key_file::init_typed(&other, SCHEME_ML_DSA_44)?;

        let bootstrap = crate::storage::Storage::shared_local(path.clone(), Some(key.clone()));
        let (mail_root, files_root, decisions_root, relations_root) =
            bootstrap.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let mail = bootstrap
                    .open_collection_write_as(
                        writer.store(),
                        mail_schema::DEFAULT_SCOPE_ID,
                        &node,
                        runtime,
                    )?
                    .handle();
                let files = bootstrap
                    .open_collection_write_as(
                        writer.store(),
                        files_schema::DEFAULT_SCOPE_ID,
                        &node,
                        runtime,
                    )?
                    .handle();
                let decisions = bootstrap
                    .open_collection_write_as(
                        writer.store(),
                        decide_schema::DEFAULT_SCOPE_ID,
                        &node,
                        runtime,
                    )?
                    .handle();
                let relations = bootstrap
                    .open_collection_write_as(
                        writer.store(),
                        relations_schema::DEFAULT_SCOPE_ID,
                        &node,
                        runtime,
                    )?
                    .handle();
                Ok((mail, files, decisions, relations))
            })?;
        let routes = [
            (mail_schema::DEFAULT_SCOPE_ID, mail_root),
            (files_schema::DEFAULT_SCOPE_ID, files_root),
            (decide_schema::DEFAULT_SCOPE_ID, decisions_root),
            (relations_schema::DEFAULT_SCOPE_ID, relations_root),
            (crate::secrets::DEFAULT_SCOPE_ID, vault_root),
        ];
        let selected = bootstrap.with_collections(routes.into());
        let mail = Mail::with_storage(selected.clone());

        let account_opts =
            |account: Option<String>, cred: Option<Id>, quiet: bool| AccountOptions {
                account,
                address: "alice@example.test".into(),
                display_name: "Alice".into(),
                imap_endpoint: "imap.example.test:993".into(),
                smtp_endpoint: "smtp.example.test:465".into(),
                username: Some("alice@example.test".into()),
                credential_version: cred,
                disabled: false,
                quiet,
            };

        // Typed-only (no retained delivery key): bind existing Login version, draft, list, outbox.
        let receipt = mail.account_set(account_opts(None, Some(login_version), false))?;
        let draft = mail.draft(DraftRequest {
            account: format!("{:x}", receipt.account),
            to: vec!["bob@example.test".into()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Typed mail draft".into(),
            body: "Drafted under ML-DSA-44".into(),
            attachments: Vec::new(),
        })?;
        let accounts = mail.account_list()?;
        assert!(accounts.notes.is_empty(), "{:?}", accounts.notes);
        assert_eq!(accounts.value.len(), 1);
        let outbox = mail.outbox()?;
        assert!(outbox.notes.is_empty(), "{:?}", outbox.notes);
        assert_eq!(outbox.value.len(), 1);
        assert_eq!(outbox.value[0].draft, draft.draft);

        // Fresh plaintext password creation must refuse on a typed node targeting a legacy
        // Secrets collection (no legacy fallback; refuses on WRITE admission / missing key).
        let pw_err = mail
            .account_set_with_password(
                account_opts(Some(format!("{:x}", receipt.account)), None, false),
                "fresh-plaintext-pass".into(),
            )
            .unwrap_err();
        assert!(
            format!("{pw_err:#}").contains("does not admit")
                || format!("{pw_err:#}").contains("delivery key"),
            "{pw_err:#}"
        );

        // Without the retained delivery key, opening the delivered credential fails cleanly.
        let open_err = mail
            .with_operation(|storage| {
                let views = storage.views()?;
                let opening_key = storage.storage.envelope_key()?;
                mail::open_account(
                    &views.mail.reader,
                    &views.mail.facts,
                    &views.secrets,
                    receipt.account,
                    &opening_key,
                )
            })
            .unwrap_err();
        assert!(
            format!("{open_err:#}").contains("delivery key"),
            "{open_err:#}"
        );

        // Retain the delivery key beside self.key and reopen (simulating process restart):
        // opening the delivered Login item now succeeds, plaintext Secrets publication STILL
        // refuses, and new Mail commits stay ML-DSA-44-signed.
        selected.close()?;
        std::fs::rename(
            owner_key,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        let switched = crate::storage::Storage::shared_local(path.clone(), Some(key.clone()))
            .with_collections(routes.into());
        let mail = Mail::with_storage(switched.clone());
        let opened = mail.with_operation(|storage| {
            let views = storage.views()?;
            let opening_key = storage.storage.envelope_key()?;
            mail::open_account(
                &views.mail.reader,
                &views.mail.facts,
                &views.secrets,
                receipt.account,
                &opening_key,
            )
        })?;
        assert_eq!(opened.username, "alice@example.test");
        assert_eq!(opened.password.as_str(), "scratch-mail-pass");

        let switched_pw_err = mail
            .account_set_with_password(
                account_opts(Some(format!("{:x}", receipt.account)), None, false),
                "still-refused".into(),
            )
            .unwrap_err();
        assert!(
            format!("{switched_pw_err:#}").contains("does not admit"),
            "{switched_pw_err:#}"
        );

        mail.account_set(account_opts(
            Some(format!("{:x}", receipt.account)),
            Some(login_version),
            true,
        ))?;
        switched.close()?;

        // Unauthorized ML-DSA-44 key is refused on read/write.
        let denied = Mail::with_storage(
            crate::storage::Storage::new(path.clone(), Some(other)).with_collections(routes.into()),
        );
        assert!(denied.account_list().is_err());

        // Cold reopen confirms all Mail and Decisions commits are ML-DSA-44-signed by active key.
        let reopened =
            crate::storage::Storage::shared_local(path, Some(key)).with_collections(routes.into());
        reopened.with_authored(|writer, _| {
            let snap = writer.store().snapshot()?;
            let mail_commits = snap.keyed_commits(mail_root)?;
            assert_eq!(mail_commits.len(), 3); // account_set + draft + quiet toggle
            assert!(mail_commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            let decide_commits = snap.keyed_commits(decisions_root)?;
            assert_eq!(decide_commits.len(), 1); // draft decision
            assert_eq!(
                Author::Keyed(decide_commits[0].public_key()),
                writer.author()
            );
            Ok(())
        })?;
        reopened.close()
    }
}
