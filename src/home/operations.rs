//! Home operations: resolve the bridge, read it live, send one change, and
//! record that change. No argv, no output formatting.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::*;
use zeroize::Zeroizing;

use super::bridge::{self, Bridge, BridgeConfig, Change, Discovered, Group, Light, Scene};
use super::tls::{self, Fingerprint, Transport, Trust};
use crate::schemas::home::{home, Sha256, DEFAULT_SCOPE_ID, KIND_ACTION, KIND_BRIDGE};
use crate::storage::{AcquiringReader, Authored, Commit, FactArchive, Noted, Storage};

type TextHandle = Inline<Handle<UTF8String>>;
type CertificateHash = Inline<inlineencodings::Hash<Sha256>>;

/// How Home finds bridges: each one is offered to the callback as it
/// answers, until the callback takes one or the wait runs out.
pub type Discovery =
    Arc<dyn Fn(Duration, &mut dyn FnMut(&Discovered) -> bool) -> Result<()> + Send + Sync>;

/// The longest a connection searches for its bridge. The search ends at the
/// first bridge presenting the pinned certificate, normally well within it.
pub const DISCOVERY_WAIT: Duration = Duration::from_secs(2);

/// The longest one candidate may take to connect, finish its handshake and
/// answer while searching, so a peer that accepts and never speaks cannot
/// hold the search. Requests to the chosen bridge keep the normal timeout.
pub const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(1);

/// Configured Home operations. The bridge is the one the pile's binding pins,
/// found through mDNS, unless a trusted caller overrides its address,
/// username source or certificate pin.
#[derive(Clone)]
pub struct Home {
    storage: Storage,
    address: Option<String>,
    secret: Option<Id>,
    username: Option<Zeroizing<String>>,
    pin: Option<Fingerprint>,
    insecure_tls: bool,
    discovery: Discovery,
}

impl std::fmt::Debug for Home {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Home")
            .field("address", &self.address)
            .field("secret", &self.secret)
            .field("username", &self.username.as_ref().map(|_| "<redacted>"))
            .field("pin", &self.pin)
            .field("insecure_tls", &self.insecure_tls)
            .finish_non_exhaustive()
    }
}

/// The bridge bindings in the pile: the current revisions and what they name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindingStatus {
    pub heads: BTreeSet<Id>,
    pub bridge_ids: BTreeSet<String>,
    pub secrets: BTreeSet<Id>,
    /// Certificate pins. A binding made before Home pinned certificates has
    /// none; it still names its bridge, but no connection trusts it.
    pub pins: BTreeSet<Fingerprint>,
}

impl BindingStatus {
    /// A settled binding, never an arbitrary winner among concurrent ones.
    pub fn selected(&self) -> Result<Binding> {
        if self.heads.is_empty() {
            bail!("no Hue bridge is bound; run `home discover`, then `home bridge set SECRET ADDRESS`");
        }
        if self.heads.len() != 1
            || self.bridge_ids.len() != 1
            || self.secrets.len() != 1
            || self.pins.len() > 1
        {
            bail!("the Hue bridge binding is unsettled; inspect `home bridge` and rebind with `home bridge set`");
        }
        Ok(Binding {
            revision: *self.heads.first().expect("one head"),
            bridge_id: self.bridge_ids.first().expect("one id").clone(),
            secret: *self.secrets.first().expect("one secret"),
            pin: self.pins.first().copied(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub revision: Id,
    pub bridge_id: String,
    pub secret: Id,
    /// The bridge's certificate; `None` only for a binding made before Home
    /// pinned certificates.
    pub pin: Option<Fingerprint>,
}

/// What a light-changing command asks for, before names are resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    On {
        bri: Option<u8>,
    },
    Off,
    Dim {
        percent: u8,
    },
    Scene {
        name: String,
    },
    /// Breathe the lights for about fifteen seconds and return them to
    /// their state: a signal, not a change.
    Alert,
}

impl Request {
    /// Check ranges before any credential or network is touched.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::On { bri: Some(bri) } if !(1..=bridge::MAX_BRI).contains(bri) => {
                bail!("brightness must be 1..={}", bridge::MAX_BRI)
            }
            Self::Dim { percent } if !(1..=100).contains(percent) => {
                bail!("percent must be 1..=100 (use off to turn a room off)")
            }
            Self::Scene { name } if name.trim().is_empty() => bail!("scene name is empty"),
            _ => Ok(()),
        }
    }
}

/// One change sent to the bridge and its answer.
#[derive(Clone, Debug)]
pub struct ActionReport {
    pub bridge_id: Option<String>,
    pub target: String,
    pub group: Group,
    pub scene: Option<Scene>,
    pub body: Value,
    pub response: Value,
    pub errors: Vec<String>,
}

impl ActionReport {
    /// Every entry of the answer was an error: nothing changed.
    pub fn refused(&self) -> bool {
        let entries = self.response.as_array().map_or(0, Vec::len);
        !self.errors.is_empty() && self.errors.len() >= entries
    }
}

