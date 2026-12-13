//! Host-local binary-framed bridge letting a separate `discord live` process
//! borrow the Erlkonig owner's single open `SharedPile` (zero persistent
//! `.pile` FD in `discord live`, zero Breeze/Voxtral CUDA inside the owner,
//! zero voice drops across owner restarts).
//!
//! This route is host-only (`/internal/discord-live`), authenticated strictly
//! with the node's own `mcp.token` (never exposed to `/mcp` `tools/list` and
//! never accepting scoped zooid tokens). Raw audio/attachment bytes ride in
//! the binary tail of each frame, never base64-encoded for a model.

use crate::discord::{
    self as discord_model, Discord, PendingSay, PresenceChange, Rest, SayOutcome, Sentence, Source,
    Utterance,
};
use crate::voice::options::SpeechOptions;
use anybytes::Bytes;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::path::Path;
use std::time::Duration;
use triblespace::prelude::inlineencodings::NsTAIInterval;
use triblespace::prelude::*;

/// Authenticated loopback route mounted by `erlkonig-owner`.
pub const ROUTE: &str = "/internal/discord-live";

/// Maximum accepted frame size on [`ROUTE`] (header + raw binary payload).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Maximum JSON header size inside one binary frame.
const MAX_HEADER_BYTES: usize = 4 * 1024 * 1024;

