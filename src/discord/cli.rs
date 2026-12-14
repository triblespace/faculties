//! Discord CLI host input and sync-then-read workflow, and the resident
//! process (`live`) and the say requests it plays (`say`).
use super::intake::{self, Intake};
use super::live::{self, Live, StateDir};
use super::{operations::*, render};
use crate::out::Out;
use anyhow::{anyhow, bail, Context, Result};
use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::num::NonZeroU64;
use std::{fs, io::Read, path::PathBuf};

/// What `discord live --voice-channel` answers in a build without voice.
#[cfg(not(feature = "discord-voice"))]
const NO_VOICE: &str =
    "voice is not built into this discord binary; build it with the discord-voice feature";

/// What `discord live --hear` answers in a build without hearing.
#[cfg(not(feature = "discord-hearing"))]
const NO_HEARING: &str = "hearing is not built into this discord binary; build it with the \
     discord-hearing feature";

/// What `discord live` answers when given nothing to run: only what this
/// build can run.
#[cfg(feature = "discord-voice")]
const NOTHING_TO_RUN: &str = "nothing to run: give --guild and --voice-channel to join a voice \
     channel, or --intake-channel or --intake-dms for intake";
#[cfg(not(feature = "discord-voice"))]
const NOTHING_TO_RUN: &str = "nothing to run: give --intake-channel or --intake-dms for intake";

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "discord",
    about = "Post to and ingest Discord channels into TribleSpace, and run the bot live on \
             Discord's gateway (message intake, and voice with the discord-voice feature)"
)]
pub struct Cli {
    /// Path to the pile file to use: send, read and channels need it, and so
    /// does live's intake.
    #[arg(long, env = "PILE", global = true)]
    pile: Option<PathBuf>,
    /// Existing durable signing-key file. Reads and writes never create it;
    /// initialize explicitly with trible pile signing-key init.
    #[arg(long, env = "TRIBLESPACE_KEY", global = true)]
    key: Option<PathBuf>,
    #[command(flatten)]
    workspace: crate::cli_workspace::WorkspaceArgs,
    /// Explicit host token override (also with a workspace selected). Otherwise
    /// use selected Secrets; legacy mode alone also accepts DISCORD_TOKEN.
    /// Use @path or @- to avoid exposing an override in argv. Workspace selection
    /// routes collections; it is not a sandbox for this deliberate override.
    #[arg(long, global = true)]
    token: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Collection(CommandMode),
    /// Run the bot live on Discord's gateway until stopped.
    ///
    /// One gateway session stores what the intake channels (and DMs)
    /// receive in the discord collection as it arrives and, with
    /// --voice-channel, joins that voice channel and plays the say requests
    /// `discord say` publishes for it into the discord collection, recording
    /// each as played or failed there. Runs in the foreground; run it under
    /// a user unit so it outlives the shell.
    Live(LiveArgs),
    /// Ask `discord live` to speak text in a voice channel: publishes a say
    /// request into the discord collection (needs the pile), which the
    /// resident process joined to that channel plays after every earlier
    /// request and records as played (its audio played to the end) or
    /// failed. A request more than two minutes old when the resident process
    /// starts is failed as stale rather than played.
    Say {
        /// Voice channel to speak in (global Discord snowflake).
        #[arg(long, env = "DISCORD_VOICE_CHANNEL", value_name = "CHANNEL_ID")]
        voice_channel: NonZeroU64,
        /// Guild (server) of the voice channel, recorded on the request.
        #[arg(long, env = "DISCORD_GUILD", value_name = "GUILD_ID")]
        guild: Option<NonZeroU64>,
        /// Who asks, recorded on the request.
        #[arg(long, env = "PERSONA")]
        persona: Option<String>,
        #[command(flatten)]
        options: crate::voice::options::SpeechOptions,
        /// What to say, literally.
        text: String,
    },
    /// Hear a recorded clip the way `live --hear` hears its voice channel,
    /// without Discord: a 16 kHz mono 16-bit WAV, or an ogg/opus recording
    /// such as a Discord voice message, is cut into utterances, and
    /// each is transcribed and printed with its timing and words. The model
    /// is the pile's (`--pile`, `TRIBLESPACE_COLLECTION_MODELS`). Nothing is
    /// stored.
    #[cfg(feature = "discord-hearing")]
    Hear {
        /// The clip: a 16 kHz mono 16-bit WAV, or an ogg/opus recording
        /// (`.ogg`, `.oga`, `.opus`) such as a Discord voice message.
        wav: PathBuf,
    },
    /// Load the voice the way `live --voice-channel` does, without Discord,
    /// speak TEXT to nowhere, and exit. Run it through the staged binary's
    /// launcher before a switch: the live start then finds the reference
    /// codes and the codec's kernels already cached, and its first line
    /// comes in seconds instead of after their 22 s and 15 s. Needs the pile
    /// whose model collection holds the voice (`--pile` or `PILE`) and a
    /// build with the discord-voice feature.
    Warm {
        /// What to speak into the void; a short line is enough.
        #[arg(default_value = "The voice is warm.")]
        text: String,
        /// First load the hearing model the way `live --hear` does and have
        /// it transcribe the voice's reference clip once, so that a start
        /// with --hear finds its kernels cached too (its first load in a new
        /// directory otherwise compiles them for 17 s, and the voice's first
        /// line waits behind that). Needs a build with the discord-hearing
        /// and voice-breeze features.
        #[arg(long)]
        hear: bool,
    },
}

