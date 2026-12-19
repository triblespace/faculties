//! Direct Profiles configuration operations over current fork-visible tracks.
//! Storage acquisition and each publication retain the existing shared snapshot
//! boundaries. Plaintext is exposed only by an explicit show_secrets request.
use crate::out::Out;
#[cfg(test)]
use triblespace::core::collection::{
    succinctarchive_union::{raw_to_rank9, simple_to_succinct},
    CollectionStoreExt,
};

#[derive(Clone, Debug)]
pub struct Profiles {
    storage: crate::storage::Storage,
}
#[derive(Clone, Debug, Default)]
pub struct AddProfileOptions {
    pub name: String,
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// Exact existing Secrets version for the new profile's model credential.
    pub model_secret_version: Option<String>,
    pub reasoning_effort: Option<String>,
    pub stream: Option<bool>,
    pub context_window_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub context_safety_margin_tokens: Option<u64>,
    pub chars_per_token: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProfileEdit {
    Model(String),
    BaseUrl(String),
    ReasoningEffort(String),
    Stream(bool),
    ContextWindowTokens(u64),
    MaxOutputTokens(u64),
    PromptSafetyMarginTokens(u64),
    PromptCharsPerToken(u64),
}
#[derive(Clone, Copy, Debug)]
pub enum OptionalProfileField {
    ReasoningEffort,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecretRole {
    Model,
    Tavily,
    Exa,
}
/// An exact version or resident plaintext, never a host file reference.
pub enum Credential {
    Plaintext(Zeroizing<String>),
    Version(String),
}

/// Typed evidence for a Secrets-first update that failed after credential
/// publication. Never retry plaintext publication automatically: reuse version.
#[derive(Debug)]
pub struct CredentialUpdateError {
    pub version: Id,
    pub role: SecretRole,
    pub reference_published: bool,
    source: anyhow::Error,
}
impl std::fmt::Display for CredentialUpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exact credential {:x} was published; Profiles reference_published={}; retry the reference with: profiles secret {} set --version {:x}: {}", self.version, self.reference_published, role_name(self.role), self.version, self.source)
    }
}
impl std::error::Error for CredentialUpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Typed context keeps Secrets-first error reporting honest when the reference
/// COMMIT succeeded but its derived views could not be ensured.
#[derive(Debug)]
struct ProfilesCommitted;

impl std::fmt::Display for ProfilesCommitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Profiles facts were committed, but ensuring their derived views failed")
    }
}

impl std::error::Error for ProfilesCommitted {}

impl Profiles {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self { storage }
    }
    fn with_operation<T>(&self, operation: impl FnOnce(&Storage) -> Result<T>) -> Result<T> {
        self.storage.scope(|storage| {
            let context = Storage::from_storage(storage.clone())?;
            operation(&context)
        })
    }
    /// Without secrets, read over what is here and name what could not be
    /// loaded. Opening the active profile's secrets selects them, so that
    /// reads completely: a newer binding may be held in a foundation that is
    /// away. Every command that changes the configuration decides on a
    /// complete read, as it supersedes the heads it saw.
    pub fn show(&self, show_secrets: bool, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| {
            if show_secrets {
                let views = storage.views()?;
                let opened = open_display_secrets(storage, &views)?;
                return print_profiles(&views, opened.as_ref(), out);
            }
            let mut notes = Vec::new();
            let views = storage.views_read(&mut notes)?;
            out.notes(&notes)?;
            print_profiles(&views, None, out)
                .map_err(|error| crate::storage::with_unread_notes(error, &notes))
        })
    }
    pub fn list(&self, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| {
            let mut notes = Vec::new();
            let views = storage.views_read(&mut notes)?;
            out.notes(&notes)?;
            print_profile_list(&views, out)
                .map_err(|error| crate::storage::with_unread_notes(error, &notes))
        })
    }
    pub fn use_profile(&self, selector: &str, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| use_profile(storage, selector, out))
    }
    pub fn add(&self, options: &AddProfileOptions, out: &mut Out<'_>) -> Result<Id> {
        self.with_operation(|storage| add_profile(storage, options, out))
    }
    pub fn set(&self, edit: &ProfileEdit, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| set_profile_field(storage, edit, out))
    }
    pub fn unset(&self, field: OptionalProfileField, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| unset_profile_field(storage, field, out))
    }
    pub fn secret_set(
        &self,
        role: SecretRole,
        credential: Credential,
        out: &mut Out<'_>,
    ) -> Result<Id> {
        self.with_operation(|storage| set_secret(storage, role, credential, out))
    }
    pub fn secret_unset(&self, role: SecretRole, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| unset_secret(storage, role, out))
    }
    pub fn reconcile(&self, snapshot: &str, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| reconcile(storage, snapshot, out))
    }
}

use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

#[cfg(test)]
use crate::clock;
#[cfg(test)]
use crate::collection_names::open_configured;
use crate::profiles::{self, ConfigValue, OpenedSecrets, ProfileValue, Resolution};
use crate::schemas::headspace::DEFAULT_SCOPE_ID;
use crate::secrets::SecretsSnapshot;
#[cfg(test)]
use crate::secrets::{self as secrets_model, storage as secret_storage};
#[cfg(test)]
use crate::storage::load_signer;
#[cfg(test)]
use crate::storage::open_secrets_collection;
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use triblespace::core::metadata;
use triblespace::prelude::*;
use zeroize::Zeroizing;