#[derive(Clone, Debug)]
pub struct RoomsView {
    pub rooms: Vec<Group>,
}

#[derive(Clone, Debug)]
pub struct LightsView {
    pub room: Option<Group>,
    /// Each light with the name of the Room it is in, if any.
    pub lights: Vec<(Light, Option<String>)>,
}

#[derive(Clone, Debug)]
pub struct ScenesView {
    pub room: Option<Group>,
    /// Each scene with the name of the group it is bound to, if any.
    pub scenes: Vec<(Scene, Option<String>)>,
}

/// A connection resolved for one command.
struct Connection {
    bridge: Bridge,
    bridge_id: Option<String>,
    base: String,
}

impl Home {
    pub fn new(pile: std::path::PathBuf, key: Option<std::path::PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }

    pub fn with_storage(storage: Storage) -> Self {
        Self {
            storage,
            address: None,
            secret: None,
            username: None,
            pin: None,
            insecure_tls: false,
            discovery: Arc::new(bridge::discover_mdns_until),
        }
    }

    /// Reach the bridge at this address instead of finding it through mDNS.
    pub fn with_address(mut self, address: impl Into<String>) -> Self {
        self.address = Some(address.into());
        self
    }

    /// Open this exact Secrets version for the username instead of the bound one.
    pub fn with_secret(mut self, secret: Id) -> Self {
        self.secret = Some(secret);
        self
    }

    /// Trusted Rust injection of the username itself (tests, launchers).
    pub fn with_username(mut self, username: impl Into<String>) -> Self {
        self.username = Some(Zeroizing::new(username.into()));
        self
    }

    /// Accept only the certificate with this SHA-256, in place of the bound
    /// pin. Binding with a pin refuses a bridge presenting any other.
    pub fn with_pin(mut self, pin: Fingerprint) -> Self {
        self.pin = Some(pin);
        self
    }

    /// Connect without a pin, accepting whatever certificate the bridge
    /// presents. A pin, explicit or bound, still wins.
    pub fn with_insecure_tls(mut self) -> Self {
        self.insecure_tls = true;
        self
    }

