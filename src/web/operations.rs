#[cfg(test)]
use crate::storage::FactRead;
use std::collections::BTreeSet;
use std::path::PathBuf;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use crate::clock;
use crate::schemas::headspace::{
    playground_config, DEFAULT_SCOPE_ID as PROFILES_SCOPE_ID, KIND_CONFIG_ID, KIND_LIVE_RECORD,
};
use crate::schemas::web::{web_schema, DEFAULT_SCOPE_ID};
#[cfg(test)]
use crate::secrets::storage as secret_storage;
use crate::secrets::SecretsSnapshot;
#[cfg(test)]
use crate::storage::load_signer;
use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::SigningKey;
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::json;
#[cfg(test)]
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{find, pattern};
use triblespace::prelude::inlineencodings::NsTAIInterval;
use triblespace::prelude::*;

#[derive(Clone, Default)]
pub struct ApiKeys {
    pub tavily: Option<String>,
    pub exa: Option<String>,
}

/// The exact immutable credential versions named by one Web-visible
/// Profiles frontier.
///
/// Sets are intentional: TribleSpace does not impose attribute cardinality.
/// Repeated values remain useful alternatives rather than invalidating the
/// collection, while genuinely divergent frontier heads remain visible.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct WebSecretVersions {
    tavily: BTreeSet<Id>,
    exa: BTreeSet<Id>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Auto,
    Tavily,
    Exa,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResult {
    pub url: String,
    pub title: Option<String>,
    pub snippet: Option<String>,
}
#[derive(Clone, Debug)]
pub struct SearchReport {
    pub provider: Provider,
    pub query: String,
    pub results: Vec<SearchResult>,
    pub observed_at: Inline<NsTAIInterval>,
}
#[derive(Clone, Debug)]
pub struct FetchReport {
    pub provider: Provider,
    pub url: String,
    pub content: String,
    pub observed_at: Inline<NsTAIInterval>,
}

/// Trusted launcher configuration, never exposed as MCP tool arguments.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub tavily: String,
    pub exa: String,
}
impl Default for Endpoints {
    fn default() -> Self {
        Self {
            tavily: "https://api.tavily.com".into(),
            exa: "https://api.exa.ai".into(),
        }
    }
}
impl std::fmt::Debug for ApiKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKeys")
            .field("tavily_configured", &self.tavily.is_some())
            .field("exa_configured", &self.exa.is_some())
            .finish()
    }
}
/// Network observations and native recording are distinct direct operations.
/// Frontends preserve display-before-recording: a failed emission does not
/// issue the HTTP request again or publish a second observation.
#[derive(Clone, Debug)]
pub struct Web {
    storage: crate::storage::Storage,
    keys: ApiKeys,
    endpoints: Endpoints,
}
impl Web {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            storage,
            keys: ApiKeys::default(),
            endpoints: Endpoints::default(),
        }
    }
    pub fn with_api_keys(mut self, keys: ApiKeys) -> Self {
        self.keys = keys;
        self
    }
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }
    fn storage(&self) -> WebStorage<'_> {
        WebStorage {
            storage: &self.storage,
        }
    }
    fn resolve_keys(&self, provider: Provider) -> Result<ApiKeys> {
        let mut keys = self.keys.clone();
        let needs_profiles = match provider {
            Provider::Auto => keys.tavily.is_none() || keys.exa.is_none(),
            Provider::Tavily => keys.tavily.is_none(),
            Provider::Exa => keys.exa.is_none(),
        };
        if needs_profiles {
            let configured = self.storage().open_web_secrets()?;
            keys.tavily = keys.tavily.or(configured.tavily);
            keys.exa = keys.exa.or(configured.exa);
        }
        Ok(keys)
    }
    fn client(&self) -> Result<Client> {
        Client::builder()
            .user_agent("playground-web-faculty/0")
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .context("build http client")
    }
    pub fn search(
        &self,
        provider: Provider,
        query: &str,
        max_results: usize,
    ) -> Result<SearchReport> {
        let keys = self.resolve_keys(provider)?;
        let provider = choose_provider(provider, &keys)?;
        let client = self.client()?;
        let results = match provider {
            Provider::Tavily => tavily_search(
                &client,
                &self.endpoints.tavily,
                keys.tavily.as_deref().unwrap(),
                query,
                max_results,
            )?,
            Provider::Exa => exa_search(
                &client,
                &self.endpoints.exa,
                keys.exa.as_deref().unwrap(),
                query,
                max_results,
            )?,
            Provider::Auto => unreachable!("provider is resolved"),
        };
        Ok(SearchReport {
            provider,
            query: query.into(),
            results,
            observed_at: clock::point_now()?,
        })
    }
    pub fn fetch(
        &self,
        provider: Provider,
        url: &str,
        max_characters: usize,
    ) -> Result<FetchReport> {
        let keys = self.resolve_keys(provider)?;
        let provider = choose_provider_fetch(provider, &keys)?;
        let client = self.client()?;
        let content = match provider {
            Provider::Tavily => tavily_extract(
                &client,
                &self.endpoints.tavily,
                keys.tavily.as_deref().unwrap(),
                url,
            )?,
            Provider::Exa => exa_contents(
                &client,
                &self.endpoints.exa,
                keys.exa.as_deref().unwrap(),
                url,
                max_characters,
            )?,
            Provider::Auto => unreachable!("provider is resolved"),
        };
        Ok(FetchReport {
            provider,
            url: url.into(),
            content,
            observed_at: clock::point_now()?,
        })
    }
    pub fn record_search(&self, report: &SearchReport) -> Result<()> {
        self.storage().store(
            search_fragment(
                report.provider,
                &report.query,
                &report.results,
                report.observed_at,
            )?,
            "web search observation",
        )
    }
    pub fn record_fetch(&self, report: &FetchReport) -> Result<()> {
        self.storage().store(
            fetch_fragment(
                report.provider,
                &report.url,
                &report.content,
                report.observed_at,
            ),
            "web fetch observation",
        )
    }
}