struct CollectionView {
    facts: FactArchive,
    reader: AcquiringReader<FacultySnapshot>,
}

struct Views {
    profiles: CollectionView,
    secrets: SecretsSnapshot<AcquiringReader<FacultySnapshot>>,
}

struct Storage {
    storage: crate::storage::Storage,
}

impl Storage {
    fn from_storage(storage: crate::storage::Storage) -> Result<Self> {
        let node = storage.node_key()?.id();
        Ok(Self {
            storage: storage.with_expected_signer(node),
        })
    }

    #[cfg(test)]
    fn open(pile: &Path, key: Option<&Path>) -> Result<Self> {
        Self::from_storage(crate::storage::Storage::shared(
            pile.to_owned(),
            key.map(Path::to_owned),
        ))
    }

    /// Every view read completely, or refused.
    fn views(&self) -> Result<Views> {
        self.views_in(None)
    }

    /// Profiles over what is here; a note in `notes` names each foundation
    /// that could not be loaded.
    fn views_read(&self, notes: &mut Vec<String>) -> Result<Views> {
        self.views_in(Some(notes))
    }

    fn views_in(&self, notes: Option<&mut Vec<String>>) -> Result<Views> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = self.storage.open_collection_read_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let (succinct, collection_rank9) =
                crate::storage::attach_fact_indexes(writer.store(), source)?;
            let secrets_collection =
                self.storage
                    .open_secrets_read_as(writer.store(), &node, runtime)?;
            writer
                .maintain_attached(succinct, runtime)
                .context("maintain Profiles succinct archive")?;
            writer
                .maintain_attached(collection_rank9, runtime)
                .context("maintain Profiles fact collection")?;
            let secrets = writer
                .observe_secrets(secrets_collection, runtime)
                .context("observe configured Secrets collection")?;
            let reader = secrets.store_snapshot().clone();
            // Attach Profiles through the same final immutable physical snapshot
            // that backs every Secrets lookup in this view.
            let facts = match notes {
                Some(notes) => crate::storage::acquire_facts_noted(
                    &reader,
                    collection_rank9,
                    "Profiles",
                    notes,
                ),
                None => crate::storage::acquire_facts(&reader, collection_rank9),
            }
            .context("read maintained Profiles collection")?;
            let profiles = CollectionView { facts, reader };
            Ok(Views { profiles, secrets })
        })
    }

    fn add_secret(&self, name: &str, plaintext: &[u8]) -> Result<Id> {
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
            let id = crate::secrets::add_raw_to_colony_authored(
                &self.storage,
                writer,
                collection,
                runtime,
                name,
                plaintext,
            )
            .context("seal and publish Profiles credential version")?;
            writer
                .ensure_downstream(collection.source())
                .context("Profiles credential committed, but ensuring its views failed")?;
            Ok(id)
        })
    }

    fn publish(&self, scope: Id, mut fragment: Fragment, description: &str) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            fragment.describe_with(entity! { metadata::description: description.to_owned() });
            let node = writer.key().id();
            let collection =
                self.storage
                    .open_collection_write_as(writer.store(), scope, &node, runtime)?;
            writer
                .commit_command(collection, fragment, "Profiles", "profiles show", runtime)
                .with_context(|| format!("commit collection {scope:x}"))?;
            writer
                .ensure_downstream(collection)
                .context(ProfilesCommitted)
        })
    }

    #[cfg(test)]
    fn close(self) -> Result<()> {
        self.storage.close()
    }
}

fn settled_config(config: &Resolution<ConfigValue>) -> Result<Option<&ConfigValue>> {
    config.settled_value("Profiles config")
}

fn require_profile(profile: &Resolution<ProfileValue>, anchor: Id) -> Result<&ProfileValue> {
    profile
        .settled_value(&format!("profile {anchor:x}"))?
        .ok_or_else(|| anyhow!("profile {anchor:x} has no snapshot"))
}

fn resolve_profile_selector(views: &Views, raw: &str) -> Result<Id> {
    if let Some(id) = Id::from_hex(raw.trim()) {
        let profile = profiles::current_profile(&views.profiles.reader, &views.profiles.facts, id)?;
        require_profile(&profile, id)?;
        return Ok(id);
    }
    let needle = raw.trim().to_ascii_lowercase();
    let mut matches = Vec::new();
    for (anchor, resolution) in
        profiles::current_profiles(&views.profiles.reader, &views.profiles.facts)?
    {
        let profile = match resolution {
            Resolution::Unique(snapshot) => Some(snapshot.value),
            Resolution::Agreed(snapshots) => {
                snapshots.first().map(|snapshot| snapshot.value.clone())
            }
            Resolution::Missing | Resolution::Forked(_) => None,
        };
        if profile.is_some_and(|profile| profile.name.to_ascii_lowercase() == needle) {
            matches.push(anchor);
        }
    }
    match matches.as_slice() {
        [] => bail!("unknown profile {raw:?}"),
        [id] => Ok(*id),
        _ => bail!("profile name {raw:?} is ambiguous; use the full anchor id"),
    }
}

fn parse_exact_secret(views: &Views, raw: &str, label: &str) -> Result<Id> {
    let id = Id::from_hex(raw.trim())
        .ok_or_else(|| anyhow!("{label} requires one exact 32-hex Secrets version id"))?;
    if !views.secrets.contains(id) {
        bail!("unknown exact Secrets version {id:x}");
    }
    Ok(id)
}