#[derive(Args)]
struct StateArg {
    /// State directory of `live`: intake keeps where each channel's intake
    /// begins in `intake/`, with what could not be stored. Default:
    /// $XDG_DATA_HOME/faculties/discord, or ~/.local/share/faculties/discord
    /// without XDG_DATA_HOME.
    #[arg(long, env = "DISCORD_STATE_DIR", value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

#[derive(Args)]
struct LiveArgs {
    #[command(flatten)]
    state: StateArg,
    /// Guild (server) of the voice channel (global Discord snowflake).
    #[arg(long, value_name = "GUILD_ID", requires = "voice_channel")]
    guild: Option<NonZeroU64>,
    /// Voice channel to join (global Discord snowflake); needs --guild, and a
    /// build with the discord-voice feature.
    #[arg(long, value_name = "CHANNEL_ID", requires = "guild")]
    voice_channel: Option<NonZeroU64>,
    /// Text channel to post --greeting in once the voice connection is up
    /// (global Discord snowflake), so that people know to join.
    #[arg(long, value_name = "CHANNEL_ID", requires = "voice_channel")]
    announce: Option<NonZeroU64>,
    /// What to post in the --announce channel.
    #[arg(long, default_value = "I'm in voice.")]
    greeting: String,
    /// Store every message of this text channel (global Discord snowflake)
    /// in the discord collection, where orient finds it (repeatable), from
    /// the first time the process runs with it on; its earlier history stays
    /// out (`discord read` brings it in, and it is never news). Needs the
    /// Message Content intent enabled for the bot: without it, Discord
    /// refuses intake, and a voice connection goes on with voice only.
    /// Intake is off unless this or --intake-dms is given.
    #[arg(long = "intake-channel", value_name = "CHANNEL_ID")]
    intake_channels: Vec<NonZeroU64>,
    /// Also store direct messages to the bot, each DM channel from the first
    /// message the process hears in it.
    #[arg(long)]
    intake_dms: bool,
    /// Hear everybody in the voice channel but the bot, with the Voxtral
    /// model of the pile's model collection (`TRIBLESPACE_COLLECTION_MODELS`):
    /// each utterance is transcribed and stored with its audio as a message
    /// in the voice channel, under the user who said it, where orient finds
    /// it. Without it nobody is heard. Voice messages are not heard unless
    /// --hear-voice-messages-from names their author. Needs a pile, and a
    /// build with the discord-hearing feature.
    #[arg(long, requires = "voice_channel")]
    hear: bool,
    /// Also transcribe the voice messages (Discord's recorded audio
    /// messages) this user (global Discord snowflake) posts where intake
    /// reads: an --intake-channel, or a DM with --intake-dms (repeatable).
    /// Each is transcribed by --hear's transcriber and stored as an
    /// utterance of its author in the message's channel, linked to the
    /// stored recording. Nobody else's voice message is transcribed, nor
    /// any audio file posted without Discord's voice message flag.
    #[arg(
        long = "hear-voice-messages-from",
        value_name = "USER_ID",
        requires = "hear"
    )]
    hear_voice_messages_from: Vec<NonZeroU64>,
    /// Borrow Discord collection reads and writes from a running Erlkonig
    /// owner's loopback HTTP endpoint instead of holding the pile open in this
    /// process. Needs --erlkonig-data-dir and --erlkonig-workspace.
    #[arg(
        long,
        value_name = "URL",
        requires_all = ["erlkonig_data_dir", "erlkonig_workspace"]
    )]
    erlkonig_url: Option<String>,
    /// Data directory holding the running Erlkonig owner's `mcp.token`.
    #[arg(long, value_name = "DIR", requires = "erlkonig_url")]
    erlkonig_data_dir: Option<PathBuf>,
    /// Exact workspace revision ID (32 hex chars) on the running Erlkonig owner.
    #[arg(long, value_name = "WORKSPACE_ID", requires = "erlkonig_url")]
    erlkonig_workspace: Option<String>,
}