    /// Trusted Rust injection of how bridges are found (tests).
    pub fn with_discovery(
        mut self,
        discovery: impl Fn(Duration, &mut dyn FnMut(&Discovered) -> bool) -> Result<()>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.discovery = Arc::new(discovery);
        self
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Bridges answering mDNS on the local network, or, with `cloud`, those
    /// Signify's discovery service knows for this network.
    pub fn discover(cloud: bool, wait: Duration) -> Result<Vec<Discovered>> {
        if cloud {
            bridge::discover_cloud(bridge::CLOUD_DISCOVERY)
        } else {
            bridge::discover_mdns(wait)
        }
    }

    /// The bridge at `address`, as it answers its unauthenticated
    /// `/api/config`, with the fingerprint of the certificate it presented.
    /// Nothing is verified, opened or written: this is how a pin is learned.
    pub fn probe(address: &str) -> Result<BridgeConfig> {
        bridge::public_config(&Transport::new(Trust::Observe)?, &tls::base_url(address)?)
    }

    /// Metadata only: this does not open a Secrets version. Read over what
    /// is here: a newer binding held in a foundation that could not be loaded
    /// would be missed, so the notes name each such foundation. Binding and
    /// connecting read the binding completely.
    pub fn bridge_status(&self) -> Result<Noted<BindingStatus>> {
        self.storage.with_authored(|writer, runtime| {
            let mut notes = Vec::new();
            let (facts, reader) = observe(&self.storage, writer, runtime, Some(&mut notes))?;
            Ok(Noted {
                value: binding_status(&facts, &reader)
                    .map_err(|error| crate::storage::with_unread_notes(error, &notes))?,
                notes,
            })
        })
    }

    /// Bind a bridge with the username in Secrets version `secret`: the one
    /// at `address`, pinned to the certificate it presents (or to
    /// [`Home::with_pin`]), or, with a pin and no address, the one mDNS finds
    /// presenting that certificate. The binding records no address; every
    /// connection finds the bridge again by its certificate. The bridge's id
    /// comes from its own public configuration, and the username is proven
    /// with one authenticated read, over a connection pinned to that
    /// certificate, before anything is written. Only GET requests reach the
    /// bridge.
    ///
    /// Without a pin, the first certificate seen is trusted, but a bridge
    /// already bound under the same id that now presents a different
    /// certificate is refused before its username is opened: a changed
    /// certificate is accepted only when named explicitly.
    pub fn bridge_set(&self, address: Option<&str>, secret: Id) -> Result<Binding> {
        let (base, config) = match (address, self.pin) {
            (Some(address), pin) => {
                let base = tls::base_url(address)?;
                let trust = pin.map_or(Trust::Observe, Trust::Pin);
                let config = bridge::public_config(&Transport::new(trust)?, &base)?;
                (base, config)
            }
            (None, Some(pin)) => self.find(pin)?,
            (None, None) => bail!(
                "binding a bridge without its ADDRESS needs its certificate: pass --pin SHA256 \
                 (`home discover` lists bridges, `home bridge probe ADDRESS` shows a \
                 certificate), or give the ADDRESS to trust the certificate presented there"
            ),
        };
        let certificate = config.certificate;
        self.storage.scope(|storage| {
            let earlier = storage.with_authored(|writer, runtime| {
                let (facts, reader) = observe(storage, writer, runtime, None)?;
                binding_status(&facts, &reader)
            })?;
            if self.pin.is_none()
                && earlier.bridge_ids.contains(&config.bridge_id)
                && !earlier.pins.is_empty()
                && !earlier.pins.contains(&certificate)
            {
                bail!(
                    "bridge {} now presents a certificate with SHA-256 {certificate}, but it \
                     was bound with {}; if its certificate really changed, rebind with \
                     `home bridge set SECRET --pin {certificate}`",
                    config.bridge_id,
                    earlier
                        .pins
                        .iter()
                        .map(Fingerprint::to_string)
                        .collect::<Vec<_>>()
                        .join(" or ")
                );
            }
            let username = open_username(storage, secret)?;
            Bridge::new(base.clone(), username, Trust::Pin(certificate))?
                .get("config")
                .context("prove the username with the bridge")?;
            storage.with_authored(|writer, runtime| {
                let (facts, reader) = observe(storage, writer, runtime, None)?;
                let status = binding_status(&facts, &reader)?;
                if let Ok(current) = status.selected() {
                    if current.bridge_id == config.bridge_id
                        && current.secret == secret
                        && current.pin == Some(certificate)
                    {
                        return Ok(current);
                    }
                }
                let fragment =
                    binding_fragment(&config.bridge_id, secret, certificate, status.heads);
                let revision = fragment.root().expect("binding has one intrinsic root");
                commit(storage, writer, runtime, fragment)?;
                Ok(Binding {
                    revision,
                    bridge_id: config.bridge_id.clone(),
                    secret,
                    pin: Some(certificate),
                })
            })
        })
    }

    /// The first bridge discovery offers that presents `pin`, with its
    /// public configuration. A bridge presenting any other certificate, or
    /// not answering, is passed over; no username is sent while searching.
    fn find(&self, pin: Fingerprint) -> Result<(String, BridgeConfig)> {
        let mut found = None;
        let mut passed = Vec::new();
        (self.discovery)(DISCOVERY_WAIT, &mut |candidate| {
            let address = match candidate.port {
                Some(port) => format!("{}:{port}", candidate.address),
                None => candidate.address.clone(),
            };
            let reached = tls::base_url(&address).and_then(|base| {
                let transport = Transport::with_timeout(Trust::Pin(pin), CANDIDATE_TIMEOUT)?;
                let config = bridge::public_config(&transport, &base)?;
                Ok((base, config))
            });
            match reached {
                Ok(reached) => {
                    found = Some(reached);
                    true
                }
                Err(error) => {
                    passed.push(format!("{address}: {error:#}"));
                    false
                }
            }
        })
        .context("discover Hue bridges over mDNS")?;
        found.ok_or_else(|| {
            let seen = if passed.is_empty() {
                "no Hue bridge answered".to_owned()
            } else {
                format!("passed over {}", passed.join("; "))
            };
            anyhow!(
                "no Hue bridge found through mDNS within {DISCOVERY_WAIT:?} presents the \
                 certificate {pin} ({seen}); pass --bridge ADDRESS to reach it directly"
            )
        })
    }

    fn connect(&self) -> Result<Connection> {
        if let (Some(address), Some(username)) = (&self.address, &self.username) {
            let trust = trust(self.pin, None, self.insecure_tls)?;
            let base = tls::base_url(address)?;
            return Ok(Connection {
                bridge: Bridge::new(base.clone(), username.clone(), trust)?,
                bridge_id: None,
                base,
            });
        }
        let (binding, trust, username) = self.storage.scope(|storage| {
            let binding =
                if self.address.is_some() && (self.secret.is_some() || self.username.is_some()) {
                    None
                } else {
                    Some(storage.with_authored(|writer, runtime| {
                        let (facts, reader) = observe(storage, writer, runtime, None)?;
                        binding_status(&facts, &reader)?.selected()
                    })?)
                };
            // Decided before the username is opened, and so before it can
            // travel anywhere.
            let trust = trust(self.pin, binding.as_ref(), self.insecure_tls)?;
            if self.address.is_none() && trust == Trust::Observe {
                bail!(
                    "an unpinned binding cannot be found through mDNS, which would trust any \
                     bridge: pass --bridge ADDRESS, or rebind with `home bridge set SECRET ADDRESS`"
                );
            }
            let username = match (&self.username, self.secret, &binding) {
                (Some(username), _, _) => username.clone(),
                (None, Some(secret), _) => open_username(storage, secret)?,
                (None, None, Some(binding)) => open_username(storage, binding.secret)?,
                (None, None, None) => unreachable!("a binding was read"),
            };
            Ok((binding, trust, username))
        })?;
        let base = match (&self.address, trust) {
            (Some(address), _) => tls::base_url(address)?,
            (None, Trust::Pin(pin)) => self.find(pin)?.0,
            (None, Trust::Observe) => unreachable!("refused above"),
        };
        Ok(Connection {
            bridge: Bridge::new(base.clone(), username, trust)?,
            // The bound id names the bound bridge, not an overridden one.
            bridge_id: binding
                .filter(|_| self.address.is_none())
                .map(|binding| binding.bridge_id),
            base,
        })
    }

    pub fn rooms(&self) -> Result<RoomsView> {
        let connection = self.connect()?;
        Ok(RoomsView {
            rooms: connection
                .bridge
                .groups()?
                .into_iter()
                .filter(Group::is_place)
                .collect(),
        })
    }

    pub fn lights(&self, room: Option<&str>) -> Result<LightsView> {
        let connection = self.connect()?;
        let groups = connection.bridge.groups()?;
        let room = room
            .map(|query| resolve_place(&groups, query).cloned())
            .transpose()?;
        let lights = connection
            .bridge
            .lights()?
            .into_iter()
            .filter(|light| {
                room.as_ref()
                    .is_none_or(|room| room.lights.contains(&light.id))
            })
            .map(|light| {
                let place = groups
                    .iter()
                    .find(|group| group.kind == "Room" && group.lights.contains(&light.id))
                    .map(|group| group.name.clone());
                (light, place)
            })
            .collect();
        Ok(LightsView { room, lights })
    }

    pub fn scenes(&self, room: Option<&str>) -> Result<ScenesView> {
        let connection = self.connect()?;
        let groups = connection.bridge.groups()?;
        let room = room
            .map(|query| resolve_place(&groups, query).cloned())
            .transpose()?;
        let scenes = connection
            .bridge
            .scenes()?
            .into_iter()
            .filter(|scene| room.as_ref().is_none_or(|room| scene.belongs_to(room)))
            .map(|scene| {
                let owner = scene
                    .group
                    .as_ref()
                    .and_then(|id| groups.iter().find(|group| group.id == *id))
                    .map(|group| group.name.clone());
                (scene, owner)
            })
            .collect();
        Ok(ScenesView { room, scenes })
    }

    /// Resolve `room` (and a scene name) against the bridge's live state and
    /// send one PUT to the group's action. The answer is returned whatever it
    /// says; nothing is recorded here.
    pub fn change(&self, room: &str, request: &Request) -> Result<ActionReport> {
        request.validate()?;
        let connection = self.connect()?;
        let groups = connection.bridge.groups()?;
        let group = resolve_place(&groups, room)?.clone();
        let (change, scene) = match request {
            Request::On { bri } => (Change::On { bri: *bri }, None),
            Request::Off => (Change::Off, None),
            Request::Alert => (Change::Alert, None),
            Request::Dim { percent } => (
                Change::On {
                    bri: Some(bridge::percent_to_bri(*percent)),
                },
                None,
            ),
            Request::Scene { name } => {
                let scenes = connection.bridge.scenes()?;
                let scene = resolve_scene(&scenes, &group, name)?.clone();
                (
                    Change::Scene {
                        id: scene.id.clone(),
                    },
                    Some(scene),
                )
            }
        };
        let target = format!("groups/{}/action", group.id);
        let body = change.body();
        let response = connection.bridge.put(&target, &body)?;
        let errors = bridge::response_errors(&response);
        let bridge_id = match connection.bridge_id {
            Some(id) => Some(id),
            // An overridden bridge names itself; this read is unauthenticated.
            None => bridge::public_config(connection.bridge.transport(), &connection.base)
                .ok()
                .map(|config| config.bridge_id),
        };
        Ok(ActionReport {
            bridge_id,
            target,
            group,
            scene,
            body,
            response,
            errors,
        })
    }

    /// Record one sent change as an action in the `home` collection.
    pub fn record(&self, report: &ActionReport) -> Result<Id> {
        let fragment = action_fragment(report, crate::clock::point_now()?);
        let action = fragment.root().expect("action has one intrinsic root");
        self.storage.with_authored(|writer, runtime| {
            commit(&self.storage, writer, runtime, fragment)?;
            Ok(action)
        })
    }
}

/// Hue names as people type them: case and runs of whitespace do not
/// matter, and typographic apostrophes and quotes match their ASCII forms.
/// The Hue app writes `Kim’s Bedroom` with U+2019; a keyboard writes `Kim's`.
pub fn same_name(name: &str, query: &str) -> bool {
    fn fold(text: &str) -> String {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .map(|c| match c {
                '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{0060}' | '\u{00B4}' => '\'',
                '\u{201C}' | '\u{201D}' => '"',
                c => c,
            })
            .flat_map(char::to_lowercase)
            .collect()
    }
    fold(name) == fold(query)
}

/// Resolve a Room or Zone by its Hue name, case-insensitively, falling back
/// to an exact group id.
pub fn resolve_place<'a>(groups: &'a [Group], query: &str) -> Result<&'a Group> {
    let query = query.trim();
    let named: Vec<_> = groups
        .iter()
        .filter(|group| group.is_place() && same_name(&group.name, query))
        .collect();
    match named.as_slice() {
        [one] => return Ok(one),
        [] => {}
        many => bail!(
            "{} rooms or zones are named {query:?}: {}; name one by id",
            many.len(),
            many.iter()
                .map(|group| format!("{} ({})", group.id, group.kind))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
    if let Some(group) = groups.iter().find(|group| group.id == query) {
        return Ok(group);
    }
    bail!(
        "no room or zone is named {query:?}; known: {}",
        groups
            .iter()
            .filter(|group| group.is_place())
            .map(|group| format!("{:?} ({})", group.name, group.id))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Resolve a scene of `group` by name, case-insensitively, falling back to
/// an exact scene id.
pub fn resolve_scene<'a>(scenes: &'a [Scene], group: &Group, query: &str) -> Result<&'a Scene> {
    let query = query.trim();
    let own: Vec<_> = scenes
        .iter()
        .filter(|scene| scene.belongs_to(group))
        .collect();
    let named: Vec<_> = own
        .iter()
        .copied()
        .filter(|scene| same_name(&scene.name, query))
        .collect();
    match named.as_slice() {
        [one] => return Ok(one),
        [] => {}
        many => bail!(
            "{} scenes of {:?} are named {query:?}: {}; name one by id",
            many.len(),
            group.name,
            many.iter()
                .map(|scene| scene.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
    if let Some(scene) = own.iter().find(|scene| scene.id == query) {
        return Ok(scene);
    }
    bail!(
        "{:?} has no scene named {query:?}; its scenes: {}",
        group.name,
        own.iter()
            .map(|scene| format!("{:?}", scene.name))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Which certificate a connection accepts. An explicit pin wins, then the
/// binding's: the bound username is only ever sent to the bound certificate,
/// whatever address it is reached at. Without either, only an explicit
/// insecure request connects.
fn trust(pin: Option<Fingerprint>, binding: Option<&Binding>, insecure: bool) -> Result<Trust> {
    if let Some(pin) = pin.or(binding.and_then(|binding| binding.pin)) {
        return Ok(Trust::Pin(pin));
    }
    if insecure {
        return Ok(Trust::Observe);
    }
    match binding {
        Some(_) => bail!(
            "the Hue bridge binding has no certificate pin (it was bound before Home pinned \
             certificates); run `home bridge set SECRET ADDRESS` again to record one"
        ),
        None => bail!(
            "a bridge override without a binding needs the bridge's certificate: pass \
             --pin SHA256 (`home bridge probe ADDRESS` shows it), or --insecure-tls to skip \
             the check"
        ),
    }
}

fn open_username(storage: &Storage, secret: Id) -> Result<Zeroizing<String>> {
    let bytes = crate::secrets::Secrets::with_storage(storage.clone())
        .get(secret)
        .with_context(|| format!("open the Hue username Secrets version {secret:X}"))?;
    let username = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("the Hue username is not UTF-8"))?
        .trim();
    Ok(Zeroizing::new(username.to_owned()))
}

pub fn binding_fragment(
    bridge_id: &str,
    secret: Id,
    certificate: Fingerprint,
    predecessors: impl IntoIterator<Item = Id>,
) -> Fragment {
    let mut fragment = Fragment::empty();
    let bridge_id: TextHandle = fragment.put(bridge_id.to_owned());
    let certificate: CertificateHash = Inline::new(certificate.0);
    fragment += entity! { _ @
        metadata::tag: KIND_BRIDGE,
        home::bridge_id: bridge_id,
        home::username_secret: secret,
        home::certificate_sha256: certificate,
        metadata::supersedes*: predecessors,
    };
    fragment
}

pub fn action_fragment(
    report: &ActionReport,
    at: Inline<inlineencodings::NsTAIInterval>,
) -> Fragment {
    let mut fragment = Fragment::empty();
    let bridge_id: Option<TextHandle> =
        report.bridge_id.as_ref().map(|id| fragment.put(id.clone()));
    let target: TextHandle = fragment.put(report.target.clone());
    let target_name: TextHandle = fragment.put(report.group.name.clone());
    let request: TextHandle = fragment.put(report.body.to_string());
    let response: TextHandle = fragment.put(report.response.to_string());
    fragment += entity! { _ @
        metadata::tag: KIND_ACTION,
        home::bridge_id?: bridge_id,
        home::target: target,
        home::target_name: target_name,
        home::request: request,
        home::response: response,
        metadata::created_at: at,
    };
    fragment
}

fn read_text<R: BlobStoreGet + ?Sized>(
    reader: &R,
    handle: TextHandle,
    what: &str,
) -> Result<String> {
    let text: anybytes::View<str> = reader
        .get(handle)
        .with_context(|| format!("read Home {what}"))?;
    Ok(text.to_string())
}

/// The current binding revisions. Facts this reader does not model are
/// ignored; a text it cannot read fails the read.
pub fn binding_status<P, R>(facts: &P, reader: &R) -> Result<BindingStatus>
where
    P: TriblePattern,
    R: BlobStoreGet + ?Sized,
{
    let candidates = find!(revision: Id, pattern!(facts, [{
        ?revision @ metadata::tag: KIND_BRIDGE,
    }]));
    let heads = latest(facts, metadata::supersedes.id(), candidates);
    let mut status = BindingStatus {
        heads: heads.clone(),
        ..BindingStatus::default()
    };
    for head in heads {
        for handle in find!(h: TextHandle, pattern!(facts, [{ head @ home::bridge_id: ?h }])) {
            status
                .bridge_ids
                .insert(read_text(reader, handle, "bridge id")?);
        }
        status
            .secrets
            .extend(find!(s: Id, pattern!(facts, [{ head @ home::username_secret: ?s }])));
        status.pins.extend(
            find!(h: CertificateHash, pattern!(facts, [{ head @ home::certificate_sha256: ?h }]))
                .map(|hash| Fingerprint(hash.raw)),
        );
    }
    Ok(status)
}

/// Freeze the Home Rank9 projection without read-side upkeep.
///
/// With `notes`, the read answers over what is here and names the
/// foundations it could not load there; without, it refuses an incomplete
/// read: a pin check, a rebinding and a connection decide on the binding.
fn observe(
    storage: &Storage,
    writer: &mut Authored<'_>,
    runtime: &Arc<tokio::runtime::Runtime>,
    notes: Option<&mut Vec<String>>,
) -> Result<(
    FactArchive,
    AcquiringReader<crate::storage::FacultySnapshot>,
)> {
    let node = writer.key().id();
    let source =
        storage.open_collection_read_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
    let (_succinct, rank9) = crate::storage::attach_fact_indexes(writer.store(), source)?;
    let snapshot = AcquiringReader::new(
        writer.store().snapshot().context("freeze Home snapshot")?,
        Arc::clone(runtime),
    );
    let facts = match notes {
        Some(notes) => crate::storage::acquire_facts_noted(&snapshot, rank9, "Home", notes),
        None => crate::storage::acquire_facts(&snapshot, rank9),
    }
    .context("read Home Rank9 collection")?;
    Ok((facts, snapshot))
}

fn commit(
    storage: &Storage,
    writer: &mut Authored<'_>,
    runtime: &Arc<tokio::runtime::Runtime>,
    fragment: Fragment,
) -> Result<Commit> {
    let node = writer.key().id();
    let collection =
        storage.open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
    let commit = writer
        .commit_command(collection, fragment, "Home", "home bridge", runtime)
        .context("commit Home record")?;
    writer
        .ensure_downstream(collection)
        .context("Home facts were committed, but ensuring their derived views failed")?;
    Ok(commit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::id::ExclusiveId;

    /// A foundation of the Home collection is stranded on another host: the
    /// binding status answers over what is here and names it, while a
    /// connection, which selects the bridge, its pin and its username from
    /// the binding, refuses the incomplete read before reaching any bridge.
    #[test]
    fn status_reads_but_connecting_refuses_while_a_home_foundation_is_away() {
        use crate::storage::residual_fixture::{
            refuses_incomplete, storage, strand_in, unrelated_fragment,
        };
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let secret = triblespace::prelude::genid().id;
        let binding = binding_fragment("bridge-1", secret, Fingerprint([7; 32]), []);
        storage
            .with_authored(|writer, runtime| commit(&storage, writer, runtime, binding).map(drop))
            .unwrap();
        let away = strand_in(&storage, DEFAULT_SCOPE_ID, unrelated_fragment());
        let home = Home::with_storage(storage.clone());

        let status = home.bridge_status().unwrap();
        assert_eq!(status.selected().unwrap().secret, secret);
        assert!(
            status.notes.iter().any(|note| note.contains(&away)),
            "{:?}",
            status.notes
        );
        let error = home
            .rooms()
            .err()
            .expect("a connection reads the binding completely");
        assert!(refuses_incomplete(&error, &away), "{error:#}");
        storage.close().unwrap();
    }

    fn group(id: &str, name: &str, kind: &str, lights: &[&str]) -> Group {
        Group {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
            lights: lights.iter().map(|l| l.to_string()).collect(),
            any_on: false,
            all_on: false,
            bri: None,
        }
    }

    #[test]
    fn places_resolve_by_name_case_insensitively_then_by_id() {
        let groups = [
            group("1", "Guest Room", "Room", &["1"]),
            group("3", "Kim's Bedroom", "Room", &["2"]),
            group("81", "Kim's lights", "Zone", &["2"]),
            group("200", "TV", "Entertainment", &["2"]),
        ];
        assert_eq!(resolve_place(&groups, "kim's bedroom").unwrap().id, "3");
        assert_eq!(resolve_place(&groups, " KIM'S LIGHTS ").unwrap().id, "81");
        assert_eq!(resolve_place(&groups, "3").unwrap().id, "3");
        assert_eq!(resolve_place(&groups, "200").unwrap().id, "200");
        assert!(
            resolve_place(&groups, "TV").is_err(),
            "names resolve only rooms and zones"
        );
        assert!(
            resolve_place(&groups, "0").is_err(),
            "the all-lights group is never addressed"
        );
        let error = format!("{:#}", resolve_place(&groups, "kitchen").unwrap_err());
        assert!(error.contains("\"Kim's Bedroom\" (3)"), "{error}");
    }

    #[test]
    fn typographic_apostrophes_and_case_match_what_a_keyboard_types() {
        let groups = [group("3", "Kim\u{2019}s Bedroom", "Room", &["2"])];
        assert_eq!(resolve_place(&groups, "kim's bedroom").unwrap().id, "3");
        assert_eq!(
            resolve_place(&groups, "KIM\u{2019}S  BEDROOM").unwrap().id,
            "3"
        );
        assert!(same_name("Wohnzimmer Ä", "wohnzimmer ä"));
        assert!(!same_name("Kim's", "Kim's lights"));
    }

    #[test]
    fn duplicate_names_refuse_rather_than_guess() {
        let groups = [
            group("2", "Living room", "Room", &[]),
            group("9", "living ROOM", "Zone", &[]),
        ];
        let error = format!("{:#}", resolve_place(&groups, "living room").unwrap_err());
        assert!(error.contains("2 (Room), 9 (Zone)"), "{error}");
        assert_eq!(resolve_place(&groups, "9").unwrap().id, "9");
    }

    #[test]
    fn requests_are_range_checked_before_anything_else() {
        assert!(Request::On { bri: Some(0) }.validate().is_err());
        assert!(Request::On { bri: Some(255) }.validate().is_err());
        assert!(Request::On { bri: Some(254) }.validate().is_ok());
        assert!(Request::Dim { percent: 0 }.validate().is_err());
        assert!(Request::Dim { percent: 101 }.validate().is_err());
        assert!(Request::Scene { name: " ".into() }.validate().is_err());
    }

    #[test]
    fn binding_status_follows_supersession_and_refuses_a_fork() {
        let secret = Id::new([7; 16]).unwrap();
        let rotated = Id::new([8; 16]).unwrap();
        let pin = Fingerprint([1; 32]);
        let first = binding_fragment("0017", secret, pin, []);
        let first_id = first.root().unwrap();
        let second = binding_fragment("0017", rotated, pin, [first_id]);
        let second_id = second.root().unwrap();
        let mut union = first.clone();
        union += second;
        let reader = union.blobs_mut().snapshot().unwrap();
        let status = binding_status(union.facts(), &reader).unwrap();
        assert_eq!(status.heads, [second_id].into());
        assert_eq!(status.selected().unwrap().secret, rotated);
        assert!(
            find!(h: TextHandle, pattern!(union.facts(), [{ second_id @ home::address: ?h }]))
                .next()
                .is_none(),
            "a binding records no address"
        );
        assert_eq!(status.selected().unwrap().pin, Some(pin));

        union += binding_fragment("0017", Id::new([9; 16]).unwrap(), pin, [first_id]);
        let reader = union.blobs_mut().snapshot().unwrap();
        let status = binding_status(union.facts(), &reader).unwrap();
        assert_eq!(status.heads.len(), 2);
        assert!(format!("{:#}", status.selected().unwrap_err()).contains("unsettled"));
    }

    #[test]
    fn two_pins_on_one_head_are_unsettled() {
        let secret = Id::new([7; 16]).unwrap();
        let mut union = binding_fragment("0017", secret, Fingerprint([1; 32]), []);
        let head = union.root().unwrap();
        let other: CertificateHash = Inline::new([2; 32]);
        union += entity! { ExclusiveId::force_ref(&head) @ home::certificate_sha256: other };
        let reader = union.blobs_mut().snapshot().unwrap();
        let status = binding_status(union.facts(), &reader).unwrap();
        assert_eq!(status.pins.len(), 2);
        assert!(format!("{:#}", status.selected().unwrap_err()).contains("unsettled"));
    }

    #[test]
    fn a_binding_from_before_pinning_reads_but_is_not_trusted() {
        // Such a binding also names the address it was bound at, which Home
        // no longer reads: the fact is ignored, not refused.
        let secret = Id::new([7; 16]).unwrap();
        let mut fragment = Fragment::empty();
        let bridge_id: TextHandle = fragment.put("0017".to_owned());
        let address: TextHandle = fragment.put("192.0.2.1".to_owned());
        fragment += entity! { _ @
            metadata::tag: KIND_BRIDGE,
            home::bridge_id: bridge_id,
            home::address: address,
            home::username_secret: secret,
        };
        let reader = fragment.blobs_mut().snapshot().unwrap();
        let binding = binding_status(fragment.facts(), &reader)
            .unwrap()
            .selected()
            .unwrap();
        assert_eq!(binding.pin, None);
        let error = format!("{:#}", trust(None, Some(&binding), false).unwrap_err());
        assert!(error.contains("no certificate pin"), "{error}");
        assert!(error.contains("home bridge set"), "{error}");
        assert_eq!(trust(None, Some(&binding), true).unwrap(), Trust::Observe);
    }

    #[test]
    fn trust_prefers_an_explicit_pin_then_the_bound_one_and_never_defaults_to_none() {
        let bound = Fingerprint([1; 32]);
        let explicit = Fingerprint([2; 32]);
        let binding = Binding {
            revision: Id::new([3; 16]).unwrap(),
            bridge_id: "0017".into(),
            secret: Id::new([7; 16]).unwrap(),
            pin: Some(bound),
        };
        assert_eq!(
            trust(Some(explicit), Some(&binding), false).unwrap(),
            Trust::Pin(explicit)
        );
        assert_eq!(
            trust(None, Some(&binding), true).unwrap(),
            Trust::Pin(bound),
            "--insecure-tls never loosens a pin that exists"
        );
        assert_eq!(
            trust(Some(explicit), None, false).unwrap(),
            Trust::Pin(explicit)
        );
        let error = format!("{:#}", trust(None, None, false).unwrap_err());
        assert!(
            error.contains("--pin") && error.contains("--insecure-tls"),
            "{error}"
        );
        assert_eq!(trust(None, None, true).unwrap(), Trust::Observe);
    }

    #[test]
    fn typed_home_binding_and_action_sign_with_active_key_and_reopen() -> Result<()> {
        use crate::storage::Author;
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("home.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let base = Storage::new(path.clone(), Some(key.clone()));
        let root = base.with_authored(|writer, _| {
            let crate::storage::NodeKey::Keyed(node) = writer.key() else {
                unreachable!();
            };
            Ok(Storage::register_keyed_private(
                writer.store(),
                DEFAULT_SCOPE_ID,
                node.public_key(),
            )?
            .handle())
        })?;
        let selected = base.with_collections([(DEFAULT_SCOPE_ID, root)].into());
        let secret = triblespace::prelude::genid().id;
        let pin = Fingerprint([9; 32]);
        selected.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = selected.open_collection_write_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer.commit(source, binding_fragment("bridge-typed", secret, pin, []))?;
            writer.ensure_downstream(source)
        })?;
        let home = Home::with_storage(selected);
        let report = ActionReport {
            bridge_id: Some("bridge-typed".into()),
            target: "groups/1/action".into(),
            group: group("1", "Desk", "Room", &["1"]),
            scene: None,
            body: serde_json::json!({ "on": true }),
            response: serde_json::json!([{ "success": { "/groups/1/action/on": true } }]),
            errors: Vec::new(),
        };
        let action = home.record(&report)?;

        let reopened = Storage::new(path.clone(), Some(key))
            .with_collections([(DEFAULT_SCOPE_ID, root)].into());
        let status = Home::with_storage(reopened.clone()).bridge_status()?;
        assert!(status.notes.is_empty(), "{:?}", status.notes);
        let bound = status.selected()?;
        assert_eq!(bound.bridge_id, "bridge-typed");
        assert_eq!(bound.secret, secret);
        assert_eq!(bound.pin, Some(pin));
        reopened.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = reopened.open_collection_read_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let (_, rank9) = crate::storage::attach_fact_indexes(writer.store(), source)?;
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            let facts = crate::storage::acquire_facts(&reader, rank9)?;
            assert!(exists!(
                pattern!(&facts, [{ action @ metadata::tag: KIND_ACTION }])
            ));
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;

        let other_dir = tempfile::tempdir()?;
        let other_key = other_dir.path().join("other.key");
        signing_key_file::init_typed(&other_key, SCHEME_ML_DSA_44)?;
        let outsider = Home::with_storage(
            Storage::new(path, Some(other_key)).with_collections([(DEFAULT_SCOPE_ID, root)].into()),
        );
        assert!(outsider.bridge_status().is_err());
        assert!(outsider.record(&report).is_err());
        reopened.with_authored(|writer, _| {
            assert_eq!(writer.store().snapshot()?.keyed_commits(root)?.len(), 2);
            Ok(())
        })?;

        // Absent and malformed unattached keyed foundations: tolerant
        // `bridge_status()` reports both in notes without upkeep failing first;
        // strict `rooms()` refuses with IncompleteAttachedRead.
        let (absent_hex, malformed_hex) = reopened.with_authored(|writer, _| {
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
                    KeyedCommit::sign(signer, root, data, empty_metadata_handle())?;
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
            Ok((hex::encode(absent.raw), hex::encode(malformed.raw)))
        })?;
        let reopened_home = Home::with_storage(reopened);
        let noted = reopened_home.bridge_status()?;
        assert_eq!(noted.selected()?.bridge_id, "bridge-typed");
        assert!(
            noted.notes.iter().any(|note| note.contains(&absent_hex)),
            "{:?}",
            noted.notes
        );
        assert!(
            noted.notes.iter().any(|note| note.contains(&malformed_hex)),
            "{:?}",
            noted.notes
        );
        let strict_err = reopened_home.rooms().unwrap_err();
        assert!(
            strict_err
                .chain()
                .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
            "{strict_err:#}"
        );
        Ok(())
    }
}