fn publish_profiles(storage: &Storage, fragment: Fragment, description: &str) -> Result<()> {
    storage.publish(DEFAULT_SCOPE_ID, fragment, description)
}

fn use_profile(storage: &Storage, selector: &str, out: &mut Out<'_>) -> Result<()> {
    let views = storage.views()?;
    let anchor = resolve_profile_selector(&views, selector)?;
    let profile = profiles::current_profile(&views.profiles.reader, &views.profiles.facts, anchor)?;
    require_profile(&profile, anchor)?;
    let config_resolution =
        profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let existing = settled_config(&config_resolution)?;
    if existing.is_some_and(|config| config.active_profile == anchor) {
        return print_profiles(&views, None, out);
    }
    let mut config = existing
        .cloned()
        .unwrap_or_else(|| profiles::default_config(anchor));
    config.active_profile = anchor;
    let fragment = profiles::config_snapshot_fragment(&config, &config_resolution.head_ids())?.0;
    publish_profiles(storage, fragment, "profiles: switch active profile")?;
    print_reloaded(storage, out)
}

fn add_profile(storage: &Storage, args: &AddProfileOptions, out: &mut Out<'_>) -> Result<Id> {
    let views = storage.views()?;
    let config = profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let anchor = genid().id;
    let mut profile = match settled_config(&config)? {
        Some(config) => {
            let active = profiles::current_profile(
                &views.profiles.reader,
                &views.profiles.facts,
                config.active_profile,
            )?;
            require_profile(&active, config.active_profile)?.clone()
        }
        None => profiles::default_profile(anchor, args.name.clone()),
    };
    profile.anchor = anchor;
    profile.name = args.name.clone();
    if let Some(value) = args.model.as_deref() {
        profile.model = value.to_owned();
    }
    if let Some(value) = args.base_url.as_deref() {
        profile.base_url = value.to_owned();
    }
    if let Some(value) = args.model_secret_version.as_deref() {
        profile.model_secret_version =
            Some(parse_exact_secret(&views, value, "--model-secret-version")?);
    }
    if let Some(value) = args.reasoning_effort.as_deref() {
        profile.reasoning_effort = Some(value.trim().to_owned());
    }
    if let Some(value) = args.stream {
        profile.stream = value;
    }
    if let Some(value) = args.context_window_tokens {
        profile.context_window_tokens = value;
    }
    if let Some(value) = args.max_output_tokens {
        profile.max_output_tokens = value;
    }
    if let Some(value) = args.context_safety_margin_tokens {
        profile.context_safety_margin_tokens = value;
    }
    if let Some(value) = args.chars_per_token {
        profile.chars_per_token = value;
    }

    let mut next_config = settled_config(&config)?
        .cloned()
        .unwrap_or_else(|| profiles::default_config(anchor));
    next_config.active_profile = anchor;
    let fragment = profiles::add_profile_fragment(&profile, &next_config, &config.head_ids())?.0;
    publish_profiles(storage, fragment, "profiles: add and activate profile")?;
    print_reloaded(storage, out)?;
    Ok(anchor)
}

fn set_profile_field(storage: &Storage, field: &ProfileEdit, out: &mut Out<'_>) -> Result<()> {
    let views = storage.views()?;
    let config_resolution =
        profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let config = settled_config(&config_resolution)?
        .ok_or_else(|| anyhow!("Profiles has no active configuration; add a profile first"))?;
    let profile = profiles::current_profile(
        &views.profiles.reader,
        &views.profiles.facts,
        config.active_profile,
    )?;
    let current = require_profile(&profile, config.active_profile)?;
    let mut changed = current.clone();
    match field {
        ProfileEdit::Model(value) => changed.model = value.clone(),
        ProfileEdit::BaseUrl(value) => changed.base_url = value.clone(),
        ProfileEdit::ReasoningEffort(value) => {
            changed.reasoning_effort = Some(value.trim().to_owned())
        }
        ProfileEdit::Stream(value) => changed.stream = *value,
        ProfileEdit::ContextWindowTokens(value) => changed.context_window_tokens = *value,
        ProfileEdit::MaxOutputTokens(value) => changed.max_output_tokens = *value,
        ProfileEdit::PromptSafetyMarginTokens(value) => {
            changed.context_safety_margin_tokens = *value
        }
        ProfileEdit::PromptCharsPerToken(value) => changed.chars_per_token = *value,
    }
    if changed == *current {
        return print_profiles(&views, None, out);
    }
    let fragment = profiles::profile_snapshot_fragment(&changed, &profile.head_ids())?.0;
    publish_profiles(storage, fragment, "profiles: update profile")?;
    print_reloaded(storage, out)
}

fn unset_profile_field(
    storage: &Storage,
    field: OptionalProfileField,
    out: &mut Out<'_>,
) -> Result<()> {
    let views = storage.views()?;
    let config_resolution =
        profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let config = settled_config(&config_resolution)?
        .ok_or_else(|| anyhow!("Profiles has no active configuration; add a profile first"))?;
    let profile = profiles::current_profile(
        &views.profiles.reader,
        &views.profiles.facts,
        config.active_profile,
    )?;
    let current = require_profile(&profile, config.active_profile)?;
    let mut changed = current.clone();
    match field {
        OptionalProfileField::ReasoningEffort => changed.reasoning_effort = None,
    }
    if changed == *current {
        return print_profiles(&views, None, out);
    }
    let fragment = profiles::profile_snapshot_fragment(&changed, &profile.head_ids())?.0;
    publish_profiles(storage, fragment, "profiles: unset profile field")?;
    print_reloaded(storage, out)
}