#[derive(Subcommand)]
enum CommandMode {
    /// Inspect or bind the pile-backed bot credential (never prints plaintext).
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Post a message and persist the returned Discord observation.
    Send {
        /// Channel id (global Discord snowflake).
        channel_id: String,
        /// Optional message body. Use @path for text input or @- for stdin.
        text: Option<String>,
        /// Attach a local file (repeatable, at most 10; 20 MiB total).
        #[arg(long = "file", value_name = "PATH")]
        files: Vec<PathBuf>,
        /// Post as a reply to this message: its Discord id, as `discord read`
        /// shows it (id=...). It must be stored in this channel; otherwise
        /// nothing is sent.
        #[arg(long, value_name = "MESSAGE_ID")]
        reply_to: Option<String>,
    },
    /// Read the Discord observations already in the pile. No token or
    /// network; `discord live` keeps them current, and `pull` fetches.
    Read {
        /// Channel id (global Discord snowflake). If omitted, every channel.
        channel_id: Option<String>,
        /// Only display messages at or after this RFC3339 timestamp.
        #[arg(long)]
        since: Option<String>,
        /// Maximum messages to display (0 = no limit).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Display newest first.
        #[arg(long)]
        descending: bool,
    },
    /// Search live Discord messages already in the pile (ranked BM25 words, or
    /// literal case-insensitive substring backed by trigrams).
    Search {
        query: String,
        /// Restrict results to one channel id (global Discord snowflake).
        #[arg(long)]
        channel_id: Option<String>,
        /// Match the query as a literal case-insensitive substring backed by trigrams.
        #[arg(long)]
        literal: bool,
        /// Maximum number of hits to return (0 = no limit).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Rank live Discord messages by meaning to a text (WeMM over message bodies).
    /// The resident `faculties maintain` embeds the query and derives rows.
    Similar {
        #[arg(long)]
        text: String,
        /// Restrict results to one channel id (global Discord snowflake).
        #[arg(long)]
        channel_id: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Register Discord's BM25 search covers and bring them up to date over
    /// what the pile holds; later Discord commits keep them current.
    Index,
    /// Pull one complete forward interval plus a bounded recent window.
    Pull {
        /// Channel id (global Discord snowflake). If omitted, poll every
        /// visible text-capable channel.
        channel_id: Option<String>,
        /// Maximum messages per forward page (Discord caps this at 100).
        #[arg(long, default_value_t = 100)]
        fetch_limit: u32,
        /// Recent messages re-fetched to observe bounded-window edits.
        #[arg(long, default_value_t = 50)]
        reconcile_limit: u32,
    },
    /// List guilds and channels visible to the bot.
    Channels {
        #[command(subcommand)]
        command: ChannelsCommand,
    },
    /// Exclusive voice notifications: voice in a channel notifies every
    /// reader by default; a persona can ask that for a while it notify only
    /// the persona itself.
    Exclusive {
        #[command(subcommand)]
        command: ExclusiveCommand,
    },
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Show authentication revision and exact Secrets version ids only.
    Status,
    /// Bind an existing exact Secrets version; reconcile observed auth forks.
    Set {
        /// Exact immutable version id, not a credential or a secret name.
        #[arg(value_parser = parse_secret_id)]
        secret_version: triblespace::prelude::Id,
    },
}

fn parse_secret_id(raw: &str) -> std::result::Result<triblespace::prelude::Id, String> {
    triblespace::prelude::Id::from_hex(raw)
        .ok_or_else(|| "expected an exact 32-character Secrets version id".to_owned())
}

#[derive(Subcommand)]
enum ChannelsCommand {
    /// Print guilds and channels.
    List {
        /// Only show channels in this guild (global Discord snowflake).
        #[arg(long)]
        guild: Option<String>,
    },
    /// Address a channel to the people it is for: what is written there then
    /// wakes only them (orient's news), where a channel addressed to nobody
    /// in particular wakes everybody. The people given are the whole set and
    /// replace whoever the channel was addressed to; --nobody addresses it
    /// to nobody in particular again. Recorded in the discord collection
    /// (needs the pile), with no call to Discord.
    #[command(group(clap::ArgGroup::new("whom").required(true).args(["people", "nobody"])))]
    Address {
        /// Channel id (global Discord snowflake).
        channel_id: String,
        /// Who the channel is for: Relations labels, aliases or ids.
        people: Vec<String>,
        /// Address the channel to nobody in particular.
        #[arg(long)]
        nobody: bool,
    },
    /// Print every addressed channel and who it is addressed to.
    Addressed,
}

#[derive(Subcommand)]
enum ExclusiveCommand {
    /// Ask for exclusive voice notifications in a voice channel for
    /// yourself (the persona): voice there notifies every reader by default;
    /// for the period asked for, what discord live hears, half-hears or sees
    /// there notifies you only, and orient notifies nobody else of it (others
    /// get one line that the channel is exclusive to you, and one when it is
    /// shared again, never what was said). A line keeps the recipients it was
    /// published with, so what was said in the period stays yours after it
    /// ends; what is said after it is shared again. Notification routing
    /// only: Discord membership, discord read and the pile are the same for
    /// every reader. Active once discord live has read the request (`discord
    /// exclusive status` counts the lines published in it). Recorded in the
    /// discord collection, with no call to Discord. The request is pending
    /// until discord live applies it (`status` says which publisher, since
    /// when); one period stands in a channel at a time, so a channel already
    /// requested refuses another.
    Request {
        /// Voice channel id (global Discord snowflake).
        channel_id: String,
        /// Who asks, for itself: a Relations label, alias or id.
        #[arg(long, env = "PERSONA")]
        persona: String,
        /// How long the period lasts, e.g. 90m or 3h (default 2h).
        #[arg(long = "for", value_name = "DURATION")]
        duration: Option<String>,
        /// Wait up to this long (e.g. 30s) for discord live to apply it, and
        /// say whether it did: speak only once it is active.
        #[arg(long, value_name = "DURATION")]
        wait: Option<String>,
    },
    /// End your active exclusive periods in a channel now. What was published
    /// in them keeps its recipients; what is said once discord live has read
    /// the end is shared again.
    End {
        /// Voice channel id (global Discord snowflake).
        channel_id: String,
        /// Whose periods to end: a Relations label, alias or id.
        #[arg(long, env = "PERSONA")]
        persona: String,
    },
    /// Print every exclusive voice period, active or ended: whom it notifies,
    /// from when until when, and how many lines were published in it.
    Status,
}

/// How long an exclusive voice period lasts when no --for is given.
pub const DEFAULT_EXCLUSIVE: &str = "2h";

pub fn execute(mut cli: Cli, out: &mut Out<'_>) -> Result<()> {
    let Some(command) = cli.command.take() else {
        return out.line(Cli::command().render_help().to_string());
    };
    let command = match command {
        Command::Collection(command) => command,
        Command::Live(args) => return run_live(&cli, args),
        Command::Say {
            voice_channel,
            guild,
            persona,
            options,
            text,
        } => {
            return say(
                &cli,
                guild,
                voice_channel,
                persona.as_deref(),
                &text,
                &options,
                out,
            )
        }
        Command::Warm { text, hear } => {
            if let Some(storage) = selected_storage(&cli)? {
                storage.require_ambient_models("discord warm")?;
            }
            return warm(cli.pile.as_deref(), &text, hear, out);
        }
        #[cfg(feature = "discord-hearing")]
        Command::Hear { wav } => {
            if let Some(storage) = selected_storage(&cli)? {
                storage.require_ambient_models("discord hear")?;
            }
            let pile = cli
                .pile
                .clone()
                .ok_or_else(|| anyhow!("discord hear needs a pile (--pile or PILE)"))?;
            return hear(&pile, &wav, out);
        }
    };
    let token = if matches!(&command, CommandMode::Auth { .. }) {
        None
    } else {
        cli_token(&cli)?
    };
    let storage =
        selected_storage(&cli)?.ok_or_else(|| anyhow!("missing pile; pass --pile or set PILE"))?;
    let operations = Discord::with_storage(storage);
    let operations = match token {
        Some(token) => operations.with_token(token),
        None => operations,
    };
    match command {
        CommandMode::Auth { command } => match command {
            AuthCommand::Status => {
                let (status, notes) = operations.auth_status_read()?;
                render::auth(&status, &notes, out)
            }
            AuthCommand::Set { secret_version } => {
                let revision = operations.auth_set(secret_version)?;
                out.line(format!(
                    "Discord auth revision {revision:X}; Secrets version {secret_version:X}"
                ))
            }
        },
        CommandMode::Send {
            channel_id,
            text,
            files,
            reply_to,
        } => {
            let text = text
                .as_deref()
                .map(|text| crate::text_arg(text, "message text"))
                .transpose()?
                .unwrap_or_default();
            validate_reply_to(reply_to.as_deref())?;
            let attachments = load_attachments(&files)?;
            render::sent(
                &operations.send_reply(&channel_id, &text, &attachments, reply_to.as_deref())?,
                out,
            )
        }
        CommandMode::Read {
            channel_id,
            since,
            limit,
            descending,
        } => {
            let read = ReadOptions {
                channel_id,
                since,
                limit,
                descending,
            };
            read.validate()?;
            render::history(&operations.read(read)?, out)
        }
        CommandMode::Search {
            query,
            channel_id,
            literal,
            limit,
        } => render::search(
            &operations.search(channel_id.as_deref(), &query, literal, limit)?,
            out,
        ),
        CommandMode::Similar {
            text,
            channel_id,
            limit,
        } => render::search(
            &operations.similar(channel_id.as_deref(), &text, limit)?,
            out,
        ),
        CommandMode::Index => render::indexed(operations.index()?, out),
        CommandMode::Pull {
            channel_id,
            fetch_limit,
            reconcile_limit,
        } => {
            let pull = PullOptions {
                channel_id,
                fetch_limit: fetch_limit.clamp(1, 100),
                reconcile_limit: reconcile_limit.clamp(1, 100),
            };
            pull.validate()?;
            render::pull(&operations.pull(pull)?, out)
        }
        CommandMode::Channels {
            command: ChannelsCommand::List { guild },
        } => render::channels(&operations.channels_list(guild.as_deref())?, out),
        CommandMode::Channels {
            command: ChannelsCommand::Address {
                channel_id, people, ..
            },
        } => render::addressed(
            &[operations.address_channel(&channel_id, &people)?],
            &[],
            out,
        ),
        CommandMode::Channels {
            command: ChannelsCommand::Addressed,
        } => {
            let (channels, notes) = operations.channel_addressing()?;
            render::addressed(&channels, &notes, out)
        }
        CommandMode::Exclusive {
            command:
                ExclusiveCommand::Request {
                    channel_id,
                    persona,
                    duration,
                    wait,
                },
        } => {
            let (end, defaulted) = exclusive_until(duration.as_deref())?;
            let wait = wait
                .as_deref()
                .map(humantime::parse_duration)
                .transpose()
                .context("invalid --wait duration")?;
            let mut period = operations.request_exclusive_voice(&channel_id, &persona, end)?;
            let mut notes = Vec::new();
            if let Some(wait) = wait {
                (period, notes) = operations.wait_exclusive_applied(period.period, wait)?;
            }
            render::exclusive_voice(
                &[period],
                &notes,
                defaulted.then_some(DEFAULT_EXCLUSIVE),
                out,
            )
        }
        CommandMode::Exclusive {
            command:
                ExclusiveCommand::End {
                    channel_id,
                    persona,
                },
        } => {
            let ended = operations.end_exclusive_voice(&channel_id, &persona)?;
            if ended.is_empty() {
                return out.line(format!(
                    "{persona} has no active exclusive voice period in channel {channel_id}"
                ));
            }
            render::exclusive_voice(&ended, &[], None, out)
        }
        CommandMode::Exclusive {
            command: ExclusiveCommand::Status,
        } => {
            let (periods, notes) = operations.exclusive_voice_periods()?;
            render::exclusive_voice(&periods, &notes, None, out)
        }
    }
}

/// Resolve once per invocation; all nested faculties inherit this owner.
fn selected_storage(cli: &Cli) -> Result<Option<crate::storage::Storage>> {
    match &cli.pile {
        Some(pile) => cli
            .workspace
            .storage(pile.clone(), cli.key.clone())
            .map(Some),
        None if cli.workspace.workspace.is_some() => {
            bail!("workspace selection needs a pile (--pile or PILE)")
        }
        None => Ok(None),
    }
}

pub fn run() -> Result<()> {
    run_from(std::env::args_os())
}

pub fn run_from<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let mut cli = Cli::parse_from(args);
    match cli.command.take() {
        None => {
            Cli::command().print_help()?;
            println!();
            Ok(())
        }
        // The resident process runs in the foreground and writes its own log.
        Some(Command::Live(args)) => run_live(&cli, args),
        Some(command) => {
            // The collection commands cannot run without a pile: that is a
            // usage error, reported before anything else is looked at.
            if matches!(command, Command::Collection(_)) && cli.pile.is_none() {
                Cli::command()
                    .error(
                        ErrorKind::MissingRequiredArgument,
                        "the following required arguments were not provided:\n  --pile <PILE>",
                    )
                    .exit();
            }
            cli.command = Some(command);
            crate::cli::with_output("discord", |out| execute(cli, out))
        }
    }
}

/// `discord live`: the gateway session with intake, a voice connection, or
/// both.
fn run_live(cli: &Cli, args: LiveArgs) -> Result<()> {
    // The voice driver reports its own failures through tracing; RUST_LOG
    // (e.g. songbird=debug) makes them visible in the process's log.
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .try_init();
    }
    let LiveArgs {
        state,
        guild,
        voice_channel,
        announce,
        greeting,
        intake_channels,
        intake_dms,
        hear,
        hear_voice_messages_from,
        erlkonig_url,
        erlkonig_data_dir,
        erlkonig_workspace,
    } = args;
    // clap asks for --guild and --voice-channel together.
    let voice = guild.zip(voice_channel);
    #[cfg(not(feature = "discord-voice"))]
    {
        if voice.is_some() {
            bail!(NO_VOICE);
        }
        let _ = (announce, greeting);
    }
    #[cfg(not(feature = "discord-hearing"))]
    if hear {
        bail!(NO_HEARING);
    }
    #[cfg(not(feature = "discord-hearing"))]
    let _ = hear_voice_messages_from;
    // What is heard is stored through intake, which hearing therefore runs.
    let wants_intake = !intake_channels.is_empty() || intake_dms || hear;
    if voice.is_none() && !wants_intake {
        bail!(NOTHING_TO_RUN);
    }
    let owner_client = match (erlkonig_url, erlkonig_data_dir, erlkonig_workspace) {
        (Some(url), Some(data_dir), Some(workspace)) => {
            Some(super::live_bridge::OwnerDiscordClient::connect(
                &url, &data_dir, workspace,
            )?)
        }
        (None, None, None) => None,
        _ => bail!("--erlkonig-url, --erlkonig-data-dir, and --erlkonig-workspace must be passed together"),
    };
    let storage = if owner_client.is_some() {
        None
    } else {
        selected_storage(cli)?.map(|storage| storage.retained())
    };
    if voice.is_some() || hear {
        if let Some(storage) = &storage {
            storage.require_ambient_models("discord live voice/hearing")?;
        }
    }
    let state = StateDir::resolve(state.state_dir)?;
    // What was asked for or begun before now is judged by
    // `crate::discord::say_turn`, never blindly played.
    #[cfg(feature = "discord-voice")]
    let speaker_started = crate::discord::moment(crate::clock::now()?);
    // The voice plays the say requests of the discord collection and records
    // their outcomes there: it needs either an owner bridge or a writable pile.
    #[cfg(feature = "discord-voice")]
    if voice.is_some() && owner_client.is_none() && cli.pile.is_none() {
        bail!("the voice plays say requests from the pile; pass --pile or set PILE");
    }
    // Either borrow the running Erlkonig owner (zero persistent pile FD) or
    // share one local retained store for the life of the process.
    let local_discord = storage
        .as_ref()
        .map(|storage| Discord::with_storage(storage.clone()));
    let discord = match (&owner_client, &local_discord) {
        (Some(client), _) => Some(super::live_bridge::LiveDiscord::Owner(client.clone())),
        (None, Some(local)) => Some(super::live_bridge::LiveDiscord::Local(local.clone())),
        (None, None) => None,
    };
    #[cfg(feature = "discord-voice")]
    if let (Some(_), Some(discord)) = (voice, &discord) {
        discord.preflight_write().context(
            "the voice records say request outcomes in the discord collection, which cannot be \
             written",
        )?;
    }
    let token = match (&owner_client, cli_token(cli)?) {
        (_, Some(token)) if !token.is_empty() => token,
        (_, Some(_)) => bail!("empty Discord token"),
        (Some(client), None) => client.bot_token()?,
        (None, None) => require_token(cli, local_discord.as_ref())?,
    };
    // Intake that cannot write is off, loudly, and a voice connection runs
    // either way; without one, nothing is left to run.
    let off = |reason: String| -> Result<Option<Intake>> {
        if voice.is_none() {
            bail!("intake cannot run: {reason}");
        }
        eprintln!("[discord] intake is off: {reason}");
        Ok(None)
    };
    let intake = match (wants_intake, discord.clone()) {
        (false, _) => None,
        (true, None) => off("it needs a pile (--pile or PILE)".to_owned())?,
        (true, Some(discord)) => {
            let mut intake = Intake::new(
                discord,
                Box::new(Rest::new(token.clone())),
                intake_channels,
                intake_dms,
                state.intake(),
                intake::floor_at(std::time::SystemTime::now()),
            );
            // The voice channel this process joins is the one it publishes,
            // so it applies that channel's exclusive voice periods.
            if let Some((_, channel)) = voice {
                intake.apply_exclusive_voice_in(channel);
            }
            match intake.preflight() {
                Ok(()) => Some(intake),
                Err(error) => off(format!(
                    "the discord collection cannot be written: {error:#}"
                ))?,
            }
        }
    };
    // The model is the pile's: hearing reads Voxtral out of its model
    // collection, so it needs the pile as much as intake does.
    #[cfg(feature = "discord-hearing")]
    let hearing = match (hear, cli.pile.clone()) {
        (false, _) => None,
        (true, None) => bail!("hearing needs a pile (--pile or PILE)"),
        (true, Some(pile)) => Some(super::hearing::Config {
            pile,
            unstored: state.intake().join(intake::UNSTORED_SPEECH),
            // Wired to intake by `live::run`.
            voice_messages: None,
            voice_messages_from: hear_voice_messages_from
                .iter()
                .map(|user| user.get())
                .collect(),
        }),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start the async runtime")?;
    let outcome = runtime.block_on(live::run(Live {
        token,
        intake,
        #[cfg(feature = "discord-voice")]
        voice: voice.map(|(guild, channel)| super::voice::Config {
            guild,
            channel,
            announce,
            greeting,
            #[cfg(feature = "discord-hearing")]
            hearing,
            requests: super::say::SayQueue::new(
                discord
                    .clone()
                    .expect("the voice was refused without a pile"),
                channel,
                speaker_started,
            ),
            pile: cli.pile.clone(),
        }),
    }));
    // Whatever is still running (a download, say) does not hold the process
    // up past its own bounded shutdown.
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    match storage {
        Some(storage) => storage.finish(outcome),
        None => outcome,
    }
}

/// `discord hear`: a clip heard as the voice channel is.
#[cfg(feature = "discord-hearing")]
fn hear(pile: &std::path::Path, wav: &std::path::Path, out: &mut Out<'_>) -> Result<()> {
    let ogg = wav
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension, "ogg" | "oga" | "opus"));
    if ogg {
        let bytes = std::fs::read(wav).with_context(|| format!("read {}", wav.display()))?;
        let clip = super::voice_message::decode_ogg_opus(&bytes)
            .with_context(|| format!("decode {}", wav.display()))?;
        return super::hearing::hear_clip(pile, &clip, out);
    }
    // Panics on anything but a 16-bit mono WAV.
    let (clip, rate) = mary::models::f5::wav::read_pcm16_mono(wav);
    if rate as usize != super::hearing::RATE {
        bail!(
            "{} is at {rate} Hz; hearing takes {} Hz",
            wav.display(),
            super::hearing::RATE
        );
    }
    super::hearing::hear_clip(pile, &clip, out)
}