/// Encode `(header, payload)` into `u32_be(header_len) || json_header || payload`.
pub fn encode_frame<T: Serialize>(header: &T, payload: &[u8]) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(header).context("encode discord-live frame header")?;
    ensure!(
        json.len() <= MAX_HEADER_BYTES,
        "discord-live frame header exceeds {} bytes",
        MAX_HEADER_BYTES
    );
    let total = 4usize
        .checked_add(json.len())
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or_else(|| anyhow!("discord-live frame size overflow"))?;
    ensure!(
        total <= MAX_FRAME_BYTES,
        "discord-live frame ({total} bytes) exceeds {} byte limit",
        MAX_FRAME_BYTES
    );
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decode `u32_be(header_len) || json_header || payload`.
pub fn decode_frame<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<(T, &[u8])> {
    ensure!(
        bytes.len() <= MAX_FRAME_BYTES,
        "discord-live frame ({} bytes) exceeds {} byte limit",
        bytes.len(),
        MAX_FRAME_BYTES
    );
    ensure!(bytes.len() >= 4, "truncated discord-live frame");
    let header_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    ensure!(
        header_len <= MAX_HEADER_BYTES,
        "discord-live frame header ({header_len} bytes) exceeds {} bytes",
        MAX_HEADER_BYTES
    );
    let body_start = 4usize
        .checked_add(header_len)
        .ok_or_else(|| anyhow!("discord-live header length overflow"))?;
    ensure!(
        bytes.len() >= body_start,
        "truncated discord-live frame header"
    );
    let header: T =
        serde_json::from_slice(&bytes[4..body_start]).context("decode discord-live header")?;
    Ok((header, &bytes[body_start..]))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceWire {
    Joined,
    Left,
}

impl From<discord_model::Presence> for PresenceWire {
    fn from(value: discord_model::Presence) -> Self {
        match value {
            discord_model::Presence::Joined => Self::Joined,
            discord_model::Presence::Left => Self::Left,
        }
    }
}

impl From<PresenceWire> for discord_model::Presence {
    fn from(value: PresenceWire) -> Self {
        match value {
            PresenceWire::Joined => Self::Joined,
            PresenceWire::Left => Self::Left,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SayOutcomeWire {
    Started,
    Played,
    Failed { reason: String },
}

impl<'a> From<SayOutcome<'a>> for SayOutcomeWire {
    fn from(value: SayOutcome<'a>) -> Self {
        match value {
            SayOutcome::Started => Self::Started,
            SayOutcome::Played => Self::Played,
            SayOutcome::Failed(reason) => Self::Failed {
                reason: reason.to_owned(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingSayWire {
    pub request: String,
    pub requested_at_hex: String,
    pub text: String,
    pub options: SpeechOptions,
    pub started_at_hex: Option<String>,
}

impl PendingSayWire {
    fn from_pending(say: PendingSay) -> Self {
        Self {
            request: format!("{:X}", say.request),
            requested_at_hex: hex::encode(say.requested_at.raw),
            text: say.text,
            options: say.options,
            started_at_hex: say.started_at.map(|at| hex::encode(at.raw)),
        }
    }

    fn into_pending(self) -> Result<PendingSay> {
        let request =
            Id::from_hex(&self.request).ok_or_else(|| anyhow!("invalid say request id"))?;
        let requested_at = decode_interval_hex(&self.requested_at_hex)?;
        let started_at = self
            .started_at_hex
            .as_deref()
            .map(decode_interval_hex)
            .transpose()?;
        Ok(PendingSay {
            request,
            requested_at,
            text: self.text,
            options: self.options,
            started_at,
        })
    }
}

fn decode_interval_hex(raw: &str) -> Result<Inline<NsTAIInterval>> {
    let bytes = hex::decode(raw).context("decode NsTAIInterval hex")?;
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("expected 32-byte NsTAIInterval"))?;
    Ok(Inline::new(array))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Preflight {
        workspace: String,
    },
    BotToken {
        workspace: String,
    },
    RecordBotAccount {
        workspace: String,
        user_id: String,
    },
    ApplyExclusiveVoice {
        workspace: String,
        channel: String,
        publisher: String,
    },
    ObserveMessage {
        workspace: String,
        message: JsonValue,
        floor: u64,
    },
    PullChannel {
        workspace: String,
        channel_id: String,
        floor: Option<u64>,
    },
    AttachmentBytes {
        workspace: String,
        source_id: String,
        filename: String,
    },
    /// Raw WAV audio bytes travel in the binary payload tail of the frame.
    ObserveUtterance {
        workspace: String,
        channel: u64,
        user: u64,
        start_ms: u64,
        transcript: String,
        attachment: Option<String>,
        floor: u64,
    },
    ObserveSentence {
        workspace: String,
        channel: u64,
        user: u64,
        start_ms: u64,
        heard_ms: u64,
        text: String,
        floor: u64,
    },
    ObservePresence {
        workspace: String,
        channel: u64,
        user: u64,
        name: Option<String>,
        presence: PresenceWire,
        seen_ms: u64,
        floor: u64,
    },
    UnsettledSpeech {
        workspace: String,
        channel: String,
        since_stamp: Option<String>,
    },
    RecordSpeech {
        workspace: String,
        request: String,
        outcome: SayOutcomeWire,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Ok,
    BotToken {
        token: String,
    },
    Applied {
        period: Option<String>,
    },
    Pulled {
        observations: usize,
        more: bool,
    },
    /// Raw attachment bytes travel in the binary payload tail of the frame.
    Attachment {
        id: Option<String>,
    },
    Unchanged,
    Speech {
        stamp: String,
        pending: Vec<PendingSayWire>,
    },
    Error {
        message: String,
    },
}

/// Dispatch one binary-framed `/internal/discord-live` request inside the owner.
pub fn handle_frame(resolve: impl Fn(&str) -> Result<Discord>, frame: Bytes) -> Result<Bytes> {
    let (request, payload) = decode_frame::<Request>(frame.as_ref())?;
    let outcome = dispatch_request(&resolve, request, payload);
    let encoded = match outcome {
        Ok((response, reply_payload)) => encode_frame(&response, &reply_payload)?,
        Err(error) => encode_frame(
            &Response::Error {
                message: format!("{error:#}"),
            },
            &[],
        )?,
    };
    Ok(Bytes::from(encoded))
}

fn dispatch_request(
    resolve: &impl Fn(&str) -> Result<Discord>,
    request: Request,
    payload: &[u8],
) -> Result<(Response, Vec<u8>)> {
    match request {
        Request::Preflight { workspace } => {
            resolve(&workspace)?.preflight_write()?;
            Ok((Response::Ok, Vec::new()))
        }
        Request::BotToken { workspace } => {
            let token = resolve(&workspace)?.token()?.to_string();
            Ok((Response::BotToken { token }, Vec::new()))
        }
        Request::RecordBotAccount { workspace, user_id } => {
            resolve(&workspace)?.record_bot_account(&user_id)?;
            Ok((Response::Ok, Vec::new()))
        }
        Request::ApplyExclusiveVoice {
            workspace,
            channel,
            publisher,
        } => {
            let period = resolve(&workspace)?
                .apply_exclusive_voice(&channel, &publisher)?
                .map(|id| format!("{id:X}"));
            Ok((Response::Applied { period }, Vec::new()))
        }
        Request::ObserveMessage {
            workspace,
            message,
            floor,
        } => {
            let discord = resolve(&workspace)?;
            let mut source = Rest::new(discord.token()?.to_string());
            discord.observe(message, floor, &mut source)?;
            Ok((Response::Ok, Vec::new()))
        }
        Request::PullChannel {
            workspace,
            channel_id,
            floor,
        } => {
            let discord = resolve(&workspace)?;
            let mut source = Rest::new(discord.token()?.to_string());
            let receipt = discord.pull_channel(&channel_id, floor, &mut source)?;
            Ok((
                Response::Pulled {
                    observations: receipt.observations,
                    more: receipt.more,
                },
                Vec::new(),
            ))
        }
        Request::AttachmentBytes {
            workspace,
            source_id,
            filename,
        } => {
            let discord = resolve(&workspace)?;
            match discord.attachment_bytes(&source_id, &filename)? {
                Some((id, bytes)) => Ok((
                    Response::Attachment {
                        id: Some(format!("{id:X}")),
                    },
                    bytes.as_ref().to_vec(),
                )),
                None => Ok((Response::Attachment { id: None }, Vec::new())),
            }
        }
        Request::ObserveUtterance {
            workspace,
            channel,
            user,
            start_ms,
            transcript,
            attachment,
            floor,
        } => {
            let attachment = attachment
                .as_deref()
                .map(|hex| Id::from_hex(hex).ok_or_else(|| anyhow!("invalid attachment id")))
                .transpose()?;
            let utterance = Utterance {
                channel,
                user,
                start_ms,
                transcript,
                wav: payload.to_vec(),
                attachment,
            };
            resolve(&workspace)?.observe_utterance(&utterance, floor)?;
            Ok((Response::Ok, Vec::new()))
        }
        Request::ObserveSentence {
            workspace,
            channel,
            user,
            start_ms,
            heard_ms,
            text,
            floor,
        } => {
            let sentence = Sentence {
                channel,
                user,
                start_ms,
                heard_ms,
                text,
            };
            resolve(&workspace)?.observe_sentence(&sentence, floor)?;
            Ok((Response::Ok, Vec::new()))
        }
        Request::ObservePresence {
            workspace,
            channel,
            user,
            name,
            presence,
            seen_ms,
            floor,
        } => {
            let change = PresenceChange {
                channel,
                user,
                name,
                presence: presence.into(),
                seen_ms,
            };
            resolve(&workspace)?.observe_presence(&change, floor)?;
            Ok((Response::Ok, Vec::new()))
        }
        Request::UnsettledSpeech {
            workspace,
            channel,
            since_stamp,
        } => {
            let discord = resolve(&workspace)?;
            let stamp = discord.speech_stamp()?;
            if since_stamp.as_deref() == Some(stamp.as_str()) {
                return Ok((Response::Unchanged, Vec::new()));
            }
            let pending = discord
                .unsettled_speech(&channel)?
                .into_iter()
                .map(PendingSayWire::from_pending)
                .collect();
            Ok((Response::Speech { stamp, pending }, Vec::new()))
        }
        Request::RecordSpeech {
            workspace,
            request,
            outcome,
        } => {
            let request =
                Id::from_hex(&request).ok_or_else(|| anyhow!("invalid say request id"))?;
            let discord = resolve(&workspace)?;
            match outcome {
                SayOutcomeWire::Started => discord.record_speech(request, SayOutcome::Started)?,
                SayOutcomeWire::Played => discord.record_speech(request, SayOutcome::Played)?,
                SayOutcomeWire::Failed { reason } => {
                    discord.record_speech(request, SayOutcome::Failed(&reason))?
                }
            };
            Ok((Response::Ok, Vec::new()))
        }
    }
}

/// Authenticated loopback client calling `/internal/discord-live` on a running
/// Erlkonig owner. Holds zero `.pile` FDs.
#[derive(Clone)]
pub struct OwnerDiscordClient {
    endpoint: String,
    token: String,
    workspace: String,
    http: reqwest::blocking::Client,
}

impl OwnerDiscordClient {
    /// Load `mcp.token` from `data_dir` (refusing symlinks on Unix) and bind
    /// to `{url}internal/discord-live` for `workspace`.
    pub fn connect(url: &str, data_dir: &Path, workspace: String) -> Result<Self> {
        let token = load_owner_token(&data_dir.join("mcp.token"))?;
        Self::with_token(url, token, workspace)
    }

    pub fn with_token(url: &str, token: String, workspace: String) -> Result<Self> {
        ensure!(
            !workspace.trim().is_empty(),
            "erlkonig workspace selector must not be empty"
        );
        ensure!(!token.trim().is_empty(), "erlkonig owner token is empty");
        let base = url.trim_end_matches('/');
        ensure!(
            base.starts_with("http://127.0.0.1:")
                || base.starts_with("http://[::1]:")
                || base.starts_with("http://localhost:"),
            "erlkonig owner URL must be a loopback http:// URL; got {url:?}"
        );
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .no_proxy()
            .build()
            .context("build discord-live owner HTTP client")?;
        Ok(Self {
            endpoint: format!("{base}{ROUTE}"),
            token,
            workspace,
            http,
        })
    }

    fn call(&self, request: &Request, payload: &[u8]) -> Result<(Response, Vec<u8>)> {
        let frame = encode_frame(request, payload)?;
        let response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.token)
            .header("content-type", "application/octet-stream")
            .body(frame)
            .send()
            .with_context(|| format!("POST {}", self.endpoint))?;
        let status = response.status();
        let body = response
            .bytes()
            .with_context(|| format!("read response from {}", self.endpoint))?;
        if !status.is_success() {
            let preview = String::from_utf8_lossy(&body);
            bail!(
                "erlkonig owner {} returned HTTP {}: {}",
                self.endpoint,
                status.as_u16(),
                preview.trim()
            );
        }
        let (header, reply_payload) = decode_frame::<Response>(&body)?;
        if let Response::Error { message } = header {
            bail!("erlkonig owner discord-live: {message}");
        }
        Ok((header, reply_payload.to_vec()))
    }

    pub fn preflight_write(&self) -> Result<()> {
        let (resp, _) = self.call(
            &Request::Preflight {
                workspace: self.workspace.clone(),
            },
            &[],
        )?;
        match resp {
            Response::Ok => Ok(()),
            other => bail!("unexpected discord-live preflight response: {other:?}"),
        }
    }

    pub fn bot_token(&self) -> Result<String> {
        let (resp, _) = self.call(
            &Request::BotToken {
                workspace: self.workspace.clone(),
            },
            &[],
        )?;
        match resp {
            Response::BotToken { token } => Ok(token),
            other => bail!("unexpected discord-live bot_token response: {other:?}"),
        }
    }

    pub fn record_bot_account(&self, user_id: &str) -> Result<()> {
        let (resp, _) = self.call(
            &Request::RecordBotAccount {
                workspace: self.workspace.clone(),
                user_id: user_id.to_owned(),
            },
            &[],
        )?;
        match resp {
            Response::Ok => Ok(()),
            other => bail!("unexpected discord-live record_bot_account response: {other:?}"),
        }
    }

    pub fn apply_exclusive_voice(&self, channel: &str, publisher: &str) -> Result<Option<Id>> {
        let (resp, _) = self.call(
            &Request::ApplyExclusiveVoice {
                workspace: self.workspace.clone(),
                channel: channel.to_owned(),
                publisher: publisher.to_owned(),
            },
            &[],
        )?;
        match resp {
            Response::Applied { period } => period
                .as_deref()
                .map(|hex| Id::from_hex(hex).ok_or_else(|| anyhow!("invalid period id")))
                .transpose(),
            other => bail!("unexpected discord-live apply_exclusive_voice response: {other:?}"),
        }
    }

    pub fn observe(&self, message: JsonValue, floor: u64) -> Result<()> {
        let (resp, _) = self.call(
            &Request::ObserveMessage {
                workspace: self.workspace.clone(),
                message,
                floor,
            },
            &[],
        )?;
        match resp {
            Response::Ok => Ok(()),
            other => bail!("unexpected discord-live observe response: {other:?}"),
        }
    }

    pub fn pull_channel(&self, channel_id: &str, floor: Option<u64>) -> Result<(usize, bool)> {
        let (resp, _) = self.call(
            &Request::PullChannel {
                workspace: self.workspace.clone(),
                channel_id: channel_id.to_owned(),
                floor,
            },
            &[],
        )?;
        match resp {
            Response::Pulled { observations, more } => Ok((observations, more)),
            other => bail!("unexpected discord-live pull_channel response: {other:?}"),
        }
    }

    pub fn attachment_bytes(
        &self,
        source_id: &str,
        filename: &str,
    ) -> Result<Option<(Id, Bytes)>> {
        let (resp, bytes) = self.call(
            &Request::AttachmentBytes {
                workspace: self.workspace.clone(),
                source_id: source_id.to_owned(),
                filename: filename.to_owned(),
            },
            &[],
        )?;
        match resp {
            Response::Attachment { id: Some(id_hex) } => {
                let id = Id::from_hex(&id_hex).ok_or_else(|| anyhow!("invalid attachment id"))?;
                Ok(Some((id, Bytes::from(bytes))))
            }
            Response::Attachment { id: None } => Ok(None),
            other => bail!("unexpected discord-live attachment_bytes response: {other:?}"),
        }
    }

    pub fn observe_utterance(&self, utterance: &Utterance, floor: u64) -> Result<()> {
        let (resp, _) = self.call(
            &Request::ObserveUtterance {
                workspace: self.workspace.clone(),
                channel: utterance.channel,
                user: utterance.user,
                start_ms: utterance.start_ms,
                transcript: utterance.transcript.clone(),
                attachment: utterance.attachment.map(|id| format!("{id:X}")),
                floor,
            },
            &utterance.wav,
        )?;
        match resp {
            Response::Ok => Ok(()),
            other => bail!("unexpected discord-live observe_utterance response: {other:?}"),
        }
    }

    pub fn observe_sentence(&self, sentence: &Sentence, floor: u64) -> Result<()> {
        let (resp, _) = self.call(
            &Request::ObserveSentence {
                workspace: self.workspace.clone(),
                channel: sentence.channel,
                user: sentence.user,
                start_ms: sentence.start_ms,
                heard_ms: sentence.heard_ms,
                text: sentence.text.clone(),
                floor,
            },
            &[],
        )?;
        match resp {
            Response::Ok => Ok(()),
            other => bail!("unexpected discord-live observe_sentence response: {other:?}"),
        }
    }

    pub fn observe_presence(&self, change: &PresenceChange, floor: u64) -> Result<()> {
        let (resp, _) = self.call(
            &Request::ObservePresence {
                workspace: self.workspace.clone(),
                channel: change.channel,
                user: change.user,
                name: change.name.clone(),
                presence: change.presence.into(),
                seen_ms: change.seen_ms,
                floor,
            },
            &[],
        )?;
        match resp {
            Response::Ok => Ok(()),
            other => bail!("unexpected discord-live observe_presence response: {other:?}"),
        }
    }

    pub fn unsettled_speech_since(
        &self,
        channel: &str,
        since_stamp: Option<&str>,
    ) -> Result<Option<(String, Vec<PendingSay>)>> {
        let (resp, _) = self.call(
            &Request::UnsettledSpeech {
                workspace: self.workspace.clone(),
                channel: channel.to_owned(),
                since_stamp: since_stamp.map(str::to_owned),
            },
            &[],
        )?;
        match resp {
            Response::Unchanged => Ok(None),
            Response::Speech { stamp, pending } => {
                let mut out = Vec::with_capacity(pending.len());
                for item in pending {
                    out.push(item.into_pending()?);
                }
                Ok(Some((stamp, out)))
            }
            other => bail!("unexpected discord-live unsettled_speech response: {other:?}"),
        }
    }

    pub fn record_speech(&self, request: Id, outcome: SayOutcome<'_>) -> Result<()> {
        let (resp, _) = self.call(
            &Request::RecordSpeech {
                workspace: self.workspace.clone(),
                request: format!("{request:X}"),
                outcome: outcome.into(),
            },
            &[],
        )?;
        match resp {
            Response::Ok => Ok(()),
            other => bail!("unexpected discord-live record_speech response: {other:?}"),
        }
    }
}

fn load_owner_token(path: &Path) -> Result<String> {
    use std::fs::OpenOptions;
    use std::io::Read;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("open owner token {}", path.display()))?;
    let mut raw = String::new();
    file.read_to_string(&mut raw)
        .with_context(|| format!("read owner token {}", path.display()))?;
    let token = raw.trim().to_owned();
    ensure!(!token.is_empty(), "owner token {} is empty", path.display());
    Ok(token)
}

/// Backend used by `discord live` (`Intake` and `SayQueue`): either direct
/// local pile access or borrowed storage over the Erlkonig owner's loopback
/// bridge.
#[derive(Clone)]
pub enum LiveDiscord {
    Local(Discord),
    Owner(OwnerDiscordClient),
}

impl From<Discord> for LiveDiscord {
    fn from(discord: Discord) -> Self {
        Self::Local(discord)
    }
}

impl From<OwnerDiscordClient> for LiveDiscord {
    fn from(client: OwnerDiscordClient) -> Self {
        Self::Owner(client)
    }
}

impl LiveDiscord {
    pub fn preflight_write(&self) -> Result<()> {
        match self {
            Self::Local(d) => d.preflight_write(),
            Self::Owner(c) => c.preflight_write(),
        }
    }

    pub fn record_bot_account(&self, user_id: &str) -> Result<()> {
        match self {
            Self::Local(d) => d.record_bot_account(user_id).map(drop),
            Self::Owner(c) => c.record_bot_account(user_id),
        }
    }

    pub fn apply_exclusive_voice(&self, channel: &str, publisher: &str) -> Result<Option<Id>> {
        match self {
            Self::Local(d) => d.apply_exclusive_voice(channel, publisher),
            Self::Owner(c) => c.apply_exclusive_voice(channel, publisher),
        }
    }

    pub fn observe(
        &self,
        message: JsonValue,
        floor: u64,
        source: &mut dyn Source,
    ) -> Result<()> {
        match self {
            Self::Local(d) => d.observe(message, floor, source).map(drop),
            Self::Owner(c) => c.observe(message, floor),
        }
    }

    pub fn pull_channel(
        &self,
        channel_id: &str,
        floor: Option<u64>,
        source: &mut dyn Source,
    ) -> Result<(usize, bool)> {
        match self {
            Self::Local(d) => {
                let r = d.pull_channel(channel_id, floor, source)?;
                Ok((r.observations, r.more))
            }
            Self::Owner(c) => c.pull_channel(channel_id, floor),
        }
    }

    #[cfg(feature = "discord-hearing")]
    pub fn attachment_bytes(
        &self,
        source_id: &str,
        filename: &str,
    ) -> Result<Option<(Id, Bytes)>> {
        match self {
            Self::Local(d) => d.attachment_bytes(source_id, filename),
            Self::Owner(c) => c.attachment_bytes(source_id, filename),
        }
    }

    pub fn observe_utterance(&self, utterance: &Utterance, floor: u64) -> Result<()> {
        match self {
            Self::Local(d) => d.observe_utterance(utterance, floor).map(drop),
            Self::Owner(c) => c.observe_utterance(utterance, floor),
        }
    }

    pub fn observe_sentence(&self, sentence: &Sentence, floor: u64) -> Result<()> {
        match self {
            Self::Local(d) => d.observe_sentence(sentence, floor).map(drop),
            Self::Owner(c) => c.observe_sentence(sentence, floor),
        }
    }

    pub fn observe_presence(&self, change: &PresenceChange, floor: u64) -> Result<()> {
        match self {
            Self::Local(d) => d.observe_presence(change, floor).map(drop),
            Self::Owner(c) => c.observe_presence(change, floor),
        }
    }

    pub fn record_speech(&self, request: Id, outcome: SayOutcome<'_>) -> Result<()> {
        match self {
            Self::Local(d) => d.record_speech(request, outcome).map(drop),
            Self::Owner(c) => c.record_speech(request, outcome),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::say::SayQueue;
    use crate::mcp::http::{BearerToken, Config, Endpoint, ScopedAuth, ScopedFaculty};
    use crate::mcp::{Faculty, Tool};
    use crate::out::Out;
    use crate::storage::{initialize_signer, Storage};
    use std::net::{Ipv4Addr, SocketAddr};
    use std::num::NonZeroU64;
    use std::sync::Arc;
    use tokio::sync::watch;

    struct RejectAllScoped;
    impl ScopedAuth for RejectAllScoped {
        fn authenticate(&self, bearer: &str) -> Option<Id> {
            (bearer == "scoped-zooid-token").then(|| triblespace::core::id::genid().id)
        }
    }

    struct EmptyFaculty;
    impl Faculty for EmptyFaculty {
        fn tools(&self) -> &[Tool] {
            &[]
        }
        fn call(&self, name: &str, _arguments: Bytes, _out: &mut Out<'_>) -> Result<()> {
            bail!("unexpected tool {name}")
        }
    }

    struct DummyScoped(EmptyFaculty);
    impl ScopedFaculty for DummyScoped {
        fn catalog(&self) -> &dyn Faculty {
            &self.0
        }
        fn check(&self, _grant: Id) -> Result<()> {
            Ok(())
        }
        fn call(
            &self,
            _grant: Id,
            name: &str,
            _arguments: Bytes,
            _out: &mut Out<'_>,
        ) -> Result<()> {
            bail!("unexpected scoped tool {name}")
        }
    }

    #[test]
    fn discord_live_bridge_enforces_node_bearer_and_roundtrips_intake_and_say_queue() {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("bridge.pile");
        let key = dir.path().join("bridge.key");
        std::fs::File::create(&pile).unwrap();
        let _signer = initialize_signer(&pile, Some(&key)).unwrap();
        let storage = Storage::shared_local(pile.clone(), Some(key.clone()));
        let server_discord = Discord::with_storage(storage.clone());
        let workspace = "WORKSPACE-TEST".to_owned();

        let token_str = "0123456789abcdef0123456789abcdef";
        let handler_discord = server_discord.clone();
        let expected_ws = workspace.clone();
        let config = Config::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            BearerToken::new(token_str).unwrap(),
        )
        .with_scoped_auth(Arc::new(RejectAllScoped))
        .with_discord_live(Arc::new(move |frame| {
            handle_frame(
                |ws| {
                    ensure!(ws == expected_ws, "unknown workspace {ws}");
                    Ok(handler_discord.clone())
                },
                frame,
            )
        }));
        let endpoint = Endpoint::bind(config).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let url = format!("http://{addr}/");
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let server = std::thread::spawn(move || {
            let scoped = DummyScoped(EmptyFaculty);
            endpoint.serve_until_scoped(&[], &scoped, async move {
                while !*stop_rx.borrow() {
                    if stop_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
        });

        // 1. Unauthenticated and scoped zooid tokens must be refused with 401.
        let scoped_client =
            OwnerDiscordClient::with_token(&url, "scoped-zooid-token".into(), workspace.clone())
                .unwrap();
        let err = scoped_client.preflight_write().unwrap_err();
        assert!(
            format!("{err:#}").contains("HTTP 401"),
            "scoped token must be refused with 401; got {err:#}"
        );

        // 2. Node-authenticated client exercises preflight, bot account, utterance (binary WAV),
        // sentence, presence, and SayQueue stamp caching + settlement.
        let client =
            OwnerDiscordClient::with_token(&url, token_str.into(), workspace).unwrap();
        client.preflight_write().unwrap();
        client.record_bot_account("100000000000000001").unwrap();
        let wav = vec![0x52, 0x49, 0x46, 0x46, 1, 2, 3, 4];
        client
            .observe_utterance(
                &Utterance {
                    channel: 200000000000000201,
                    user: 300000000000000301,
                    start_ms: 1_765_000_000_000,
                    transcript: "hello from separate process".into(),
                    wav: wav.clone(),
                    attachment: None,
                },
                10,
            )
            .unwrap();
        client
            .observe_sentence(
                &Sentence {
                    channel: 200000000000000201,
                    user: 300000000000000301,
                    start_ms: 1_765_000_000_000,
                    heard_ms: 1_765_000_001_000,
                    text: "hello".into(),
                },
                10,
            )
            .unwrap();
        client
            .observe_presence(
                &PresenceChange {
                    channel: 200000000000000201,
                    user: 300000000000000301,
                    name: Some("JP".into()),
                    presence: discord_model::Presence::Joined,
                    seen_ms: 1_765_000_002_000,
                },
                10,
            )
            .unwrap();

        // SayQueue over OwnerDiscordClient: initially empty -> unchanged -> new request arrives -> settled.
        let channel_id = NonZeroU64::new(200000000000000201).unwrap();
        let mut queue = SayQueue::new(
            LiveDiscord::Owner(client.clone()),
            channel_id,
            discord_model::moment(crate::clock::now().unwrap()),
        );
        assert!(queue.next().unwrap().is_none());
        assert!(queue.next().unwrap().is_none());

        let say_id = server_discord
            .request_speech(
                Some("200000000000000300"),
                &channel_id.to_string(),
                "voice from owner bridge",
                &SpeechOptions::default(),
                Some("sol"),
            )
            .unwrap();
        let next = queue.next().unwrap().expect("expected queued say request");
        assert_eq!(next.request, say_id);
        assert_eq!(next.text, "voice from owner bridge");
        queue.record(next.request, SayOutcome::Started).unwrap();
        queue.record(next.request, SayOutcome::Played).unwrap();
        assert!(queue.next().unwrap().is_none());

        stop_tx.send_replace(true);
        server.join().unwrap().unwrap();
        storage.close().unwrap();
    }
}