fn secret_label(role: SecretRole, profile: Id) -> String {
    match role {
        SecretRole::Model => format!("hs/model/{}", URL_SAFE_NO_PAD.encode(profile.raw())),
        SecretRole::Tavily => "hs/tavily".to_owned(),
        SecretRole::Exa => "hs/exa".to_owned(),
    }
}

#[cfg(test)]
fn point_now() -> Result<secrets_model::IntervalValue> {
    clock::point_now()
}

struct SecretSuccessor {
    fragment: Fragment,
    current: Option<Id>,
}

fn secret_successor(
    views: &Views,
    role: SecretRole,
    replacement: Option<Id>,
) -> Result<SecretSuccessor> {
    let config_resolution =
        profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let config = settled_config(&config_resolution)?
        .ok_or_else(|| anyhow!("Profiles has no active configuration; add a profile first"))?;
    let profile_resolution = profiles::current_profile(
        &views.profiles.reader,
        &views.profiles.facts,
        config.active_profile,
    )?;
    let profile = require_profile(&profile_resolution, config.active_profile)?;
    match role {
        SecretRole::Model => {
            let mut changed = profile.clone();
            let current = changed.model_secret_version;
            changed.model_secret_version = replacement;
            Ok(SecretSuccessor {
                fragment: profiles::profile_snapshot_fragment(
                    &changed,
                    &profile_resolution.head_ids(),
                )?
                .0,
                current,
            })
        }
        SecretRole::Tavily | SecretRole::Exa => {
            let mut changed = config.clone();
            let current = match role {
                SecretRole::Tavily => changed.tavily_secret_version,
                SecretRole::Exa => changed.exa_secret_version,
                SecretRole::Model => unreachable!(),
            };
            match role {
                SecretRole::Tavily => changed.tavily_secret_version = replacement,
                SecretRole::Exa => changed.exa_secret_version = replacement,
                SecretRole::Model => unreachable!(),
            }
            Ok(SecretSuccessor {
                fragment: profiles::config_snapshot_fragment(
                    &changed,
                    &config_resolution.head_ids(),
                )?
                .0,
                current,
            })
        }
    }
}

fn unset_secret(storage: &Storage, role: SecretRole, out: &mut Out<'_>) -> Result<()> {
    let views = storage.views()?;
    let successor = secret_successor(&views, role, None)?;
    if successor.current.is_none() {
        out.line(format!("{role:?} credential is already unset"))?;
        return Ok(());
    }
    publish_profiles(
        storage,
        successor.fragment,
        "profiles: unset exact credential reference",
    )?;
    out.line(format!("{role:?} credential unset"))?;
    Ok(())
}

fn role_name(role: SecretRole) -> &'static str {
    match role {
        SecretRole::Model => "model",
        SecretRole::Tavily => "tavily",
        SecretRole::Exa => "exa",
    }
}

fn reconcile(storage: &Storage, raw: &str, out: &mut Out<'_>) -> Result<()> {
    let views = storage.views()?;
    let chosen = crate::resolve_id_prefix(raw, profiles::snapshot_ids(&views.profiles.facts))?;
    let Some((fragment, _)) =
        profiles::reconcile_fragment(&views.profiles.reader, &views.profiles.facts, chosen)?
    else {
        return print_profiles(&views, None, out);
    };
    publish_profiles(storage, fragment, "profiles: reconcile snapshot track")?;
    print_reloaded(storage, out)
}

fn open_secret_text(
    opening_key: &ed25519_dalek::SigningKey,
    views: &Views,
    secret: Option<Id>,
    role: &str,
) -> Result<Option<String>> {
    let Some(secret) = secret else {
        return Ok(None);
    };
    let plaintext = views
        .secrets
        .open(secret, opening_key)
        .with_context(|| format!("open exact {role} Secrets version {secret:x}"))?;
    String::from_utf8(plaintext)
        .with_context(|| format!("exact {role} Secrets version {secret:x} is not UTF-8"))
        .map(Some)
}

fn open_display_secrets(storage: &Storage, views: &Views) -> Result<Option<OpenedSecrets>> {
    let config_resolution =
        profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let Some(config) = settled_config(&config_resolution)? else {
        return Ok(None);
    };
    let profile_resolution = profiles::current_profile(
        &views.profiles.reader,
        &views.profiles.facts,
        config.active_profile,
    )?;
    let profile = require_profile(&profile_resolution, config.active_profile)?;
    if profile.model_secret_version.is_none()
        && config.tavily_secret_version.is_none()
        && config.exa_secret_version.is_none()
    {
        return Ok(None);
    }
    let opening_key = storage.storage.envelope_key()?;
    Ok(Some(OpenedSecrets {
        model_api_key: open_secret_text(
            &opening_key,
            views,
            profile.model_secret_version,
            "model",
        )?,
        tavily_api_key: open_secret_text(
            &opening_key,
            views,
            config.tavily_secret_version,
            "Tavily",
        )?,
        exa_api_key: open_secret_text(&opening_key, views, config.exa_secret_version, "Exa")?,
    }))
}