/// `discord say`: publish a say request for the voice channel into the
/// discord collection. Any build can ask; a `discord live` built with voice
/// and joined to the channel plays it.
fn say(
    cli: &Cli,
    guild: Option<NonZeroU64>,
    channel: NonZeroU64,
    persona: Option<&str>,
    text: &str,
    options: &crate::voice::options::SpeechOptions,
    out: &mut Out<'_>,
) -> Result<()> {
    options.validate()?;
    let storage = selected_storage(cli)?
        .ok_or_else(|| anyhow!("discord say publishes into the pile; pass --pile or set PILE"))?;
    let guild = guild.map(|guild| guild.to_string());
    let request = Discord::with_storage(storage).request_speech(
        guild.as_deref(),
        &channel.to_string(),
        text,
        options,
        persona,
    )?;
    out.line(format!(
        "say request {request:X} for voice channel {channel}"
    ))
}

/// `discord warm`: with `hear` the hearing model loaded and the voice's
/// reference clip transcribed, then the voice loaded and one line spoken,
/// with no Discord. Loading and running are what fill the caches a start
/// reads; everything is timed so a run of this after a switch candidate is
/// staged shows what the live start will pay.
///
/// Hearing goes first because the two models share one device and burn's
/// device settings take their default float type from whichever backend
/// touches the device first: after the voice (an f32 lane) has loaded, the
/// hearing model's activations come out F32 and its NVFP4 projections
/// refuse them. This is the order a live start produces too, with the
/// hearing thread's load ahead of the voice's.
#[cfg(feature = "discord-voice")]
fn warm(pile: Option<&std::path::Path>, text: &str, hear: bool, out: &mut Out<'_>) -> Result<()> {
    use crate::voice::synthesis::{ModelSources, Synthesizer};
    let synthesizer = Synthesizer::new(ModelSources::from_environment(pile));
    if hear {
        warm_hearing(pile, &synthesizer.sources, out)?;
    }
    let started = std::time::Instant::now();
    synthesizer.prime()?;
    out.line(format!(
        "voice loaded in {:.1} s",
        started.elapsed().as_secs_f64()
    ))?;
    let started = std::time::Instant::now();
    let clip = synthesizer.synthesize(text)?;
    out.line(format!(
        "spoke {:.1} s of audio in {:.1} s",
        clip.duration_seconds(),
        started.elapsed().as_secs_f64()
    ))
}