fn choose_provider(provider: Provider, keys: &ApiKeys) -> Result<Provider> {
    match provider {
        Provider::Tavily => {
            if keys.tavily.is_none() {
                bail!(
                    "no Tavily credential available (attach an exact Profiles secret or pass --tavily-api-key)"
                );
            }
            Ok(Provider::Tavily)
        }
        Provider::Exa => {
            if keys.exa.is_none() {
                bail!(
                    "no Exa credential available (attach an exact Profiles secret or pass --exa-api-key)"
                );
            }
            Ok(Provider::Exa)
        }
        Provider::Auto => {
            if keys.tavily.is_some() {
                Ok(Provider::Tavily)
            } else if keys.exa.is_some() {
                Ok(Provider::Exa)
            } else {
                bail!(
                    "no Web provider credential is referenced by Profiles or explicitly supplied"
                );
            }
        }
    }
}

fn choose_provider_fetch(provider: Provider, keys: &ApiKeys) -> Result<Provider> {
    match provider {
        Provider::Auto => {
            if keys.exa.is_some() {
                Ok(Provider::Exa)
            } else if keys.tavily.is_some() {
                Ok(Provider::Tavily)
            } else {
                bail!(
                    "no Web provider credential is referenced by Profiles or explicitly supplied"
                );
            }
        }
        other => choose_provider(other, keys),
    }
}

#[derive(Clone, Copy)]
struct WebStorage<'a> {
    storage: &'a crate::storage::Storage,
}