fn print_reloaded(storage: &Storage, out: &mut Out<'_>) -> Result<()> {
    let views = storage.views()?;
    print_profiles(&views, None, out)
}

fn print_profiles(views: &Views, opened: Option<&OpenedSecrets>, out: &mut Out<'_>) -> Result<()> {
    let config_resolution =
        profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let profiles = profiles::current_profiles(&views.profiles.reader, &views.profiles.facts)?;
    out.line(format!("active:"))?;
    let Some(config) = settled_config(&config_resolution)? else {
        let profile = profiles::default_profile(Id::new([1; 16]).unwrap(), "default");
        print_profile(None, &profile, None, out)?;
        out.line(format!("  tavily_secret_version = null"))?;
        out.line(format!("  tavily_api_key = null"))?;
        out.line(format!("  exa_secret_version = null"))?;
        out.line(format!("  exa_api_key = null"))?;
        out.line("")?;
        out.line(format!("profiles:"))?;
        return print_profile_resolutions(&config_resolution, &profiles, out);
    };
    let profile = profiles
        .get(&config.active_profile)
        .ok_or_else(|| anyhow!("unknown profile {:x}", config.active_profile))?;
    let profile = require_profile(profile, config.active_profile)?;
    print_profile(
        Some(config.active_profile),
        profile,
        opened.and_then(|value| value.model_api_key.as_deref()),
        out,
    )?;
    print_secret_line(
        "tavily",
        config.tavily_secret_version,
        opened.and_then(|value| value.tavily_api_key.as_deref()),
        out,
    )?;
    print_secret_line(
        "exa",
        config.exa_secret_version,
        opened.and_then(|value| value.exa_api_key.as_deref()),
        out,
    )?;
    out.line("")?;
    out.line(format!("profiles:"))?;
    print_profile_resolutions(&config_resolution, &profiles, out)
}

fn print_profile(
    anchor: Option<Id>,
    profile: &ProfileValue,
    opened: Option<&str>,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "  profile_id = {}",
        anchor
            .map(|id| format!("\"{id:x}\""))
            .unwrap_or_else(|| "null".to_owned())
    ))?;
    out.line(format!("  profile_name = \"{}\"", profile.name))?;
    out.line(format!("  model = \"{}\"", profile.model))?;
    out.line(format!("  base_url = \"{}\"", profile.base_url))?;
    print_secret_line("model", profile.model_secret_version, opened, out)?;
    out.line(format!(
        "  reasoning_effort = {}",
        profile
            .reasoning_effort
            .as_deref()
            .map(|value| format!("\"{value}\""))
            .unwrap_or_else(|| "null".to_owned())
    ))?;
    out.line(format!("  stream = {}", profile.stream))?;
    out.line(format!(
        "  context_window_tokens = {}",
        profile.context_window_tokens
    ))?;
    out.line(format!(
        "  max_output_tokens = {}",
        profile.max_output_tokens
    ))?;
    out.line(format!(
        "  context_safety_margin_tokens = {}",
        profile.context_safety_margin_tokens
    ))?;
    out.line(format!("  chars_per_token = {}", profile.chars_per_token))?;
    Ok(())
}

fn print_secret_line(
    role: &str,
    version: Option<Id>,
    opened: Option<&str>,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "  {role}_secret_version = {}",
        version
            .map(|id| format!("\"{id:x}\""))
            .unwrap_or_else(|| "null".to_owned())
    ))?;
    out.line(format!(
        "  {role}_api_key = {}",
        match (version, opened) {
            (None, _) => "null".to_owned(),
            (Some(_), Some(value)) => format!("\"{value}\""),
            (Some(_), None) => "\"<redacted>\"".to_owned(),
        }
    ))?;
    Ok(())
}

fn print_profile_list(views: &Views, out: &mut Out<'_>) -> Result<()> {
    let config = profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
    let profiles = profiles::current_profiles(&views.profiles.reader, &views.profiles.facts)?;
    print_profile_resolutions(&config, &profiles, out)
}

fn print_profile_resolutions(
    config: &Resolution<ConfigValue>,
    profiles: &BTreeMap<Id, Resolution<ProfileValue>>,
    out: &mut Out<'_>,
) -> Result<()> {
    let active = match config {
        Resolution::Unique(snapshot) => Some(snapshot.value.active_profile),
        Resolution::Agreed(snapshots) => snapshots
            .first()
            .map(|snapshot| snapshot.value.active_profile),
        Resolution::Missing | Resolution::Forked(_) => None,
    };
    match config {
        Resolution::Missing => out.line(format!("config\t<missing>"))?,
        Resolution::Unique(snapshot) => out.line(format!(
            "config\t{:x}\tactive={:x}",
            snapshot.id, snapshot.value.active_profile
        ))?,
        Resolution::Agreed(snapshots) => out.line(format!(
            "config\t<agreed:{}>\theads={}",
            snapshots.len(),
            format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id))
        ))?,
        Resolution::Forked(snapshots) => {
            out.line(format!(
                "config\t<forked:{}>\theads={}",
                snapshots.len(),
                format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id))
            ))?;
            for snapshot in snapshots {
                out.line(format!(
                    "  head\t{:x}\tactive={:x}",
                    snapshot.id, snapshot.value.active_profile
                ))?;
            }
        }
    }

    let mut rows = Vec::new();
    for (&anchor, resolution) in profiles {
        let marker = if active == Some(anchor) { '*' } else { ' ' };
        match resolution {
            Resolution::Unique(snapshot) => rows.push((
                snapshot.value.name.to_ascii_lowercase(),
                format!(
                    "{marker} {}\t{anchor:x}\tsnapshot={:x}",
                    snapshot.value.name, snapshot.id
                ),
            )),
            Resolution::Agreed(snapshots) => {
                let profile = &snapshots[0].value;
                rows.push((
                    profile.name.to_ascii_lowercase(),
                    format!(
                        "{marker} {}\t{anchor:x}\t[agreed:{}]\theads={}",
                        profile.name,
                        snapshots.len(),
                        format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id))
                    ),
                ));
            }
            Resolution::Forked(snapshots) => {
                let names: BTreeSet<_> = snapshots
                    .iter()
                    .map(|snapshot| snapshot.value.name.as_str())
                    .collect();
                rows.push((
                    String::new(),
                    format!(
                        "! <forked:{}>\t{anchor:x}\theads={}\t{}",
                        snapshots.len(),
                        format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id)),
                        names.into_iter().collect::<Vec<_>>().join(" | ")
                    ),
                ));
            }
            Resolution::Missing => rows.push((String::new(), format!("! <missing>\t{anchor:x}"))),
        }
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    for (_, row) in rows {
        out.line(format!("{row}"))?;
    }
    Ok(())
}