#[cfg(not(feature = "discord-voice"))]
fn warm(_: Option<&std::path::Path>, _: &str, _: bool, _: &mut Out<'_>) -> Result<()> {
    bail!(NO_VOICE)
}

/// `discord warm --hear`: the hearing model loaded as `live --hear` loads
/// it, and the voice's reference clip, read as the voice reads it (24 kHz),
/// heard once through the same transcriber the voice channel's utterances
/// go through.
#[cfg(all(feature = "discord-hearing", feature = "voice-breeze"))]
fn warm_hearing(
    pile: Option<&std::path::Path>,
    sources: &crate::voice::synthesis::ModelSources,
    out: &mut Out<'_>,
) -> Result<()> {
    use crate::voice::synthesis::ModelSources;
    use mary::models::breeze::reference::{decode_wav, read_wav, SAMPLE_RATE};
    let pile = pile.ok_or_else(|| anyhow!("hearing needs a pile (--pile or PILE)"))?;
    let clip = match sources {
        ModelSources::Breeze(source) => decode_wav(&source.read_reference()?.0)?,
        ModelSources::Qwen3Tts { reference_wav, .. } => read_wav(reference_wav)?,
        ModelSources::Invalid(error) => bail!("invalid speech configuration: {error}"),
    };
    super::hearing::warm(pile, &clip, SAMPLE_RATE, out)
}