impl WebStorage<'_> {
    /// Resolve Profiles once and decrypt exactly the credential versions it
    /// names. Labels and timestamps never participate in runtime selection.
    fn open_web_secrets(&self) -> Result<ApiKeys> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = self.storage.open_collection_read_as(
                writer.store(),
                PROFILES_SCOPE_ID,
                &node,
                runtime,
            )?;
            let (_profiles_succinct, profiles_rank9) =
                crate::storage::attach_fact_indexes(writer.store(), source)?;
            let secrets_collection =
                self.storage
                    .open_secrets_read_as(writer.store(), &node, runtime)?;
            let secrets = writer
                .observe_secrets(secrets_collection, runtime)
                .context("observe configured Secrets collection")?;
            // Every query shares one frozen prefix. Only exact payload reads
            // acquire bytes; no key or message selection is retried. Profiles
            // is read completely: it selects the API key a search sends, and a
            // newer binding held in a foundation that is away would leave a
            // superseded key selected.
            let reader = secrets.store_snapshot().clone();
            let facts = crate::storage::acquire_facts(&reader, profiles_rank9)
                .context("read maintained Profiles collection")?;
            let versions = web_secret_versions(&facts)?;
            if versions.tavily.is_empty() && versions.exa.is_empty() {
                return Ok(ApiKeys::default());
            }
            let opening_key = self.storage.envelope_key_for(writer.key())?;
            Ok(ApiKeys {
                tavily: open_web_secret(&secrets, &opening_key, &versions.tavily, "Tavily")?,
                exa: open_web_secret(&secrets, &opening_key, &versions.exa, "Exa")?,
            })
        })
    }

    fn store(&self, mut fragment: Fragment, description: &'static str) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = self.storage.open_collection_write_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            fragment.describe_with(entity! { metadata::description: description });
            writer
                .commit(collection, fragment)
                .context("commit Web observation")?;
            writer
                .ensure_downstream(collection)
                .context("Web facts were committed, but ensuring their derived views failed")?;
            Ok(())
        })
    }
}

/// Query the current Profiles Web-credential projection without loading a
/// second catalog beside TribleSpace.
///
/// A snapshot participates when its two type tags are present and decodable.
/// Additional facts are open-world annotations. Entity ids are opaque: the
/// projection never reconstructs or validates an intrinsic root. The only
/// cross-row semantic retained here is Profiles's explicit supersession DAG;
/// concurrent heads may agree on this Web-specific projection, while a real
/// credential fork is surfaced rather than arbitrated by arrival order.
fn web_secret_versions<P>(facts: &P) -> Result<WebSecretVersions>
where
    P: TriblePattern + ?Sized,
{
    let configs = find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: KIND_LIVE_RECORD,
            metadata::tag: KIND_CONFIG_ID,
        }])
    )
    .collect::<BTreeSet<_>>();
    if configs.is_empty() {
        return Ok(WebSecretVersions::default());
    }

    let superseded = find!(
        (successor: Id, predecessor: Id),
        pattern!(facts, [{ ?successor @ metadata::supersedes: ?predecessor }])
    )
    .filter_map(|(successor, predecessor)| {
        (configs.contains(&successor) && configs.contains(&predecessor)).then_some(predecessor)
    })
    .collect::<BTreeSet<_>>();

    let mut frontier = configs.difference(&superseded).copied();
    let Some(first) = frontier.next() else {
        bail!("Profiles Web credential track has no current state");
    };
    let selected = web_secret_versions_at(facts, first);
    for head in frontier {
        if web_secret_versions_at(facts, head) != selected {
            bail!("Profiles Web credential configuration is forked");
        }
    }
    Ok(selected)
}

fn web_secret_versions_at<P>(facts: &P, config: Id) -> WebSecretVersions
where
    P: TriblePattern + ?Sized,
{
    WebSecretVersions {
        tavily: find!(
            version: Id,
            pattern!(facts, [{ config @ playground_config::tavily_secret_version: ?version }])
        )
        .collect(),
        exa: find!(
            version: Id,
            pattern!(facts, [{ config @ playground_config::exa_secret_version: ?version }])
        )
        .collect(),
    }
}

/// Open the first usable exact credential reference in canonical id order.
///
/// Repeated attribute values are alternatives, not a cardinality error. A
/// reference that is absent from this local Secrets view therefore does not
/// mask another usable reference asserted on the same Profiles state.
fn open_web_secret<R: triblespace::core::repo::BlobStoreGet>(
    secrets: &SecretsSnapshot<R>,
    signer: &SigningKey,
    versions: &BTreeSet<Id>,
    role: &str,
) -> Result<Option<String>> {
    let mut failures = Vec::new();
    for version in versions {
        match secrets.open(*version, signer) {
            Ok(plaintext) => match String::from_utf8(plaintext) {
                Ok(value) => return Ok(Some(value)),
                Err(error) => failures.push(format!("{version:x}: not UTF-8 ({error})")),
            },
            Err(error) => failures.push(format!("{version:x}: {error:#}")),
        }
    }
    if failures.is_empty() {
        Ok(None)
    } else {
        bail!(
            "no referenced {role} Secrets version is locally usable: {}",
            failures.join("; ")
        )
    }
}

fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Tavily => "tavily",
        Provider::Exa => "exa",
        Provider::Auto => "auto",
    }
}

fn search_fragment(
    provider: Provider,
    query: &str,
    results: &[SearchResult],
    observed_at: Inline<NsTAIInterval>,
) -> Result<Fragment> {
    let mut fragment = Fragment::empty();
    let query_handle = fragment.put(query.to_owned());
    let mut result_ids = Vec::with_capacity(results.len());

    for result in results {
        let url_handle = fragment.put(result.url.clone());
        let title_handle = result
            .title
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(|value| fragment.put(value.to_owned()));
        let snippet_handle = result
            .snippet
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(|value| fragment.put(value.to_owned()));
        let result_fragment = entity! { _ @
            metadata::tag: &web_schema::kind_result,
            web_schema::url: url_handle,
            web_schema::title?: title_handle,
            web_schema::snippet?: snippet_handle,
        };
        result_ids.push(
            result_fragment
                .root()
                .ok_or_else(|| anyhow!("Web result fragment has no intrinsic root"))?,
        );
        fragment += result_fragment;
    }
    fragment += entity! { _ @
        metadata::tag: &web_schema::kind_search,
        web_schema::query: query_handle,
        web_schema::provider: provider_name(provider),
        metadata::created_at: observed_at,
        web_schema::result*: result_ids,
    };
    Ok(fragment)
}

fn fetch_fragment(
    provider: Provider,
    url: &str,
    content: &str,
    observed_at: Inline<NsTAIInterval>,
) -> Fragment {
    let mut fragment = Fragment::empty();
    let url = fragment.put(url.to_owned());
    let content = fragment.put(content.to_owned());
    fragment += entity! { _ @
        metadata::tag: &web_schema::kind_fetch,
        web_schema::provider: provider_name(provider),
        metadata::created_at: observed_at,
        web_schema::url: url,
        web_schema::content: content,
    };
    fragment
}

// --- Tavily ---

#[derive(Deserialize)]
struct TavilySearchResponse {
    results: Vec<TavilyResult>,
}

#[derive(Deserialize)]
struct TavilyResult {
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: String,
}