fn format_snapshot_ids(ids: impl IntoIterator<Item = Id>) -> String {
    ids.into_iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn set_secret(
    storage: &Storage,
    role: SecretRole,
    credential: Credential,
    out: &mut Out<'_>,
) -> Result<Id> {
    let views = storage.views()?;
    let current = secret_successor(&views, role, None)?.current;
    match credential {
        Credential::Version(raw) => {
            let secret = parse_exact_secret(&views, &raw, "version")?;
            if current == Some(secret) {
                out.line(format!(
                    "{role:?} already references exact Secrets version {secret:x}"
                ))?;
                return Ok(secret);
            }
            let successor = secret_successor(&views, role, Some(secret))?;
            publish_profiles(
                storage,
                successor.fragment,
                "profiles: exact credential reference",
            )?;
            out.line(format!("{role:?} credential version {secret:x}"))?;
            Ok(secret)
        }
        Credential::Plaintext(plaintext) => {
            let plaintext = plaintext.trim();
            if plaintext.is_empty() || plaintext.bytes().any(|byte| byte == 0) {
                bail!("credential is empty or contains NUL");
            }
            let config = profiles::current_config(&views.profiles.reader, &views.profiles.facts)?;
            let profile = settled_config(&config)?
                .ok_or_else(|| {
                    anyhow!("Profiles has no active configuration; add a profile first")
                })?
                .active_profile;
            let secret = storage.add_secret(&secret_label(role, profile), plaintext.as_bytes())?;
            let mut reference_published = false;
            let finish = (|| {
                out.line(format!("Published exact credential {secret:x}; if Profiles publication is interrupted, retry with: profiles secret {} set --version {secret:x}", role_name(role)))?;
                // Refresh through this same open pile. Failure leaves an orphan
                // exact version, never a dangling Profiles credential reference.
                drop(views);
                let refreshed = storage.views()?;
                if !refreshed.secrets.contains(secret) {
                    bail!("published exact Secrets version {secret:x} did not materialize");
                }
                let successor = secret_successor(&refreshed, role, Some(secret))?;
                publish_profiles(
                    storage,
                    successor.fragment,
                    "profiles: exact credential reference",
                )?;
                reference_published = true;
                out.line(format!("{role:?} credential version {secret:x}"))?;
                Ok(secret)
            })();
            finish.map_err(|source| {
                let reference_published = reference_published || source.is::<ProfilesCommitted>();
                CredentialUpdateError {
                    version: secret,
                    role,
                    reference_published,
                    source,
                }
                .into()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::cli::{
        AddArgs, Cli, Command, SecretCommand, SecretRole, SecretSetArgs, SetField,
    };
    use super::*;
    use clap::CommandFactory;

    fn run(cli: Cli) -> Result<()> {
        super::super::cli::execute(cli, &mut Out::new(&mut |_| Ok(())))
    }

    use std::fs::File;

    use crate::storage::{initialize_signer, open_pile_strict, FactRead};
    use triblespace::core::repo::StoreSnapshot;
    fn cli(pile: &Path, key: &Path, command: Command) -> Cli {
        Cli {
            workspace: Default::default(),
            pile: pile.to_owned(),
            key: Some(key.to_owned()),
            command: Some(command),
        }
    }

    fn add(name: &str) -> Command {
        Command::Add(AddArgs {
            name: name.to_owned(),
            model: None,
            base_url: None,
            model_secret_version: None,
            reasoning_effort: None,
            stream: None,
            context_window_tokens: None,
            max_output_tokens: None,
            context_safety_margin_tokens: None,
            chars_per_token: None,
        })
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("headspace.pile");
        let key = directory.path().join("headspace.key");
        File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        (directory, pile, key)
    }

    fn views<'a>(pile: &'a Path, key: &'a Path) -> (Storage, Views) {
        let storage = Storage::open(pile, Some(key)).unwrap();
        let views = storage.views().unwrap();
        (storage, views)
    }

    #[test]
    fn typed_profiles_bind_a_wrapped_version_without_its_opening_key() -> Result<()> {
        use crate::storage::Author;
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let (dir, path, owner_path) = fixture();
        let owner = load_signer(&path, Some(&owner_path))?;
        let (vault, version) = {
            let mut store = open_pile_strict(&path)?;
            let vault = open_secrets_collection(&mut store, owner.verifying_key())?;
            let version = secret_storage::add_secret(
                &mut store,
                &owner,
                vault,
                "fixture",
                b"wrapped",
                point_now()?,
            )?;
            store.close()?;
            (vault.handle(), version)
        };
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = crate::storage::Storage::new(path, Some(key.clone()));
        let root = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            Ok(storage
                .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?
                .handle())
        })?;
        let selected = storage.with_collections(
            [
                (DEFAULT_SCOPE_ID, root),
                (crate::secrets::DEFAULT_SCOPE_ID, vault),
            ]
            .into(),
        );
        let profiles = Profiles::with_storage(selected.clone());
        let mut discard = |_| Ok(());
        let mut out = Out::new(&mut discard);
        let id = profiles.add(
            &AddProfileOptions {
                name: "rosemary".into(),
                stream: Some(true),
                model_secret_version: Some(format!("{version:x}")),
                ..Default::default()
            },
            &mut out,
        )?;
        profiles.set(&ProfileEdit::Model("edited".into()), &mut out)?;
        profiles.show(false, &mut out)?;
        let check = || {
            profiles.with_operation(|storage| {
                let views = storage.views()?;
                let resolution =
                    profiles::current_profile(&views.profiles.reader, &views.profiles.facts, id)?;
                let profile = require_profile(&resolution, id)?;
                assert_eq!(profile.model, "edited");
                assert_eq!(profile.model_secret_version, Some(version));
                open_display_secrets(storage, &views)
            })
        };
        let error = check()
            .err()
            .context("unexpected decryption without a delivery key")?;
        assert!(error.to_string().contains("delivery key"), "{error:#}");
        // Retaining the old delivery key allows the exact same version to be opened.
        std::fs::rename(
            owner_path,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        assert_eq!(check()?.unwrap().model_api_key.as_deref(), Some("wrapped"));
        let error = profiles
            .secret_set(
                super::SecretRole::Model,
                Credential::Plaintext("replacement".to_owned().into()),
                &mut out,
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("does not admit"), "{error:#}");
        profiles.set(&ProfileEdit::Stream(false), &mut out)?;
        selected.with_authored(|writer, _| {
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 3);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })
    }

    #[test]
    fn profiles_publication_is_observed_by_a_maintaining_reader() {
        let (_directory, path, key) = fixture();
        let storage = Storage::open(&path, Some(&key)).unwrap();
        let profile = profiles::default_profile(*fucid(), "eager");
        let (fragment, profile_id) = profiles::profile_snapshot_fragment(&profile, &[]).unwrap();
        storage
            .publish(DEFAULT_SCOPE_ID, fragment, "test eager profile")
            .unwrap();
        storage
            .storage
            .with_pile(|pile, signer| {
                let source = open_configured(pile, DEFAULT_SCOPE_ID, signer.verifying_key())?;
                let succinct = pile.attach(source, simple_to_succinct())?;
                let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
                let snapshot = pollster::block_on(async {
                    drop(pile.maintain_attached(succinct, signer).await?);
                    pile.maintain_attached(rank9, signer).await
                })?;
                let facts = snapshot.read_facts(rank9)?;
                assert!(exists!(
                    pattern!(&facts, [{ profile_id @ metadata::tag: &profiles::KIND_LIVE_RECORD }])
                ));
                Ok(())
            })
            .unwrap();
        storage.close().unwrap();
    }

    #[test]
    fn missing_signer_does_not_grow_the_pile() {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("headspace.pile");
        File::create(&pile).unwrap();
        let before = std::fs::metadata(&pile).unwrap().len();
        assert!(Storage::open(&pile, None).is_err());
        assert_eq!(std::fs::metadata(&pile).unwrap().len(), before);
    }

    #[test]
    fn profiles_and_secrets_share_one_final_store_snapshot() {
        let (_directory, pile, key) = fixture();
        let (storage, views) = views(&pile, &key);
        let secrets_reader = views.secrets.store_snapshot();
        assert!(views
            .profiles
            .reader
            .changes_since(secrets_reader)
            .is_empty());
        assert!(secrets_reader
            .changes_since(&views.profiles.reader)
            .is_empty());
        storage.close().unwrap();
    }

    #[test]
    fn add_use_and_idempotent_profile_set_advance_only_intended_tracks() {
        let (_directory, pile, key) = fixture();
        run(cli(&pile, &key, add("first"))).unwrap();
        let (storage, first) = views(&pile, &key);
        let first_config =
            profiles::current_config(&first.profiles.reader, &first.profiles.facts).unwrap();
        let first_anchor = settled_config(&first_config)
            .unwrap()
            .unwrap()
            .active_profile;
        storage.close().unwrap();

        run(cli(&pile, &key, add("second"))).unwrap();
        run(cli(
            &pile,
            &key,
            Command::Use {
                profile: format!("{first_anchor:x}"),
            },
        ))
        .unwrap();
        run(cli(
            &pile,
            &key,
            Command::Set {
                field: SetField::Model,
                value: "changed".to_owned(),
            },
        ))
        .unwrap();
        let (storage, before) = views(&pile, &key);
        let snapshots = profiles::snapshot_ids(&before.profiles.facts).len();
        storage.close().unwrap();

        run(cli(
            &pile,
            &key,
            Command::Set {
                field: SetField::Model,
                value: "changed".to_owned(),
            },
        ))
        .unwrap();
        let (storage, after) = views(&pile, &key);
        assert_eq!(
            profiles::snapshot_ids(&after.profiles.facts).len(),
            snapshots
        );
        storage.close().unwrap();
    }

    #[test]
    fn interrupted_secrets_first_publication_repairs_by_exact_version_id() {
        let (_directory, pile, key) = fixture();
        run(cli(&pile, &key, add("default"))).unwrap();

        let signer = load_signer(&pile, Some(&key)).unwrap();
        let mut store = open_pile_strict(&pile).unwrap();
        let collection = open_secrets_collection(&mut store, signer.verifying_key()).unwrap();
        let version = secret_storage::add_secret(
            &mut store,
            &signer,
            collection,
            "hs/model/interrupted",
            b"exact",
            point_now().unwrap(),
        )
        .unwrap();
        store.close().unwrap();

        // Deterministic second half after a crash between collection commits.
        run(cli(
            &pile,
            &key,
            Command::Secret {
                role: SecretRole::Model,
                command: SecretCommand::Set(SecretSetArgs {
                    value: None,
                    version: Some(format!("{version:x}")),
                }),
            },
        ))
        .unwrap();
        let (storage, repaired) = views(&pile, &key);
        assert_eq!(repaired.secrets.collection(), collection.handle());
        assert!(repaired.secrets.contains(version));
        let config_resolution =
            profiles::current_config(&repaired.profiles.reader, &repaired.profiles.facts).unwrap();
        let config = settled_config(&config_resolution).unwrap().unwrap();
        let profile_resolution = profiles::current_profile(
            &repaired.profiles.reader,
            &repaired.profiles.facts,
            config.active_profile,
        )
        .unwrap();
        let profile = require_profile(&profile_resolution, config.active_profile).unwrap();
        assert_eq!(profile.model_secret_version, Some(version));
        storage.close().unwrap();

        run(cli(
            &pile,
            &key,
            Command::Secret {
                role: SecretRole::Model,
                command: SecretCommand::Set(SecretSetArgs {
                    value: None,
                    version: Some(format!("{version:x}")),
                }),
            },
        ))
        .unwrap();
        let (storage, replay) = views(&pile, &key);
        assert_eq!(replay.secrets.collection(), collection.handle());
        let config_resolution =
            profiles::current_config(&replay.profiles.reader, &replay.profiles.facts).unwrap();
        let config = settled_config(&config_resolution).unwrap().unwrap();
        let profile_resolution = profiles::current_profile(
            &replay.profiles.reader,
            &replay.profiles.facts,
            config.active_profile,
        )
        .unwrap();
        assert_eq!(
            require_profile(&profile_resolution, config.active_profile)
                .unwrap()
                .model_secret_version,
            Some(version)
        );
        storage.close().unwrap();
    }

    #[test]
    fn a_profiles_credential_is_born_in_the_colony_vault() {
        let (_directory, pile, key) = fixture();
        run(cli(&pile, &key, add("default"))).unwrap();
        let storage = Storage::open(&pile, Some(&key)).unwrap();
        let id = storage
            .add_secret("hs/model/colony", b"colony key")
            .unwrap();
        storage.close().unwrap();
        let secrets = crate::secrets::Secrets::new(pile.clone(), Some(key.clone()));
        assert!(secrets.adopt_colony(false).unwrap().adopted.is_empty());
        assert_eq!(&*secrets.get(id).unwrap(), b"colony key");
    }

    #[test]
    fn permanent_cli_exposes_no_collection_scope_branch_head_or_cas_knobs() {
        let command = Cli::command();
        for forbidden in ["scope", "branch", "branch_id", "head", "cas", "repair"] {
            assert!(!command
                .get_arguments()
                .any(|argument| argument.get_id() == forbidden));
        }
        assert!(command
            .get_arguments()
            .any(|argument| argument.get_id() == "key"));
    }
}

#[cfg(test)]
mod residual_tests {
    use super::*;
    use crate::storage::residual_fixture::{
        refuses_incomplete, storage, strand_in, unrelated_fragment,
    };

    fn notes_of(read: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        read(&mut Out::new(&mut |part| {
            if let crate::out::Part::Note { text } = part {
                notes.push(text);
            }
            Ok(())
        }))?;
        Ok(notes)
    }

    /// A Profiles foundation is stranded on another host: show and list read
    /// what is here and name it, while opening secrets or switching the
    /// active profile, which select a binding, refuse the incomplete read.
    #[test]
    fn reads_go_on_while_a_profiles_foundation_is_away() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let profiles = Profiles::with_storage(storage.clone());
        let away = strand_in(&storage, DEFAULT_SCOPE_ID, unrelated_fragment());
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));
        assert!(named(&notes_of(|out| profiles.list(out)).unwrap()));
        assert!(named(&notes_of(|out| profiles.show(false, out)).unwrap()));
        let refused =
            |error: anyhow::Error| assert!(refuses_incomplete(&error, &away), "{error:#}");
        refused(notes_of(|out| profiles.show(true, out)).unwrap_err());
        refused(notes_of(|out| profiles.use_profile("default", out)).unwrap_err());
        storage.close().unwrap();
    }
}