#[cfg(not(all(feature = "discord-hearing", feature = "voice-breeze")))]
fn warm_hearing(
    _: Option<&std::path::Path>,
    _: &crate::voice::synthesis::ModelSources,
    _: &mut Out<'_>,
) -> Result<()> {
    bail!("warm --hear needs a build with the discord-hearing and voice-breeze features")
}

fn load_attachments(paths: &[PathBuf]) -> Result<Vec<SendAttachment>> {
    if paths.len() > MAX_SEND_ATTACHMENTS {
        bail!("at most {MAX_SEND_ATTACHMENTS} attachments per message");
    }
    let mut attachments = Vec::with_capacity(paths.len());
    let mut remaining = MAX_SEND_ATTACHMENT_BYTES;
    for path in paths {
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow!("attachment path needs a UTF-8 filename: {}", path.display()))?
            .to_owned();
        let file =
            fs::File::open(path).with_context(|| format!("open attachment {}", path.display()))?;
        if !file.metadata()?.is_file() {
            bail!("attachment must be a regular file: {}", path.display());
        }
        let mut bytes = Vec::new();
        file.take(remaining as u64 + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read attachment {}", path.display()))?;
        if bytes.len() > remaining {
            bail!("attachments exceed the 20 MiB total upload limit");
        }
        remaining -= bytes.len();
        attachments.push(SendAttachment {
            filename,
            media_type: crate::files::infer_media_type(path).to_owned(),
            bytes,
        });
    }
    Ok(attachments)
}

fn require_token(cli: &Cli, discord: Option<&Discord>) -> Result<String> {
    let token = cli_token(cli)?;
    let Some(token) = token else {
        let discord = discord.ok_or_else(|| anyhow!(
            "pile-backed Discord authentication needs --pile or PILE; existing callers may explicitly supply --token"
        ))?;
        return discord.token().map(|token| token.to_string());
    };
    if token.is_empty() {
        bail!("empty Discord token");
    }
    Ok(token)
}

fn cli_token(cli: &Cli) -> Result<Option<String>> {
    // Ambient host credentials are a legacy convenience, never a fallback
    // from a selected workspace's missing or unreadable Secrets role.
    let raw = cli.token.clone().or_else(|| {
        cli.workspace
            .workspace
            .is_none()
            .then(|| std::env::var("DISCORD_TOKEN").ok())
            .flatten()
    });
    raw.as_deref()
        .map(|raw| load_value_or_file_trimmed(raw, "Discord token"))
        .transpose()
}

fn load_value_or_file(raw: &str, label: &str) -> Result<String> {
    if let Some(path) = raw.strip_prefix('@') {
        if path == "-" {
            let mut value = String::new();
            std::io::stdin()
                .read_to_string(&mut value)
                .with_context(|| format!("read {label} from stdin"))?;
            return Ok(value);
        }
        return fs::read_to_string(path).with_context(|| format!("read {label} from {path}"));
    }
    Ok(raw.to_owned())
}