fn tavily_search(
    client: &Client,
    base: &str,
    api_key: &str,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResult>> {
    let resp: TavilySearchResponse = client
        .post(format!("{}/{}", base.trim_end_matches('/'), "search"))
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {api_key}"))
        .json(&json!({
            "query": query,
            "search_depth": "basic",
            "max_results": max_results,
            "include_answer": false,
            "include_raw_content": false,
        }))
        .send()
        .context("tavily search request")?
        .error_for_status()
        .context("tavily search status")?
        .json()
        .context("tavily search json")?;

    Ok(resp
        .results
        .into_iter()
        .map(|r| SearchResult {
            url: r.url,
            title: Some(r.title).filter(|s| !s.is_empty()),
            snippet: Some(r.content).filter(|s| !s.is_empty()),
        })
        .collect())
}

#[derive(Deserialize)]
struct TavilyExtractResponse {
    results: Vec<TavilyExtractResult>,
}

#[derive(Deserialize)]
struct TavilyExtractResult {
    #[allow(dead_code)]
    url: String,
    #[serde(default)]
    raw_content: String,
    #[serde(default)]
    content: String,
}

fn tavily_extract(client: &Client, base: &str, api_key: &str, url: &str) -> Result<String> {
    let resp: TavilyExtractResponse = client
        .post(format!("{}/{}", base.trim_end_matches('/'), "extract"))
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {api_key}"))
        .json(&json!({
            "urls": [url],
            "extract_depth": "basic",
            "format": "markdown",
        }))
        .send()
        .context("tavily extract request")?
        .error_for_status()
        .context("tavily extract status")?
        .json()
        .context("tavily extract json")?;

    let Some(first) = resp.results.into_iter().next() else {
        bail!("tavily extract returned no results");
    };
    let text = if !first.raw_content.is_empty() {
        first.raw_content
    } else {
        first.content
    };
    Ok(text)
}

// --- Exa ---

#[derive(Deserialize)]
struct ExaSearchResponse {
    results: Vec<ExaResult>,
}

#[derive(Deserialize)]
struct ExaResult {
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
}

fn exa_search(
    client: &Client,
    base: &str,
    api_key: &str,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResult>> {
    let resp: ExaSearchResponse = client
        .post(format!("{}/{}", base.trim_end_matches('/'), "search"))
        .header(CONTENT_TYPE, "application/json")
        .header("x-api-key", api_key)
        .json(&json!({
            "query": query,
            "numResults": max_results,
            "text": false,
        }))
        .send()
        .context("exa search request")?
        .error_for_status()
        .context("exa search status")?
        .json()
        .context("exa search json")?;

    Ok(resp
        .results
        .into_iter()
        .map(|r| SearchResult {
            url: r.url,
            title: Some(r.title).filter(|s| !s.is_empty()),
            snippet: Some(r.text).filter(|s| !s.is_empty()),
        })
        .collect())
}

#[derive(Deserialize)]
struct ExaContentsResponse {
    results: Vec<ExaContentsResult>,
}

#[derive(Deserialize)]
struct ExaContentsResult {
    #[allow(dead_code)]
    url: String,
    #[serde(default)]
    text: String,
}

fn exa_contents(
    client: &Client,
    base: &str,
    api_key: &str,
    url: &str,
    max_characters: usize,
) -> Result<String> {
    let resp: ExaContentsResponse = client
        .post(format!("{}/{}", base.trim_end_matches('/'), "contents"))
        .header(CONTENT_TYPE, "application/json")
        .header("x-api-key", api_key)
        .json(&json!({
            "urls": [url],
            "text": {
                "maxCharacters": max_characters,
                "includeHtmlTags": false,
            },
        }))
        .send()
        .context("exa contents request")?
        .error_for_status()
        .context("exa contents status")?
        .json()
        .context("exa contents json")?;

    let Some(first) = resp.results.into_iter().next() else {
        bail!("exa contents returned no results");
    };
    Ok(first.text)
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use hifitime::Epoch;

    use super::*;
    use crate::storage::{initialize_signer, open_pile_strict_as};
    use crate::web::cli::Cli;
    use clap::CommandFactory;

    fn id(byte: u8) -> Id {
        Id::new([byte; 16]).unwrap()
    }

    fn config_fragment(
        id: Id,
        predecessor: Option<Id>,
        tavily: Option<Id>,
        exa: Option<Id>,
    ) -> Fragment {
        entity! { ExclusiveId::force_ref(&id) @
            metadata::tag: &KIND_LIVE_RECORD,
            metadata::tag: &KIND_CONFIG_ID,
            metadata::supersedes?: predecessor,
            playground_config::tavily_secret_version?: tavily,
            playground_config::exa_secret_version?: exa,
        }
    }

    #[test]
    fn cli_exposes_one_fixed_collection_without_legacy_coordinates() {
        let command = Cli::command();
        command.clone().debug_assert();
        let arguments = command
            .get_arguments()
            .map(|argument| argument.get_id().as_str().to_owned())
            .collect::<std::collections::BTreeSet<_>>();
        assert!(arguments.contains("key"));
        assert!(!arguments.contains("secrets_identity"));
        assert!(!arguments.contains("branch_id"));
        assert!(!arguments.contains("scope"));
    }

    #[test]
    fn explicit_provider_override_does_not_require_profiles_or_a_pile() {
        let missing = PathBuf::from("/definitely/not/a/web-test.pile");
        let keys = Web::new(missing, None)
            .with_api_keys(ApiKeys {
                tavily: Some("explicit-tavily-key".into()),
                exa: None,
            })
            .resolve_keys(Provider::Tavily)
            .unwrap();
        assert_eq!(keys.tavily.as_deref(), Some("explicit-tavily-key"));
        assert!(keys.exa.is_none());
    }

    #[test]
    fn web_credential_projection_uses_opaque_ids_and_the_current_frontier() {
        let old = id(0x91);
        let current = id(0x92);
        let old_tavily = id(0x93);
        let current_tavily = id(0x94);
        let current_exa = id(0x95);
        let mut fragment = config_fragment(old, None, Some(old_tavily), None);
        fragment += config_fragment(current, Some(old), Some(current_tavily), Some(current_exa));

        let projected = web_secret_versions(fragment.facts()).unwrap();
        assert_eq!(projected.tavily, BTreeSet::from([current_tavily]));
        assert_eq!(projected.exa, BTreeSet::from([current_exa]));
    }

    #[test]
    fn repeated_credential_values_are_alternatives_not_a_cardinality_error() {
        let config = id(0xa1);
        let first = id(0xa2);
        let second = id(0xa3);
        let mut fragment = config_fragment(config, None, Some(first), None);
        fragment += entity! { ExclusiveId::force_ref(&config) @
            playground_config::tavily_secret_version: &second,
        };

        let projected = web_secret_versions(fragment.facts()).unwrap();
        assert_eq!(projected.tavily, BTreeSet::from([first, second]));
    }

    #[test]
    fn divergent_web_credential_frontiers_remain_visible() {
        let mut fragment = config_fragment(id(0xb1), None, Some(id(0xb2)), None);
        fragment += config_fragment(id(0xb3), None, Some(id(0xb4)), None);

        assert!(web_secret_versions(fragment.facts())
            .unwrap_err()
            .to_string()
            .contains("forked"));
    }

    #[test]
    fn search_fragment_composes_results_into_one_commit_payload() {
        let fragment = search_fragment(
            Provider::Tavily,
            "canonical collections",
            &[
                SearchResult {
                    url: "https://one.test".to_owned(),
                    title: Some("one".to_owned()),
                    snippet: None,
                },
                SearchResult {
                    url: "https://two.test".to_owned(),
                    title: None,
                    snippet: Some("two".to_owned()),
                },
            ],
            clock::point(Epoch::from_unix_seconds(1.0)).unwrap(),
        )
        .unwrap();

        let facts = fragment.facts();
        let result_entities = find!(
            (entity: Id),
            pattern!(facts, [{ ?entity @ metadata::tag: web_schema::kind_result }])
        )
        .collect::<Vec<_>>();
        let searches = find!(
            (entity: Id, result: Id),
            pattern!(facts, [{
                ?entity @
                metadata::tag: web_schema::kind_search,
                web_schema::result: ?result,
            }])
        )
        .collect::<Vec<_>>();
        assert_eq!(result_entities.len(), 2);
        assert_eq!(searches.len(), 2);
        assert_eq!(
            searches
                .iter()
                .map(|(entity, _)| *entity)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            1
        );
    }

    #[test]
    fn storage_publishes_directly_to_the_native_web_collection() {
        let directory = tempfile::tempdir().unwrap();
        let pile_path = directory.path().join("web.pile");
        let key_path = directory.path().join("web.key");
        File::create(&pile_path).unwrap();
        initialize_signer(&pile_path, Some(&key_path)).unwrap();

        WebStorage {
            storage: &crate::storage::Storage::new(pile_path.clone(), Some(key_path.clone())),
        }
        .store(
            fetch_fragment(
                Provider::Exa,
                "https://example.test",
                "body",
                clock::point(Epoch::from_unix_seconds(1.0)).unwrap(),
            ),
            "test Web observation",
        )
        .unwrap();

        let signer = load_signer(&pile_path, Some(&key_path)).unwrap();
        let mut pile = open_pile_strict_as(&pile_path, signer.verifying_key()).unwrap();
        let source =
            crate::collection_names::open(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key())
                .unwrap();
        let collection_succinct = pile.attach(source, simple_to_succinct()).unwrap();
        let collection_rank9 = pile
            .attach(source, raw_to_rank9(collection_succinct))
            .unwrap();
        // Maintenance moved to the reader, so prepare the projection here and
        // then observe exactly what publication wrote.
        let store_snapshot = pollster::block_on(async {
            drop(
                pile.maintain_attached(collection_succinct, &signer)
                    .await
                    .unwrap(),
            );
            pile.maintain_attached(collection_rank9, &signer).await
        })
        .unwrap();
        let facts = store_snapshot.read_facts(collection_rank9).unwrap();
        assert_eq!(
            find!(
                (entity: Id),
                pattern!(&facts, [{ ?entity @ metadata::tag: web_schema::kind_fetch }])
            )
            .count(),
            1
        );
        pile.close().unwrap();
    }

    #[test]
    fn typed_web_observations_and_credentials_separate_signing_from_delivery_key() -> Result<()> {
        use crate::storage::{open_pile_strict, Author, Storage};
        use triblespace::core::{
            collection::AdmissionPolicy, repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44,
            signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let pile_path = dir.path().join("web.pile");
        File::create(&pile_path)?;
        let owner_path = dir.path().join("owner.key");
        initialize_signer(&pile_path, Some(&owner_path))?;
        let owner = load_signer(&pile_path, Some(&owner_path))?;
        let (vault, version) = {
            let mut store = open_pile_strict(&pile_path)?;
            let vault = secret_storage::SecretsCollection::register(
                &mut store,
                crate::collection_names::require_name(crate::secrets::DEFAULT_SCOPE_ID),
                crate::collection_names::private_policy(owner.verifying_key()).with_capability(
                    crate::secrets::key_delivery_definition(),
                    AdmissionPolicy::direct(owner.verifying_key()),
                ),
            )?;
            let version = secret_storage::add_secret(
                &mut store,
                &owner,
                vault,
                "tavily",
                b"tavily-secret-value",
                clock::point_now()?,
            )?;
            store.close()?;
            (vault.handle(), version)
        };

        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let base = Storage::new(pile_path.clone(), Some(key.clone()));
        let (web_root, profiles_root) = base.with_authored(|writer, _| {
            let crate::storage::NodeKey::Keyed(node) = writer.key() else {
                unreachable!();
            };
            let web = Storage::register_keyed_private(
                writer.store(),
                DEFAULT_SCOPE_ID,
                node.public_key(),
            )?
            .handle();
            let profiles = Storage::register_keyed_private(
                writer.store(),
                PROFILES_SCOPE_ID,
                node.public_key(),
            )?
            .handle();
            Ok((web, profiles))
        })?;
        let selected = base.with_collections(
            [
                (DEFAULT_SCOPE_ID, web_root),
                (PROFILES_SCOPE_ID, profiles_root),
                (crate::secrets::DEFAULT_SCOPE_ID, vault),
            ]
            .into(),
        );

        let web_storage = WebStorage { storage: &selected };
        let empty = web_storage.open_web_secrets()?;
        assert!(empty.tavily.is_none() && empty.exa.is_none());

        web_storage.store(
            fetch_fragment(
                Provider::Exa,
                "https://typed.example.test",
                "typed body",
                clock::point(Epoch::from_unix_seconds(2.0))?,
            ),
            "typed Web observation",
        )?;

        let reopened = Storage::new(pile_path.clone(), Some(key.clone())).with_collections(
            [
                (DEFAULT_SCOPE_ID, web_root),
                (PROFILES_SCOPE_ID, profiles_root),
                (crate::secrets::DEFAULT_SCOPE_ID, vault),
            ]
            .into(),
        );
        reopened.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = reopened.open_collection_read_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let (_, rank9) = crate::storage::attach_fact_indexes(writer.store(), source)?;
            let reader =
                crate::storage::AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            let facts = crate::storage::acquire_facts(&reader, rank9)?;
            assert_eq!(
                find!(
                    (entity: Id),
                    pattern!(&facts, [{ ?entity @ metadata::tag: web_schema::kind_fetch }])
                )
                .count(),
                1
            );
            let commits = writer.store().snapshot()?.keyed_commits(web_root)?;
            assert_eq!(commits.len(), 1);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;

        let other_dir = tempfile::tempdir()?;
        let other_key = other_dir.path().join("other.key");
        signing_key_file::init_typed(&other_key, SCHEME_ML_DSA_44)?;
        let outsider = Storage::new(pile_path.clone(), Some(other_key))
            .with_collections([(DEFAULT_SCOPE_ID, web_root)].into());
        assert!(WebStorage { storage: &outsider }
            .store(
                fetch_fragment(
                    Provider::Exa,
                    "https://denied.example.test",
                    "denied",
                    clock::point(Epoch::from_unix_seconds(3.0))?,
                ),
                "denied Web observation",
            )
            .is_err());

        // Bind a wrapped Tavily version in keyed Profiles. Without a retained
        // delivery key, opening refuses; once retained, opening succeeds while
        // Web writes still sign with the active ML-DSA-44 key.
        reopened.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let profiles = reopened.open_collection_write_as(
                writer.store(),
                PROFILES_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer.commit(
                profiles,
                config_fragment(id(0xc1), None, Some(version), None),
            )?;
            writer.ensure_downstream(profiles)
        })?;
        let error = WebStorage { storage: &reopened }
            .open_web_secrets()
            .err()
            .context("unexpected credential decryption without a delivery key")?;
        assert!(error.to_string().contains("delivery key"), "{error:#}");

        std::fs::rename(
            owner_path,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        let switched = Storage::new(pile_path, Some(key)).with_collections(
            [
                (DEFAULT_SCOPE_ID, web_root),
                (PROFILES_SCOPE_ID, profiles_root),
                (crate::secrets::DEFAULT_SCOPE_ID, vault),
            ]
            .into(),
        );
        let opened = WebStorage { storage: &switched }.open_web_secrets()?;
        assert_eq!(opened.tavily.as_deref(), Some("tavily-secret-value"));
        assert!(opened.exa.is_none());
        WebStorage { storage: &switched }.store(
            fetch_fragment(
                Provider::Tavily,
                "https://switched.example.test",
                "switched body",
                clock::point(Epoch::from_unix_seconds(4.0))?,
            ),
            "switched Web observation",
        )?;
        switched.with_authored(|writer, _| {
            let commits = writer.store().snapshot()?.keyed_commits(web_root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;

        // An unattached absent/malformed keyed foundation in Profiles causes
        // strict credential resolution to refuse with IncompleteAttachedRead.
        switched.with_authored(|writer, _| {
            use crate::storage::NodeKey;
            use triblespace::core::blob::Blob;
            use triblespace::core::collection::{
                empty_metadata_handle, CollectionData, KeyedCommit,
            };
            use triblespace::core::repo::KeyedCommitStore;
            use triblespace::core::signing::{SigningPublicKey, SigningSignature};
            use triblespace::prelude::blobencodings::RawBytes;
            let NodeKey::Keyed(node) = writer.key() else {
                unreachable!();
            };
            let signer = node.signer();
            let absent: CollectionData = Inline::new([0x5a; 32]);
            let malformed_blob = writer
                .store()
                .put::<RawBytes, _>(Blob::<RawBytes>::new(anybytes::Bytes::from_source(
                    b"not a valid simple archive".to_vec(),
                )))
                .map_err(|e| anyhow!("put malformed blob: {e:?}"))?;
            let malformed: CollectionData = Inline::new(malformed_blob.raw);
            for data in [absent, malformed] {
                let (record, pub_blob, sig_blob) =
                    KeyedCommit::sign(signer, profiles_root, data, empty_metadata_handle())?;
                writer
                    .store()
                    .put::<SigningPublicKey, _>(pub_blob)
                    .map_err(|e| anyhow!("put pubkey: {e:?}"))?;
                writer
                    .store()
                    .put::<SigningSignature, _>(sig_blob)
                    .map_err(|e| anyhow!("put sig: {e:?}"))?;
                writer
                    .store()
                    .insert_keyed_commit(&record)
                    .map_err(|e| anyhow!("insert keyed commit: {e:?}"))?;
            }
            Ok(())
        })?;
        let strict_err = WebStorage { storage: &switched }
            .open_web_secrets()
            .err()
            .context("strict Profiles credential read must refuse unread foundations")?;
        assert!(
            strict_err
                .chain()
                .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
            "{strict_err:#}"
        );
        Ok(())
    }
}