fn load_value_or_file_trimmed(raw: &str, label: &str) -> Result<String> {
    Ok(load_value_or_file(raw, label)?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::collection::CollectionStoreExt;
    use triblespace::core::metadata;
    use triblespace::prelude::*;

    #[test]
    fn workspace_token_precedence_is_process_local() {
        for case in ["legacy", "selected", "selected-explicit", "legacy-explicit"] {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .env("DISCORD_WORKSPACE_TOKEN_TEST", case)
                .env("DISCORD_TOKEN", "synthetic-ambient-token")
                .env(
                    "DISCORD_WORKSPACE_TEST_REVISION",
                    format!("{:X}", genid().id),
                )
                .args([
                    "--exact",
                    "discord::cli::tests::workspace_token_precedence_child",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{case}: {} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    #[test]
    fn workspace_token_precedence_child() {
        let Ok(case) = std::env::var("DISCORD_WORKSPACE_TOKEN_TEST") else {
            return;
        };
        let revision = std::env::var("DISCORD_WORKSPACE_TEST_REVISION").unwrap();
        let mut args = vec!["discord", "auth", "status"];
        if case.starts_with("selected") {
            // Exercise FACULTIES_WORKSPACE as well as the explicit flag.
            std::env::set_var("FACULTIES_WORKSPACE", &revision);
        }
        if case.ends_with("-explicit") {
            args.extend(["--token", "synthetic-explicit-token"]);
        }
        let cli = Cli::try_parse_from(args).unwrap();
        let token = cli_token(&cli).unwrap();
        let expected = match case.as_str() {
            "legacy" => Some("synthetic-ambient-token"),
            "selected" => None,
            "selected-explicit" | "legacy-explicit" => Some("synthetic-explicit-token"),
            _ => panic!("unknown fixture case"),
        };
        assert_eq!(token.as_deref(), expected);
    }

    #[test]
    fn workspace_help_and_exact_selector_do_not_open_bootstrap() {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("missing.pile");
        let key = directory.path().join("missing.key");
        let revision = format!("{:X}", genid().id);
        let args = [
            "discord",
            "--pile",
            pile.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--workspace",
            &revision,
        ];
        let cli = Cli::try_parse_from(args).unwrap();
        let mut help = String::new();
        execute(
            cli,
            &mut Out::new(&mut |part| {
                if let crate::out::Part::Text { text } = part {
                    help.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
        assert!(help.contains("--workspace"));
        assert!(!pile.exists());
        assert!(!key.exists());
        assert!(
            Cli::try_parse_from(["discord", "auth", "status", "--workspace", "label"]).is_err()
        );
        let cli =
            Cli::try_parse_from(["discord", "auth", "status", "--workspace", &revision]).unwrap();
        assert_eq!(
            cli.workspace.workspace,
            Some(crate::cli_workspace::parse_revision(&revision).unwrap())
        );
    }

    #[test]
    fn selected_say_and_live_auth_reuse_routes_and_never_fall_back_to_private_secrets() {
        use crate::schemas::{config::config, workspace as attrs};
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("node.pile");
        let key = directory.path().join("node.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let base = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let secret_role = crate::secrets::DEFAULT_SCOPE_ID;
        let routes = base
            .with_pile(|store, signer| {
                let policy = crate::collection_names::private_policy(signer.verifying_key());
                let discord = store
                    .collection("workspace discord", policy.clone())?
                    .handle();
                let secrets = store.collection("workspace secrets", policy)?.handle();
                Ok(std::collections::BTreeMap::from([
                    (crate::schemas::discord::DEFAULT_SCOPE_ID, discord),
                    (secret_role, secrets),
                ]))
            })
            .unwrap();
        let routed = base.clone().with_collections(routes.clone());
        let secret = crate::secrets::Secrets::with_storage(routed.clone())
            .add("bot", b"synthetic-workspace-token")
            .unwrap();
        Discord::with_storage(routed.clone())
            .auth_set(secret)
            .unwrap();
        let legacy_secret = crate::secrets::Secrets::with_storage(base.clone())
            .add("bot", b"synthetic-private-token")
            .unwrap();
        Discord::with_storage(base.clone())
            .auth_set(legacy_secret)
            .unwrap();
        for include_secrets in [true, false] {
            let revision = genid();
            let mut route_facts = Fragment::empty();
            for (role, root) in &routes {
                if include_secrets || *role != secret_role {
                    route_facts += entity! { config::anchor: *role, config::selects: *root };
                }
            }
            base.with_pile(|store, signer| {
                let config = store.collection(
                    crate::config::COLLECTION_NAME,
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?;
                store.commit(
                    config,
                    signer,
                    entity! { &revision @
                        metadata::tag: attrs::WORKSPACE, config::anchor: genid().id,
                        attrs::enrolled: true, metadata::name: "Synthetic",
                        attrs::workspace_route*: route_facts,
                    },
                )?;
                Ok(())
            })
            .unwrap();
            let revision = format!("{:X}", revision.id);
            let cli = Cli::try_parse_from([
                "discord",
                "--pile",
                pile.to_str().unwrap(),
                "--key",
                key.to_str().unwrap(),
                "--workspace",
                &revision,
                "say",
                "--voice-channel",
                "200000000000000201",
                "selected request",
            ])
            .unwrap();
            let storage = selected_storage(&cli).unwrap().unwrap().retained();
            let selected = Discord::with_storage(storage.clone());
            if include_secrets {
                assert_eq!(
                    require_token(&cli, Some(&selected)).unwrap(),
                    "synthetic-workspace-token"
                );
                storage.close().unwrap();
                execute(cli, &mut Out::new(&mut |_| Ok(()))).unwrap();
            } else {
                let error = require_token(&cli, Some(&selected)).unwrap_err();
                assert!(format!("{error:#}").contains("unconfigured"), "{error:#}");
            }
            storage.close().unwrap();
        }
        assert_eq!(
            Discord::with_storage(routed)
                .unsettled_speech("200000000000000201")
                .unwrap()
                .len(),
            1
        );
        assert!(Discord::with_storage(base)
            .unsettled_speech("200000000000000201")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn send_parses_repeatable_files_and_optional_text() {
        for args in [
            vec![
                "discord",
                "send",
                "1",
                "--file",
                "first.txt",
                "--file",
                "second.png",
            ],
            vec![
                "discord",
                "send",
                "1",
                "hello",
                "--file",
                "first.txt",
                "--file",
                "second.png",
            ],
            vec!["discord", "send", "1", "hello"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            let Some(Command::Collection(CommandMode::Send { text, files, .. })) = cli.command
            else {
                panic!("expected send")
            };
            assert_eq!(text.as_deref(), args.contains(&"hello").then_some("hello"));
            assert_eq!(files.len(), if args.contains(&"--file") { 2 } else { 0 });
        }
        let cli = Cli::try_parse_from(["discord", "send", "1", "yes", "--reply-to", "5"]).unwrap();
        let Some(Command::Collection(CommandMode::Send { reply_to, .. })) = cli.command else {
            panic!("expected send")
        };
        assert_eq!(reply_to.as_deref(), Some("5"));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("image.png");
        fs::write(&path, [0, 255, 10]).unwrap();
        let loaded = load_attachments(&[path]).unwrap();
        assert_eq!(loaded[0].filename, "image.png");
        assert_eq!(loaded[0].media_type, "image/png");
        assert_eq!(loaded[0].bytes, [0, 255, 10]);
        assert!(load_attachments(&[directory.path().to_owned()]).is_err());
    }

    #[test]
    fn say_parses_delivery_without_changing_message_send() {
        let cli = Cli::try_parse_from([
            "discord",
            "say",
            "--voice-channel",
            "2",
            "(laugh) Hello.",
            "--direction",
            "Warm, professional",
            "--cfg-scale",
            "2.5",
        ])
        .unwrap();
        let Some(Command::Say { text, options, .. }) = cli.command else {
            unreachable!()
        };
        assert_eq!(text, "(laugh) Hello.");
        assert_eq!(options.direction.as_deref(), Some("Warm, professional"));
        assert_eq!(options.cfg_scale, Some(2.5));
        assert!(Cli::try_parse_from([
            "discord",
            "say",
            "--voice-channel",
            "2",
            "hello",
            "--direction",
            "warm",
            "--clear-direction"
        ])
        .is_err());
        assert!(
            Cli::try_parse_from(["discord", "send", "1", "hello", "--direction", "warm"]).is_err()
        );
    }

    /// `discord say` publishes a request into the discord collection, with
    /// who asked, where and how, in any build and without a token or a
    /// model; the old folder queue is not touched.
    #[test]
    fn say_cli_publishes_a_request_without_auth_or_synthesis() {
        crate::test_support::clear_ambient_environment();
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("say.pile");
        let key = directory.path().join("say.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let cli = Cli::try_parse_from([
            "discord",
            "--pile",
            pile.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "say",
            "--voice-channel",
            "200000000000000201",
            "--guild",
            "200000000000000300",
            "--persona",
            "ada",
            "(sigh) Hello.",
            "--direction",
            "Warm",
            "--cfg-scale",
            "2.5",
        ])
        .unwrap();
        let mut printed = Vec::new();
        execute(
            cli,
            &mut Out::new(&mut |part| {
                if let crate::out::Part::Text { text } = part {
                    printed.push(text);
                }
                Ok(())
            }),
        )
        .unwrap();
        assert!(printed[0].starts_with("say request "), "{printed:?}");
        let pending = Discord::new(pile, Some(key))
            .unsettled_speech("200000000000000201")
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].text, "(sigh) Hello.");
        assert_eq!(pending[0].options.direction.as_deref(), Some("Warm"));
        assert_eq!(pending[0].options.cfg_scale, Some(2.5));
        assert!(!directory.path().join("say").exists());
    }

    #[test]
    fn live_and_say_parse_beside_the_collection_commands() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from([
            "discord",
            "--token",
            "t",
            "live",
            "--guild",
            "1",
            "--voice-channel",
            "2",
            "--intake-channel",
            "3",
            "--intake-channel",
            "4",
            "--intake-dms",
        ])
        .unwrap();
        let Some(Command::Live(live)) = cli.command else {
            panic!("live parses as live");
        };
        assert_eq!(
            live.guild
                .zip(live.voice_channel)
                .map(|(g, c)| (g.get(), c.get())),
            Some((1, 2))
        );
        assert_eq!(live.intake_channels.len(), 2);
        assert!(live.intake_dms);
        // A voice channel is nothing without its guild.
        assert!(Cli::try_parse_from(["discord", "live", "--voice-channel", "2"]).is_err());
        assert!(
            live.hear_voice_messages_from.is_empty(),
            "nobody's by default"
        );
        let voice = ["discord", "live", "--guild", "1", "--voice-channel", "2"];
        let cli = Cli::try_parse_from(voice.iter().chain(&[
            "--hear",
            "--hear-voice-messages-from",
            "5",
            "--hear-voice-messages-from",
            "6",
        ]))
        .unwrap();
        let Some(Command::Live(live)) = cli.command else {
            panic!("live parses as live");
        };
        assert_eq!(
            live.hear_voice_messages_from
                .iter()
                .map(|user| user.get())
                .collect::<Vec<_>>(),
            [5, 6]
        );
        // Voice messages are heard by the transcriber --hear loads.
        assert!(
            Cli::try_parse_from(voice.iter().chain(&["--hear-voice-messages-from", "5"])).is_err()
        );
        let cli = Cli::try_parse_from(["discord", "warm"]).unwrap();
        let Some(Command::Warm { text, hear }) = cli.command else {
            panic!("warm parses as warm");
        };
        assert_eq!((text.as_str(), hear), ("The voice is warm.", false));
        // Hearing is a switch beside the text, in either order.
        for args in [
            ["discord", "warm", "--hear", "hello"],
            ["discord", "warm", "hello", "--hear"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let Some(Command::Warm { text, hear }) = cli.command else {
                panic!("warm parses as warm");
            };
            assert_eq!((text.as_str(), hear), ("hello", true));
        }
        let cli = Cli::try_parse_from(["discord", "say", "--voice-channel", "2", "hello"]).unwrap();
        let Some(Command::Say {
            voice_channel,
            guild,
            text,
            options,
            ..
        }) = cli.command
        else {
            panic!("say parses as say");
        };
        assert!(options.is_default());
        assert_eq!(
            (voice_channel.get(), guild, text),
            (2, None, "hello".to_owned())
        );
        // The folder queue is gone: say has no state directory.
        assert!(Cli::try_parse_from([
            "discord",
            "say",
            "--voice-channel",
            "2",
            "--state-dir",
            "/s",
            "x"
        ])
        .is_err());
        let cli = Cli::try_parse_from(["discord", "channels", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Collection(CommandMode::Channels { .. }))
        ));
        let cli = Cli::try_parse_from([
            "discord",
            "exclusive",
            "request",
            "100000000000000230",
            "--persona",
            "kit",
            "--for",
            "90m",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Collection(CommandMode::Exclusive {
                command: ExclusiveCommand::Request { ref persona, duration: Some(ref d), .. },
            })) if persona == "kit" && d == "90m"
        ));
        // The shared flags go before or after the subcommand.
        for args in [
            [
                "discord",
                "--token",
                "t",
                "--pile",
                "/p",
                "live",
                "--intake-dms",
            ],
            [
                "discord",
                "live",
                "--token",
                "t",
                "--pile",
                "/p",
                "--intake-dms",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(cli.token.as_deref(), Some("t"));
            assert_eq!(cli.pile, Some(PathBuf::from("/p")));
        }
        let cli = Cli::try_parse_from(["discord", "read", "--pile", "/p", "--token", "t"]).unwrap();
        assert_eq!(cli.pile, Some(PathBuf::from("/p")));
    }

    /// Hearing is a switch, and nobody to name: whoever is in the voice
    /// channel is heard, with the model the pile's model collection holds.
    /// There is no list of users to hear, no model path and no tokenizer.
    #[test]
    fn live_hears_the_voice_channel_with_the_piles_model() {
        let cli = Cli::try_parse_from([
            "discord",
            "live",
            "--guild",
            "1",
            "--voice-channel",
            "2",
            "--hear",
        ])
        .unwrap();
        let Some(Command::Live(live)) = cli.command else {
            panic!("live parses as live");
        };
        assert!(live.hear);
        assert!(Cli::try_parse_from(["discord", "live", "--hear"]).is_err());
        for gone in [
            &["--hear-user", "3"][..],
            &["--hear-tokenizer", "/m/tekken.json"],
            &["--hear-model", "/m/voxtral.pile"],
        ] {
            let args = ["discord", "live", "--guild", "1", "--voice-channel", "2"];
            assert!(Cli::try_parse_from(args.iter().chain(gone)).is_err());
        }
    }

    /// `discord live` names only what this build can run, and a build without
    /// voice says so for `--voice-channel` before it needs a token or touches
    /// the state directory; with voice, it refuses to join without the pile
    /// its say requests are in.
    #[test]
    fn live_and_say_answer_for_what_this_build_can_run() {
        let live = |args: &[&str]| {
            let mut cli = Cli::try_parse_from(args).unwrap();
            let Some(Command::Live(live)) = cli.command.take() else {
                panic!("live parses as live");
            };
            run_live(&cli, live).unwrap_err().to_string()
        };
        let nothing = live(&["discord", "live", "--state-dir", "/nonexistent"]);
        assert!(nothing.starts_with("nothing to run"), "{nothing}");
        assert!(nothing.contains("--intake-channel"), "{nothing}");
        assert_eq!(
            nothing.contains("--voice-channel"),
            cfg!(feature = "discord-voice"),
            "{nothing}"
        );
        #[cfg(not(feature = "discord-voice"))]
        {
            let voice = live(&[
                "discord",
                "live",
                "--state-dir",
                "/nonexistent",
                "--guild",
                "1",
                "--voice-channel",
                "2",
            ]);
            assert_eq!(voice, NO_VOICE);
        }
        #[cfg(feature = "discord-voice")]
        {
            crate::test_support::clear_ambient_environment();
            let voice = live(&[
                "discord",
                "live",
                "--state-dir",
                "/nonexistent",
                "--guild",
                "1",
                "--voice-channel",
                "2",
            ]);
            assert!(voice.contains("say requests from the pile"), "{voice}");
        }
    }

    #[test]
    fn permanent_cli_has_one_fixed_collection_identity() {
        let command = Cli::command();
        for forbidden in ["scope", "branch", "branch_id", "head", "repair"] {
            assert!(!command
                .get_arguments()
                .any(|argument| argument.get_id() == forbidden));
        }
    }
}

/// When an exclusive period asked for now with `duration` ends, and whether
/// that was the default ([`DEFAULT_EXCLUSIVE`]).
pub fn exclusive_until(duration: Option<&str>) -> Result<(hifitime::Epoch, bool)> {
    let defaulted = duration.is_none();
    let raw = duration.unwrap_or(DEFAULT_EXCLUSIVE);
    let length = humantime::parse_duration(raw)
        .map_err(|error| anyhow::anyhow!("invalid duration {raw:?}: {error}"))?;
    anyhow::ensure!(
        !length.is_zero(),
        "an exclusive period must last longer than nothing"
    );
    let end = crate::clock::now()? + hifitime::Duration::from(length);
    Ok((end, defaulted))
}
