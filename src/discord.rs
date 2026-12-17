mod access;
mod commands;
mod playback;
#[cfg(test)]
mod registration_tests;
mod responses;
mod sessions;

use access::ensure_installation_is_a_boundary;
use commands::{RETIRED_COMMANDS, command_definitions, help_text};
use responses::{
    Audience, command_audience, followup_message, no_mentions, response_message, update_message,
};
use sessions::{GuildSession, RunningSession};

use crate::shutdown::shutdown_signal;
use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use secrecy::ExposeSecret;
use serenity::{
    async_trait,
    builder::{
        CreateActionRow, CreateAttachment, CreateAutocompleteResponse, CreateButton, CreateEmbed,
        CreateEmbedAuthor, CreateEmbedFooter, CreateInteractionResponse, CreateMessage,
        EditInteractionResponse,
    },
    client::ClientBuilder,
    client::{Context, EventHandler},
    gateway::{ConnectionStage, ShardStageUpdateEvent},
    http::{Http, HttpBuilder},
    model::application::{
        Command, CommandDataOptionValue, CommandInteraction, ComponentInteraction, Interaction,
    },
    model::gateway::Ready,
    model::id::{ChannelId, GuildId, UserId},
    model::voice::VoiceState,
};
use songbird::{SerenityInit, Songbird};
use tokio::{
    sync::Mutex,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::{
    audio::AudioPipeline,
    config::{Config, GuildConfig, MAX_VOLUME_PERCENT},
    observability::{ObservabilityServer, ObservabilityState, start_observability},
    player::{
        Duplicates, Hold, Placement, PlaybackDirective, PlayerSnapshot, QueueItem, Release,
        RepeatMode, ShuffleChange, SkipVerdict, StopWhen,
    },
    source::{Playlist, SourceResolver, TrackMetadata, YouTubeResolver},
    suggest::Suggestions,
    voice::{SongbirdVoice, VoiceGatewayFactory},
};

const SEARCH_SELECTION_TTL: Duration = Duration::from_secs(120);
const MAX_PENDING_SEARCHES: usize = 128;

/// The colour on every Auxide embed, so a channel reads them as one voice.
const EMBED_COLOUR: u32 = 0x00B5_732E;

// Discord's own embed limits are 256 characters for a title, 2048 for a footer,
// and 4096 for a description. Auxide stays well inside all three, because a
// title long enough to reach the limit is unreadable before it is rejected.
const EMBED_TITLE_CHARS: usize = 200;
const EMBED_FOOTER_CHARS: usize = 100;
const EMBED_DESCRIPTION_CHARS: usize = 3_800;

/// Shared budget for saved queues, including the 1,000-track configuration.
const MAX_QUEUE_FILE_BYTES: usize = 1024 * 1024;

/// Registers the complete Auxide command set for this application.
///
/// Registration is deliberately separate from normal startup. It replaces only this
/// application's own commands and never creates channels or roles.
///
/// Commands are registered globally, so a server added later needs no further
/// action here. Discord can take up to an hour to propagate a *change* to the
/// global set, though a newly installed server receives the current set at once.
///
/// `clear_guild` additionally removes leftover per-server commands from one
/// server, for a server no longer named in configuration.
///
/// # Errors
///
/// Returns an error when a guild ID is zero, the token cannot be loaded, the application is publicly
/// installable while every server is served, or Discord rejects a command
/// definition.
pub async fn register_commands(config: &Config, clear_guild: Option<u64>) -> Result<()> {
    let token = config
        .load_discord_token()
        .context("failed to load the Discord token")?;
    let http = build_http(token.expose_secret(), None);
    register_with_http(config, clear_guild, &http).await
}

async fn register_with_http(config: &Config, clear_guild: Option<u64>, http: &Http) -> Result<()> {
    // Validate every cleanup target before the first request. Serenity
    // rejects zero when constructing a GuildId, after the global write.
    let stale: BTreeSet<u64> = config
        .discord
        .guilds
        .iter()
        .map(|guild| guild.guild_id)
        .chain(clear_guild)
        .collect();
    if stale.contains(&0) {
        bail!("guild ID must be greater than zero");
    }

    // Every command route is built from the application id, and `Http::new`
    // leaves it unset. A normal run receives it on the gateway's Ready event,
    // but registration deliberately never opens a gateway, so resolve the
    // identity behind this token directly.
    let application = http
        .get_current_application_info()
        .await
        .context("failed to identify the Discord application behind this token")?;
    http.set_application_id(application.id);
    ensure_installation_is_a_boundary(config, application.bot_public)?;

    // Registering globally is what lets a newly installed server work without
    // anyone editing configuration: Discord offers an application's global
    // commands everywhere it is installed, including servers added later.
    let registered = Command::set_global_commands(http, command_definitions())
        .await
        .context("failed to register global commands")?;
    tracing::info!(commands = registered.len(), "registered global commands");

    // Earlier versions registered per server. Those survive independently of
    // the global set and would show up beside it as duplicates, so clear the
    // ones we still know to look for.
    for guild_id in stale {
        GuildId::new(guild_id)
            .set_commands(http, Vec::new())
            .await
            .with_context(|| format!("failed to clear guild commands in {guild_id}"))?;
        tracing::info!(guild_id, "cleared guild-scoped commands");
    }
    Ok(())
}

/// Runs the long-lived Discord gateway, voice workers, and private observability server.
///
/// # Errors
///
/// Returns an error when startup fails or the Discord client exits unexpectedly.
pub async fn run(config: Config) -> Result<()> {
    run_with(config, Overrides::default()).await
}

/// What `run` reaches outside this process, and a way to replace it.
///
/// Every field is empty in production. A test fills them to run the real
/// runtime — the real gateway handling, the real command dispatch, the real
/// interaction lifecycle — against a Discord that does not exist, a source that
/// answers from memory, and a voice channel that only records what it was told.
#[derive(Default)]
pub struct Overrides {
    pub source: Option<Arc<dyn SourceResolver>>,
    pub voice: Option<Arc<dyn VoiceGatewayFactory>>,
    /// Where Discord's HTTP API lives, when it is not Discord.
    ///
    /// Serenity asks this for the gateway address too, so redirecting it is
    /// enough to redirect the websocket as well.
    pub api_base: Option<String>,
}

/// Runs the bot with some of what it reaches outside this process replaced.
///
/// # Errors
///
/// Returns whatever [`run`] would, since this is the body of it.
pub async fn run_with(config: Config, overrides: Overrides) -> Result<()> {
    let config = Arc::new(config);
    let token = config
        .load_discord_token()
        .context("failed to load the Discord token")?;

    // Check before opening a listener or a gateway, so an application that
    // anyone could add never reaches the point of accepting commands.
    let application = build_http(token.expose_secret(), overrides.api_base.as_deref())
        .get_current_application_info()
        .await
        .context("failed to identify the Discord application behind this token")?;
    ensure_installation_is_a_boundary(&config, application.bot_public)?;
    tracing::info!(
        application = %application.name,
        "resolved the Discord application"
    );

    let cancellation = CancellationToken::new();
    let observability = ObservabilityState::default();
    let observability_server = start_observability(
        config.observability.listen_address,
        observability.clone(),
        cancellation.child_token(),
    )
    .await
    .context("failed to start the observability listener")?;
    tracing::info!(address = %observability_server.local_address, "observability listener ready");

    let voice = Songbird::serenity();
    let resolver = overrides.source.unwrap_or_else(|| {
        Arc::new(YouTubeResolver::new(
            config.youtube.clone(),
            &config.playback,
        ))
    });
    let voice_factory = match overrides.voice {
        Some(factory) => factory,
        None => Arc::new(SongbirdVoice::new(
            Arc::clone(&voice),
            AudioPipeline::new(Arc::clone(&resolver), config.playback.output_volume)?,
        )),
    };
    let runtime = Arc::new(BotRuntime::new(
        Arc::clone(&config),
        resolver,
        voice_factory,
        observability.clone(),
        cancellation.child_token(),
    ));
    let handler = DiscordHandler {
        runtime: Arc::clone(&runtime),
    };
    let intents = serenity::model::gateway::GatewayIntents::GUILDS
        | serenity::model::gateway::GatewayIntents::GUILD_VOICE_STATES;
    let mut client = ClientBuilder::new_with_http(
        build_http(token.expose_secret(), overrides.api_base.as_deref()),
        intents,
    )
    .event_handler(handler)
    .register_songbird_with(Arc::clone(&voice))
    .await
    .context("failed to construct the Discord client")?;
    let shard_manager = Arc::clone(&client.shard_manager);
    let mut client_task = tokio::spawn(async move { client.start().await });

    let client_result = tokio::select! {
        result = &mut client_task => Some(result),
        signal = shutdown_signal() => {
            tracing::info!(signal, "shutdown requested");
            None
        }
    };

    observability.set_ready(false);
    observability.set_discord_connected(false);
    runtime.shutdown().await;
    shard_manager.shutdown_all().await;
    cancellation.cancel();

    if client_result.is_none()
        && time::timeout(Duration::from_secs(5), &mut client_task)
            .await
            .is_err()
    {
        tracing::warn!("Discord client did not stop within five seconds");
        client_task.abort();
    }
    wait_observability(observability_server).await?;

    if let Some(result) = client_result {
        match result {
            Ok(Ok(())) => bail!("Discord client stopped unexpectedly"),
            Ok(Err(error)) => return Err(error).context("Discord client failed"),
            Err(error) => return Err(error).context("Discord client task failed"),
        }
    }
    Ok(())
}

async fn wait_observability(server: ObservabilityServer) -> Result<()> {
    time::timeout(Duration::from_secs(5), server.wait())
        .await
        .context("observability server did not stop within five seconds")??;
    Ok(())
}

/// Builds an HTTP client, optionally pointed somewhere other than Discord.
///
/// The rate limiter goes off with a redirected base, because it is Discord's
/// budget it is tracking and a local stand-in has none.
fn build_http(token: &str, api_base: Option<&str>) -> Http {
    let mut builder = HttpBuilder::new(token);
    if let Some(base) = api_base {
        builder = builder.proxy(base).ratelimiter_disabled(true);
    }
    builder.build()
}

struct DiscordHandler {
    runtime: Arc<BotRuntime>,
}

#[async_trait]
impl EventHandler for DiscordHandler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        self.runtime.observability.set_discord_connected(true);
        self.runtime.observability.set_ready(true);
        tracing::info!(bot_user = %ready.user.name, "Discord gateway is ready");
    }

    async fn shard_stage_update(&self, _ctx: Context, event: ShardStageUpdateEvent) {
        let connected = event.new == ConnectionStage::Connected;
        self.runtime.observability.set_discord_connected(connected);
        self.runtime.observability.set_ready(connected);
        tracing::info!(
            shard = event.shard_id.get(),
            old = ?event.old,
            new = ?event.new,
            "Discord shard stage changed"
        );
    }

    async fn guild_delete(
        &self,
        _ctx: Context,
        guild: serenity::all::UnavailableGuild,
        _full: Option<serenity::all::Guild>,
    ) {
        if !guild.unavailable {
            self.runtime.retire_session(guild.id.get()).await;
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        self.runtime.handle_interaction(&ctx, interaction).await;
    }

    async fn voice_state_update(&self, ctx: Context, old: Option<VoiceState>, new: VoiceState) {
        let Some(guild_id) = new
            .guild_id
            .or_else(|| old.as_ref().and_then(|old| old.guild_id))
        else {
            return;
        };
        let bot = ctx.cache.current_user().id;
        if new.user_id == bot
            && let Some(from) = old.and_then(|state| state.channel_id)
            && Some(from) != new.channel_id
            && let Some(session) = self.runtime.existing_session(guild_id.get()).await
        {
            let observed = requester_voice_channel(&ctx, guild_id.get(), bot);
            let _ = session.player.voice_moved(from.get(), observed).await;
        }
        self.runtime.handle_voice_state_update(&ctx, guild_id).await;
    }
}

struct BotRuntime {
    config: Arc<Config>,
    resolver: Arc<dyn SourceResolver>,
    suggestions: Suggestions,
    voice_factory: Arc<dyn VoiceGatewayFactory>,
    /// Guild players, created when a server first uses Auxide.
    ///
    /// These used to be built up front from the configured guild list. Without
    /// such a list there is nothing to enumerate at startup, and creating an
    /// actor, a worker, and a queue for every server the bot merely sits in
    /// would pay for servers that never issue a command.
    // A vacant value reserves the guild while its old voice worker leaves.
    sessions: Mutex<HashMap<u64, Option<RunningSession>>>,
    pending_searches: Mutex<HashMap<Uuid, PendingSearch>>,
    observability: ObservabilityState,
    cancellation: CancellationToken,
}

/// The part of a message that is the same whichever route it takes to Discord.
///
/// An interaction reply, a follow-up, and an unprompted post are three
/// different builders, and every one of them can carry this.
#[derive(Clone, Debug, Default)]
struct Announcement {
    content: String,
    embeds: Vec<CreateEmbed>,
}

impl Announcement {
    fn text(content: impl Into<String>) -> Self {
        Self {
            content: bounded_message(content.into()),
            embeds: Vec::new(),
        }
    }

    /// A card with no sentence above it.
    ///
    /// The embed already names the track, who queued it, and where it landed,
    /// so a line of prose repeating that is the same message twice.
    fn card(embed: CreateEmbed) -> Self {
        Self {
            content: String::new(),
            embeds: vec![embed],
        }
    }
}

/// Posts the things nobody asked for.
///
/// A track that failed and a channel everyone left are events, not answers:
/// there is no interaction to reply to, so these are ordinary messages and need
/// a channel to send them to and permission to send them there. Both can be
/// absent, and both being absent is a supported way to run Auxide — it is the
/// behaviour every version before this one had.
#[derive(Clone)]
struct Announcer {
    http: Arc<Http>,
    config: Arc<Config>,
}

impl Announcer {
    /// Reports whether this server wants each track named as it starts.
    fn announces_tracks(&self, guild_id: u64) -> bool {
        self.config
            .guild(guild_id)
            .is_some_and(|guild| guild.announce_tracks)
    }

    /// Describes how long an idle session is kept.
    fn idle_hold(&self) -> String {
        idle_hold(&self.config)
    }

    fn idle_disconnect_notice(&self, hold: Option<Hold>) -> Announcement {
        let duration = self.idle_hold();
        let message = match hold {
            Some(Hold::Requested) => format!(
                "Playback was paused for {duration}, so I cleared the queue and left the voice channel."
            ),
            Some(Hold::Abandoned) => format!(
                "No one returned for {duration}, so I cleared the queue and left the voice channel."
            ),
            None => format!("The queue was empty for {duration}, so I left the voice channel."),
        };
        Announcement::text(message)
    }

    /// Posts to a server's announcement channel, if it has one.
    ///
    /// `origin` is where the request that started the session came from, used
    /// when no channel is configured. Failure is logged and never propagated:
    /// every caller is in the middle of something that matters more than the
    /// message, and a server that has not granted **Send Messages** should keep
    /// playing music rather than fail.
    async fn announce(&self, guild_id: u64, origin: Option<u64>, announcement: Announcement) {
        let Some(channel_id) = announcement_channel(self.config.guild(guild_id), origin) else {
            tracing::debug!(guild_id, "no announcement channel for this server");
            return;
        };
        let message = CreateMessage::new()
            .content(announcement.content)
            .embeds(announcement.embeds)
            .allowed_mentions(no_mentions());
        if let Err(error) = ChannelId::new(channel_id)
            .send_message(&self.http, message)
            .await
        {
            tracing::warn!(
                %error,
                guild_id,
                channel_id,
                "failed to announce; check that Auxide may send messages there"
            );
        }
    }
}

#[derive(Clone, Debug)]
struct PendingSearch {
    duplicates: Duplicates,
    placement: Placement,
    created_at: Instant,
    guild_id: u64,
    response_channel_id: u64,
    voice_channel_id: u64,
    user_id: u64,
    tracks: Vec<TrackMetadata>,
}

#[derive(Debug)]
struct InteractionReply {
    content: String,
    embeds: Vec<CreateEmbed>,
    attachments: Vec<CreateAttachment>,
    components: Vec<CreateActionRow>,
    /// A second, channel-visible message to post alongside a private answer.
    ///
    /// A search picker has to stay private while the choice made with it does
    /// not, and one interaction cannot answer twice with different audiences.
    announcement: Option<Announcement>,
}

impl InteractionReply {
    fn message(content: impl Into<String>) -> Self {
        Self {
            content: bounded_message(content.into()),
            embeds: Vec::new(),
            attachments: Vec::new(),
            components: Vec::new(),
            announcement: None,
        }
    }

    fn attaching(mut self, attachment: CreateAttachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    fn from(announcement: Announcement) -> Self {
        Self {
            content: announcement.content,
            embeds: announcement.embeds,
            attachments: Vec::new(),
            components: Vec::new(),
            announcement: None,
        }
    }

    fn announcing(mut self, announcement: Announcement) -> Self {
        self.announcement = Some(announcement);
        self
    }
}

impl BotRuntime {
    fn new(
        config: Arc<Config>,
        resolver: Arc<dyn SourceResolver>,
        voice_factory: Arc<dyn VoiceGatewayFactory>,
        observability: ObservabilityState,
        cancellation: CancellationToken,
    ) -> Self {
        observability.set_guild_players(0);
        Self {
            config,
            suggestions: Suggestions::new(Arc::clone(&resolver)),
            resolver,
            voice_factory,
            sessions: Mutex::new(HashMap::new()),
            pending_searches: Mutex::new(HashMap::new()),
            observability,
            cancellation,
        }
    }

    async fn suggest(&self, ctx: &Context, autocomplete: &CommandInteraction) {
        let choices = match autocomplete.data.autocomplete().filter(|option| {
            option.name == "query" && self.check_command_access(autocomplete).is_ok()
        }) {
            Some(option) => self.suggestions.for_query(option.value).await,
            None => Vec::new(),
        };
        let mut response = CreateAutocompleteResponse::new();
        for (name, value) in choices {
            response = response.add_string_choice(name, value);
        }
        let answered = autocomplete
            .create_response(&ctx.http, CreateInteractionResponse::Autocomplete(response))
            .await;
        self.observability.record_interaction(answered.is_ok());
        if let Err(error) = answered {
            tracing::warn!(%error, "failed to answer an autocomplete interaction");
        }
    }

    fn announcer(&self, http: &Arc<Http>) -> Announcer {
        Announcer {
            http: Arc::clone(http),
            config: Arc::clone(&self.config),
        }
    }

    /// Ends the session once the last person leaves the channel Auxide is in.
    ///
    /// Playing to an empty channel holds a voice connection and burns bandwidth
    /// for an audience of nobody, and the idle timer never fires while a track
    /// is still running, so nothing else would end it.
    async fn handle_voice_state_update(&self, ctx: &Context, guild_id: GuildId) {
        let Some(session) = self.existing_session(guild_id.get()).await else {
            return;
        };
        let Some(seen) = occupied_voice_channel(ctx, guild_id, None) else {
            return;
        };

        if session.player.playback_target().1 != Some(seen.channel_id) {
            // A join may still be preparing in a different room.
            return;
        }
        let attended = !seen.listeners.is_empty();
        let _ = session
            .player
            .retain_voters(seen.channel_id, seen.listeners)
            .await;
        if attended {
            // Somebody walked back in. This lifts only a hold the room emptying
            // put there, so a pause anybody asked for survives being alone.
            match session.player.release(Release::OnlyAbandoned).await {
                Ok(transition) if transition.directive == PlaybackDirective::Resume => {
                    tracing::info!(guild_id = guild_id.get(), "somebody came back");
                }
                _ => {}
            }
            return;
        }

        // Nobody is listening. Holding rather than stopping keeps a queue
        // somebody spent an evening on through a trip to the kitchen, and the
        // countdown it starts is what ends a room nobody comes back to.
        let origin = session
            .player
            .snapshot()
            .await
            .ok()
            .and_then(|snapshot| snapshot.text_channel_id);
        if session.player.hold(Hold::Abandoned).await.is_err() {
            // Nothing was playing to hold, so the countdown an emptied queue
            // already started is what ends this.
            return;
        }
        tracing::info!(
            guild_id = guild_id.get(),
            channel_id = seen.channel_id,
            "paused an empty voice channel"
        );
        self.announcer(&ctx.http)
            .announce(
                guild_id.get(),
                origin,
                Announcement::text(format!(
                    "Everyone left, so I paused. I’ll resume if someone returns. The idle timeout is {}.",
                    idle_hold(&self.config)
                )),
            )
            .await;
    }

    async fn handle_interaction(&self, ctx: &Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(command) => self.handle_command(ctx, &command).await,
            Interaction::Component(component) => self.handle_component(ctx, &component).await,
            Interaction::Autocomplete(autocomplete) => {
                self.suggest(ctx, &autocomplete).await;
            }
            Interaction::Ping(ping) => {
                let result = ctx
                    .http
                    .create_interaction_response(
                        ping.id,
                        &ping.token,
                        &CreateInteractionResponse::Pong,
                        Vec::new(),
                    )
                    .await;
                self.observability.record_interaction(result.is_ok());
                if let Err(error) = result {
                    tracing::warn!(%error, "failed to acknowledge ping interaction");
                }
            }
            Interaction::Modal(modal) => {
                let result = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(response_message(
                            "Auxide does not use modal interactions.",
                        )),
                    )
                    .await;
                self.observability.record_interaction(result.is_ok());
                if let Err(error) = result {
                    tracing::warn!(%error, "failed to acknowledge modal interaction");
                }
            }
            _ => {}
        }
    }

    async fn handle_command(&self, ctx: &Context, command: &CommandInteraction) {
        let audience = command_audience(command);
        let deferred = match audience {
            Audience::Channel => command.defer(&ctx.http).await,
            Audience::Requester => command.defer_ephemeral(&ctx.http).await,
        };
        if let Err(error) = deferred {
            self.observability.record_interaction(false);
            tracing::warn!(%error, command = %command.data.name, "failed to defer interaction");
            return;
        }

        let reply = match self.dispatch_command(ctx, command).await {
            Ok(reply) => reply,
            Err(error) => {
                tracing::warn!(%error, command = %command.data.name, "command failed");
                self.refuse_command(ctx, command, audience, &error).await;
                return;
            }
        };
        // A direct URL normally gets a public card. Only the requester should
        // see a duplicate prompt, just like a private search picker.
        if audience == Audience::Channel && !reply.components.is_empty() {
            if let Err(error) = command.delete_response(&ctx.http).await {
                // A follow-up can inherit the original public deferral until it is removed.
                self.observability.record_interaction(false);
                tracing::warn!(%error, "failed to withdraw the public placeholder");
                return;
            }
            let result = command
                .create_followup(
                    &ctx.http,
                    followup_message(reply.content)
                        .ephemeral(true)
                        .components(reply.components),
                )
                .await;
            self.observability.record_interaction(result.is_ok());
            if let Err(error) = result {
                tracing::warn!(%error, "failed to send private confirmation");
            }
            return;
        }
        let mut edit = EditInteractionResponse::new()
            .content(reply.content)
            .embeds(reply.embeds)
            .components(reply.components)
            .allowed_mentions(no_mentions());
        for attachment in reply.attachments {
            edit = edit.new_attachment(attachment);
        }
        let response = command.edit_response(&ctx.http, edit).await;
        self.observability.record_interaction(response.is_ok());
        if let Err(error) = response {
            tracing::warn!(%error, command = %command.data.name, "failed to edit interaction response");
        }
    }

    /// Answers a failed command privately, whoever its success would have been for.
    ///
    /// Refusals name missing authorization and absent voice channels, which is
    /// the requester's business alone. A command whose answer was going to be
    /// public has already been acknowledged in the channel, so the placeholder
    /// Discord is showing there has to be withdrawn before answering again.
    async fn refuse_command(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        audience: Audience,
        error: &anyhow::Error,
    ) {
        let content = format!("Unable to complete that command: {error}");
        let response = if audience == Audience::Channel {
            if let Err(error) = command.delete_response(&ctx.http).await {
                tracing::warn!(%error, command = %command.data.name, "failed to withdraw the public placeholder");
            }
            command
                .create_followup(&ctx.http, followup_message(content).ephemeral(true))
                .await
                .map(|_| ())
        } else {
            command
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new()
                        .content(bounded_message(content))
                        .allowed_mentions(no_mentions()),
                )
                .await
                .map(|_| ())
        };
        self.observability.record_interaction(false);
        if let Err(error) = response {
            tracing::warn!(%error, command = %command.data.name, "failed to report a refused command");
        }
    }

    async fn dispatch_command(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<InteractionReply> {
        // Discord keeps offering a command until the guild's copy is replaced,
        // so a withdrawn one stays clickable for a while after it stops being
        // registered. Refusing here is what makes the withdrawal true straight
        // away, and says so rather than failing somewhere further in.
        if RETIRED_COMMANDS.contains(&command.data.name.as_str()) {
            bail!(
                "`/{}` has been removed. Auxide does not support seeking.",
                command.data.name
            );
        }
        if command.data.name == "help" {
            self.check_command_access(command)?;
            return Ok(Self::help());
        }
        let authorization = self.authorize_command(ctx, command).await?;
        match command.data.name.as_str() {
            "play" | "play-next" => self.play(ctx, command, authorization).await,
            "queue" => self.queue(command, authorization).await,
            "clear" => self.clear(ctx, authorization).await,
            "history" => self.history(command, authorization).await,
            "export" => self.export(authorization).await,
            "import" => self.import(ctx, command, authorization).await,
            "remove" => self.remove(ctx, command, authorization).await,
            "move" => self.move_track(ctx, command, authorization).await,
            "skip" => self.skip(ctx, command, authorization).await,
            "join" => self.join(authorization).await,
            "leave" => self.leave(ctx, authorization).await,
            "stop" => self.stop(ctx, command, authorization).await,
            "fairqueue" => self.fair_queue(ctx, command, authorization).await,
            "shuffle" => self.shuffle(ctx, command, authorization).await,
            "repeat" => self.repeat(ctx, command, authorization).await,
            "now-playing" => Self::now_playing(&authorization.session).await,
            "pause" => self.set_paused(ctx, authorization, true).await,
            "resume" => self.set_paused(ctx, authorization, false).await,
            "volume" => self.volume(ctx, command, authorization).await,
            other => bail!("unsupported command {other:?}"),
        }
    }

    async fn authorize_command(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<Authorization> {
        let guild_id = self.check_command_access(command)?;
        self.authorization(ctx, guild_id, command.channel_id.get(), command.user.id)
            .await
    }

    fn check_command_access(&self, command: &CommandInteraction) -> Result<u64> {
        let guild_id = command
            .guild_id
            .context("Auxide commands are available only in configured servers")?
            .get();
        self.check_access(
            guild_id,
            command.channel_id.get(),
            command.user.id,
            &member_roles(command.member.as_deref())?,
        )?;
        Ok(guild_id)
    }

    async fn authorize_component(
        &self,
        ctx: &Context,
        component: &ComponentInteraction,
    ) -> Result<Authorization> {
        let guild_id = component
            .guild_id
            .context("Auxide controls are available only in configured servers")?;
        self.check_access(
            guild_id.get(),
            component.channel_id.get(),
            component.user.id,
            &member_roles(component.member.as_ref())?,
        )?;
        self.authorization(
            ctx,
            guild_id.get(),
            component.channel_id.get(),
            component.user.id,
        )
        .await
    }

    async fn authorization(
        &self,
        ctx: &Context,
        guild_id: u64,
        response_channel_id: u64,
        user_id: UserId,
    ) -> Result<Authorization> {
        let session = self.session(guild_id, &ctx.http).await?;
        let voice_channel_id = requester_voice_channel(ctx, guild_id, user_id);
        Ok(Authorization {
            guild_id,
            response_channel_id,
            user_id: user_id.get(),
            voice_channel_id,
            session,
        })
    }

    async fn play(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        let voice_channel_id = authorization
            .voice_channel_id
            .context("join a voice channel before using /play")?;
        let query = query_option(command).context("the required query option was missing")?;

        let placement = if command.data.name == "play-next" {
            let snapshot = authorization.session.player.snapshot().await?;
            Placement::Next(snapshot.playback_id, snapshot.voice_channel_id)
        } else {
            Placement::Back(authorization.session.player.queue_session())
        };
        if let Ok(url) = Url::parse(query) {
            // Single video inspection rejects playlist-only links without expanding them.
            if let Placement::Back(queue_session) = placement {
                let result = self.resolver.playlist(&url).await;
                self.observability.record_source_resolution(result.is_ok());
                if let Some(playlist) = result? {
                    authorization.confirm_voice(ctx, voice_channel_id)?;
                    return self
                        .enqueue_playlist(
                            &authorization,
                            voice_channel_id,
                            queue_session,
                            &url,
                            playlist,
                            bool_option(command, "skip-duplicates"),
                        )
                        .await
                        .map(InteractionReply::from);
                }
            }
            let result = self.resolver.inspect(&url).await;
            self.observability.record_source_resolution(result.is_ok());
            let track = result?;
            authorization.confirm_voice(ctx, voice_channel_id)?;
            return self
                .enqueue_track(
                    &authorization,
                    voice_channel_id,
                    track,
                    placement,
                    Duplicates::Warn,
                )
                .await;
        }

        let result = self.resolver.search(query).await;
        self.observability.record_source_resolution(result.is_ok());
        let tracks = result?;
        if tracks.is_empty() {
            bail!("YouTube returned no search results");
        }
        let tracks = tracks.into_iter().take(5).collect::<Vec<_>>();
        let search_id = self
            .save_choice(
                &authorization,
                voice_channel_id,
                placement,
                Duplicates::Warn,
                tracks.clone(),
            )
            .await;

        let mut content = String::from("Choose a search result:\n");
        let mut buttons = Vec::with_capacity(tracks.len());
        for (index, track) in tracks.iter().enumerate() {
            let _ = writeln!(
                content,
                "{}. {} ({})",
                index + 1,
                single_line(&track.title, 120),
                format_duration(track.duration)
            );
            buttons.push(
                CreateButton::new(format!("auxide:select:{search_id}:{index}"))
                    .label((index + 1).to_string()),
            );
        }
        Ok(InteractionReply {
            content: bounded_message(content),
            embeds: Vec::new(),
            attachments: Vec::new(),
            components: vec![CreateActionRow::Buttons(buttons)],
            announcement: None,
        })
    }

    async fn save_choice(
        &self,
        authorization: &Authorization,
        voice_channel_id: u64,
        placement: Placement,
        duplicates: Duplicates,
        tracks: Vec<TrackMetadata>,
    ) -> Uuid {
        let search_id = Uuid::new_v4();
        let mut searches = self.pending_searches.lock().await;
        prune_searches(&mut searches);
        if searches.len() >= MAX_PENDING_SEARCHES
            && let Some(oldest) = searches
                .iter()
                .min_by_key(|(_, pending)| pending.created_at)
                .map(|(id, _)| *id)
        {
            searches.remove(&oldest);
        }
        searches.insert(
            search_id,
            PendingSearch {
                placement,
                duplicates,
                created_at: Instant::now(),
                guild_id: authorization.guild_id,
                response_channel_id: authorization.response_channel_id,
                voice_channel_id,
                user_id: authorization.user_id,
                tracks,
            },
        );
        drop(searches);

        search_id
    }

    async fn enqueue_track(
        &self,
        authorization: &Authorization,
        voice_channel_id: u64,
        track: TrackMetadata,
        placement: Placement,
        duplicates: Duplicates,
    ) -> Result<InteractionReply> {
        let item = QueueItem::new(
            track.clone(),
            authorization.user_id,
            authorization.response_channel_id,
        );
        let queue_id = item.queue_id;
        let result = authorization
            .session
            .player
            .enqueue_checked(item, voice_channel_id, placement, duplicates)
            .await;
        if let Err(crate::player::PlayerError::Duplicate {
            position,
            requester,
            playback,
            channel,
        }) = result
        {
            let location = match (position, channel) {
                (0, None) => "first in the parked queue".to_owned(),
                (0, Some(_)) => "the current track".to_owned(),
                _ => format!("waiting at #{position}"),
            };
            let title = single_line(&track.title, 120);
            let id = self
                .save_choice(
                    authorization,
                    voice_channel_id,
                    placement,
                    Duplicates::Confirm(playback, channel),
                    vec![track],
                )
                .await;
            let mut prompt = InteractionReply::message(format!(
                "**{title}** is already {location}, requested by {}.",
                mention(requester)
            ));
            prompt.components.push(CreateActionRow::Buttons(vec![
                CreateButton::new(format!("auxide:select:{id}:0")).label("Queue anyway"),
                CreateButton::new(format!("auxide:select:{id}:1"))
                    .label("Cancel")
                    .style(serenity::all::ButtonStyle::Secondary),
            ]));
            return Ok(prompt);
        }
        let transition = result?;
        let position = transition
            .snapshot
            .pending
            .iter()
            .position(|queued| queued.queue_id == queue_id)
            .map(|index| index + 1);
        let heading = if position.is_some() {
            "Added to the queue"
        } else {
            "Now playing"
        };
        Ok(InteractionReply::from(Announcement::card(track_embed(
            heading,
            &track,
            authorization.user_id,
            position,
            None,
        ))))
    }

    /// Lists what has already played, or queues one of them again.
    async fn history(
        &self,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        let queue_session = authorization.session.player.queue_session();
        let history = authorization.session.player.history().await?;
        if history.is_empty() {
            bail!("nothing has played yet");
        }

        if let Some(position) =
            integer_option(command, "replay").and_then(|position| usize::try_from(position).ok())
        {
            let voice_channel_id = authorization
                .voice_channel_id
                .context("join a voice channel before queueing something")?;
            // Discord enforces the option's own minimum of one, so a zero
            // arrives only from something that is not Discord. Subtracting
            // without checking wrapped it to the top of the range, which is a
            // panic in a debug build and a nonsense lookup in a release one.
            let item = position
                .checked_sub(1)
                .and_then(|index| history.get(index))
                .with_context(|| format!("nothing played at position {position}"))?;
            // A history entry is a whole track, so this needs no resolution —
            // the media URL is fetched just before it plays, as it always is.
            return self
                .enqueue_track(
                    &authorization,
                    voice_channel_id,
                    item.track.clone(),
                    Placement::Back(queue_session),
                    Duplicates::Allow,
                )
                .await;
        }

        let page = integer_option(command, "page")
            .and_then(|page| usize::try_from(page).ok())
            .unwrap_or(1);
        Ok(InteractionReply::from(Announcement::card(history_embed(
            &history, page,
        ))))
    }

    /// Writes the queue to a file that `/import` can bring back.
    ///
    /// The whole track travels, not just its link, so bringing a queue back
    /// costs no resolutions at all — which is what makes a hundred-track export
    /// usable. A media URL was never in here to begin with; those are fetched
    /// just before a track plays.
    async fn export(&self, authorization: Authorization) -> Result<InteractionReply> {
        let snapshot = authorization.session.player.snapshot().await?;
        let tracks = snapshot
            .current
            .into_iter()
            .chain(snapshot.pending)
            .map(|item| item.track)
            .collect::<Vec<_>>();
        if tracks.is_empty() {
            bail!("there is nothing in the queue to save");
        }
        let saved = Export { tracks }.encode()?;
        Ok(
            InteractionReply::message("Here is the queue. Bring it back with `/import`.")
                .attaching(CreateAttachment::bytes(saved, "auxide-queue.json")),
        )
    }

    /// Queues everything in a file `/export` made.
    async fn import(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        let voice_channel_id = authorization
            .voice_channel_id
            .context("join a voice channel before using /import")?;
        let attachment =
            attachment_option(command, "file").context("attach a file that /export made")?;
        Export::check_size(attachment.size as usize)?;

        let queue_session = authorization.session.player.queue_session();
        let body = attachment
            .download()
            .await
            .context("failed to read the attached file")?;
        let export = Export::decode(&body)?;

        // Everything past this point came from a file somebody uploaded. Each
        // link is checked against what the source will accept before any of
        // them can become a subprocess argument later.
        let offered = export.tracks.len();
        // The file size is already bounded. Let the player apply capacity
        // after filtering repeats so later distinct tracks can still fit.
        let mut tracks = Vec::with_capacity(offered);
        for track in export.tracks {
            self.resolver.validate_import(&track)?;
            tracks.push(QueueItem::new(
                track,
                authorization.user_id,
                authorization.response_channel_id,
            ));
        }
        if tracks.is_empty() {
            bail!("that file has no tracks in it");
        }

        authorization.confirm_voice(ctx, voice_channel_id)?;
        let bulk = authorization
            .session
            .player
            .enqueue_batch(
                tracks,
                voice_channel_id,
                bool_option(command, "skip-duplicates"),
                queue_session,
            )
            .await?;
        // Say what was left behind, the way a playlist already does. A file
        // holding more than the queue has room for was accepted silently, and
        // reported only the part that fit — so an import that lost half of
        // itself read exactly like one that did not.
        let mut reply = format!(
            "{} brought back {} track(s).",
            mention(authorization.user_id),
            bulk.accepted
        );
        if let Some(summary) = duplicate_summary(&bulk) {
            let _ = write!(reply, " {summary}.");
        }
        if bulk.refused > 0 {
            let _ = write!(
                reply,
                " {} left out. {}",
                bulk.refused,
                queue_limit(&bulk, self.config.playback.max_queue_length)
            );
        }
        Ok(InteractionReply::message(reply))
    }

    /// Adds a whole playlist and describes it as the one thing it was.
    async fn enqueue_playlist(
        &self,
        authorization: &Authorization,
        voice_channel_id: u64,
        queue_session: Uuid,
        url: &Url,
        playlist: Playlist,
        skip_duplicates: bool,
    ) -> Result<Announcement> {
        if playlist.tracks.is_empty() {
            bail!("that playlist has nothing Auxide can play");
        }
        let played = playlist.tracks.len();
        let listed = playlist.total;
        let items = playlist
            .tracks
            .into_iter()
            .map(|track| {
                QueueItem::new(
                    track,
                    authorization.user_id,
                    authorization.response_channel_id,
                )
            })
            .collect::<Vec<_>>();
        let bulk = authorization
            .session
            .player
            .enqueue_batch(items, voice_channel_id, skip_duplicates, queue_session)
            .await?;

        let title = playlist
            .title
            .as_deref()
            .map_or_else(|| "a playlist".to_owned(), |title| single_line(title, 150));
        let mut embed = CreateEmbed::new()
            .author(CreateEmbedAuthor::new(if bulk.accepted == 0 {
                "No new tracks"
            } else {
                "Added to the queue"
            }))
            .title(single_line(&title, EMBED_TITLE_CHARS))
            .url(url.as_str())
            .colour(EMBED_COLOUR)
            .field("Tracks", bulk.accepted.to_string(), true)
            .field("Duration", format_duration(bulk.duration), true)
            .field("Requested by", mention(authorization.user_id), true);
        // Say what was left behind rather than quietly dropping it. Entries can
        // go missing twice over: unplayable ones never became tracks, and the
        // queue may not have had room for the ones that did.
        if let Some(summary) = duplicate_summary(&bulk) {
            embed = embed.field("Duplicates", summary, true);
        }
        let dropped = listed.saturating_sub(played) + bulk.refused;
        if dropped > 0 {
            embed = embed.footer(CreateEmbedFooter::new(format!(
                "{dropped} of {listed} left out (unplayable, beyond the first {} entries, or no room). {}",
                self.config.playback.max_queue_length, queue_limit(&bulk, self.config.playback.max_queue_length)
            )));
        }
        Ok(Announcement::card(embed))
    }

    async fn queue(
        &self,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        let snapshot = authorization.session.player.snapshot().await?;
        let page = integer_option(command, "page")
            .and_then(|page| usize::try_from(page).ok())
            .unwrap_or(1);
        let Some(rendered) = format_queue(&snapshot, page) else {
            return Ok(InteractionReply::message("The queue is empty."));
        };
        let mut embed = CreateEmbed::new()
            .author(CreateEmbedAuthor::new("Queue"))
            .description(rendered.description)
            .colour(EMBED_COLOUR);
        // A queue that is repeating or picking at random does not play in the
        // order it is printed in, and a page says nothing about how many there
        // are, so both belong beside the list rather than inside it.
        let mut footer = Vec::new();
        if rendered.pages > 1 {
            footer.push(format!("Page {} of {}", rendered.page, rendered.pages));
        }
        if snapshot.repeat != RepeatMode::Off {
            footer.push(format!("Repeat: {}", snapshot.repeat.as_str()));
        }
        if snapshot.fair {
            footer.push("Fair queue: on".to_owned());
        }
        if snapshot.shuffle {
            footer.push("Shuffle: on".to_owned());
        }
        if !footer.is_empty() {
            embed = embed.footer(CreateEmbedFooter::new(footer.join(" · ")));
        }
        Ok(InteractionReply::from(Announcement::card(embed)))
    }

    async fn clear(&self, ctx: &Context, authorization: Authorization) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let outcome = authorization.session.player.clear().await?;
        if outcome.removed == 0 {
            bail!("nothing is waiting in the queue");
        }
        Ok(InteractionReply::message(format!(
            "{} cleared {} waiting track(s). What is playing carries on.",
            mention(authorization.user_id),
            outcome.removed
        )))
    }

    async fn move_track(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let position = |name| {
            integer_option(command, name)
                .and_then(|value| usize::try_from(value).ok())
                .context("both waiting positions are required")
        };
        let (from, to) = (position("from")?, position("to")?);
        let channel = authorization
            .voice_channel_id
            .context("join Auxide's voice channel")?;
        let snapshot = authorization
            .session
            .player
            .move_track(from, to, channel)
            .await?;
        let title = single_line(&snapshot.pending[to - 1].track.title, 150);
        let note = if snapshot.shuffle {
            " Shuffle is on, so playback order is random."
        } else {
            ""
        };
        Ok(InteractionReply::message(format!(
            "{} moved **{title}** from #{from} to #{to}.{note}",
            mention(authorization.user_id)
        )))
    }

    async fn remove(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let position = integer_option(command, "position")
            .and_then(|position| usize::try_from(position).ok())
            .context("a position is required")?;
        let outcome = authorization.session.player.remove(position).await?;
        Ok(InteractionReply::message(format!(
            "{} removed **{}** from the queue.",
            mention(authorization.user_id),
            single_line(&outcome.removed.track.title, 150)
        )))
    }

    async fn now_playing(session: &GuildSession) -> Result<InteractionReply> {
        let snapshot = session.player.snapshot().await?;
        let Some(item) = &snapshot.current else {
            return Ok(InteractionReply::message("Nothing is playing."));
        };
        let (heading, elapsed) = if snapshot.voice_channel_id.is_none() {
            ("Queue parked", None)
        } else {
            let position = time::timeout(
                Duration::from_millis(500),
                session.voice.position(snapshot.playback_id),
            )
            .await
            .ok()
            .flatten();
            if session.player.playback_target()
                != (Some(snapshot.playback_id), snapshot.voice_channel_id)
            {
                return Ok(InteractionReply::message(
                    "The track changed. Run `/now-playing` again.",
                ));
            }
            (playback_heading(snapshot.paused()), position)
        };
        Ok(InteractionReply::from(Announcement::card(track_embed(
            heading,
            &item.track,
            item.requested_by,
            None,
            elapsed,
        ))))
    }

    async fn skip(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let requester = mention(authorization.user_id);

        // Taking waiting tracks out is not the same act as cutting short what
        // the room is listening to, and only the second one needs anybody's
        // agreement.
        if let Some(who) = user_option(command, "requester") {
            let removed = authorization.session.player.remove_requester(who).await?;
            if removed.removed.is_empty() {
                bail!("{} has nothing waiting in the queue", mention(who));
            }
            return Ok(InteractionReply::message(format!(
                "{requester} took out {} track(s) queued by {}.",
                removed.removed.len(),
                mention(who)
            )));
        }
        if let Some(spec) = string_option(command, "tracks") {
            let (from, to) = parse_track_range(spec)?;
            let removed = authorization.session.player.remove_range(from, to).await?;
            let names = removed
                .removed
                .first()
                .map(|item| single_line(&item.track.title, 100))
                .unwrap_or_default();
            return Ok(InteractionReply::message(if removed.removed.len() == 1 {
                format!("{requester} took **{names}** out of the queue.")
            } else {
                format!(
                    "{requester} took {} tracks out of the queue, starting with **{names}**.",
                    removed.removed.len()
                )
            }));
        }

        // During initial preparation Discord has no voice state for Auxide yet.
        // Count the people in the actor's destination even in that window.
        let target = authorization.session.player.playback_target().1;
        let seen = occupied_voice_channel(ctx, GuildId::new(authorization.guild_id), target)
            .context("unable to check the current voice channel")?;
        if Some(seen.channel_id) != target || !seen.listeners.contains(&authorization.user_id) {
            bail!("join Auxide's current voice channel before voting");
        }
        let needed = votes_needed(seen.listeners.len());
        authorization
            .session
            .player
            .retain_voters(seen.channel_id, seen.listeners)
            .await?;
        match authorization
            .session
            .player
            .vote_skip(authorization.user_id, needed)
            .await?
        {
            SkipVerdict::Pending { have, needed } => Ok(InteractionReply::message(format!(
                "{requester} wants to skip this one. {have} of {needed} so far — \
                 run `/skip` to agree."
            ))),
            SkipVerdict::Skipped(outcome) => {
                let skipped = outcome.skipped.context("nothing is playing to skip")?;
                let title = single_line(&skipped.track.title, 150);
                if outcome.transition.snapshot.voice_channel_id.is_none() {
                    return Ok(InteractionReply::message(format!(
                        "{requester} skipped **{title}**."
                    )));
                }
                let next = outcome.transition.snapshot.current.as_ref().map_or_else(
                    || {
                        format!(
                            "Nothing else is queued. The idle timeout is {}.",
                            idle_hold(&self.config)
                        )
                    },
                    |item| format!("Now playing **{}**.", single_line(&item.track.title, 150)),
                );
                Ok(InteractionReply::message(format!(
                    "{requester} skipped **{title}**. {next}"
                )))
            }
        }
    }

    async fn set_paused(
        &self,
        ctx: &Context,
        authorization: Authorization,
        paused: bool,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let transition = if paused {
            authorization.session.player.hold(Hold::Requested).await?
        } else {
            authorization
                .session
                .player
                .release(Release::Anything)
                .await?
        };
        let title = transition.snapshot.current.as_ref().map_or_else(
            || "the current track".to_owned(),
            |item| format!("**{}**", single_line(&item.track.title, 150)),
        );
        let requester = mention(authorization.user_id);
        Ok(InteractionReply::message(if paused {
            format!(
                "{requester} paused {title}. The idle timeout is {}.",
                idle_hold(&self.config)
            )
        } else {
            format!("{requester} resumed {title}.")
        }))
    }

    async fn volume(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        let Some(level) = volume_option(command) else {
            let snapshot = authorization.session.player.snapshot().await?;
            return Ok(InteractionReply::message(format!(
                "Auxide is playing at {}% of the source's own level.",
                snapshot.volume_percent
            )));
        };
        self.require_same_voice(ctx, &authorization).await?;
        let transition = authorization.session.player.set_volume(level).await?;
        Ok(InteractionReply::message(format!(
            "{} set the volume to {}%.",
            mention(authorization.user_id),
            transition.snapshot.volume_percent
        )))
    }

    /// Describes every command, from the same list Discord is given.
    fn help() -> InteractionReply {
        InteractionReply::from(Announcement::card(
            CreateEmbed::new()
                .author(CreateEmbedAuthor::new("Auxide"))
                .description(bounded_embed(help_text()))
                .colour(EMBED_COLOUR),
        ))
    }

    /// Comes into the requester's channel, picking a parked queue back up.
    async fn join(&self, authorization: Authorization) -> Result<InteractionReply> {
        let voice_channel_id = authorization
            .voice_channel_id
            .context("join a voice channel first, so Auxide knows where to go")?;
        let transition = authorization
            .session
            .player
            .join_from(voice_channel_id, Some(authorization.response_channel_id))
            .await?;
        let requester = mention(authorization.user_id);
        Ok(InteractionReply::message(
            transition.snapshot.current.as_ref().map_or_else(
                || format!("{requester} brought Auxide in. Queue something with `/play`."),
                |item| {
                    format!(
                        "{requester} brought Auxide back. Starting **{}** again.",
                        single_line(&item.track.title, 150)
                    )
                },
            ),
        ))
    }

    /// Gives up the channel, and keeps the queue for coming back to.
    async fn leave(&self, ctx: &Context, authorization: Authorization) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let transition = authorization.session.player.park().await?;
        let waiting = transition.snapshot.len();
        let requester = mention(authorization.user_id);
        Ok(InteractionReply::message(if waiting == 0 {
            format!("{requester} sent Auxide away.")
        } else {
            format!(
                "{requester} sent Auxide away. {waiting} track(s) are kept for {}; bring it back with `/join`, or just queue something with `/play`.",
                idle_hold(&self.config)
            )
        }))
    }

    async fn stop(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let player = &authorization.session.player;
        let requester = mention(authorization.user_id);
        let option = match command.data.options.as_slice() {
            [] => {
                player.stop().await?;
                return Ok(InteractionReply::message(format!(
                    "{requester} stopped playback, cleared the queue, and disconnected."
                )));
            }
            [one] => one,
            _ => bail!("choose just one of after, minutes, or cancel"),
        };
        let (when, description) = match (option.name.as_str(), &option.value) {
            ("after", CommandDataOptionValue::String(value)) if value == "current" => (
                Some(StopWhen::AfterCurrent),
                "after the current track".to_owned(),
            ),
            ("minutes", CommandDataOptionValue::Integer(minutes))
                if (1..=1440).contains(minutes) =>
            {
                let wait = Duration::from_secs(u64::try_from(*minutes)? * 60);
                (
                    Some(StopWhen::At(time::Instant::now() + wait)),
                    format!("in {minutes} min"),
                )
            }
            ("cancel", CommandDataOptionValue::Boolean(true)) => (None, String::new()),
            _ => bail!("choose after:current, minutes:1–1440, or cancel:true"),
        };
        let replaced = player
            .schedule_stop(
                authorization
                    .voice_channel_id
                    .context("join Auxide's voice channel")?,
                authorization.response_channel_id,
                when,
            )
            .await?;
        let message = if when.is_none() {
            format!("{requester} cancelled the scheduled stop.")
        } else {
            let verb = if replaced {
                "replaced the scheduled stop"
            } else {
                "scheduled a stop"
            };
            format!("{requester} {verb}. I’ll clear the queue and disconnect {description}.")
        };
        Ok(InteractionReply::message(message))
    }

    async fn repeat(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let repeat = match mode_option(command) {
            Some("single") => RepeatMode::Single,
            Some("all") => RepeatMode::All,
            Some("off") => RepeatMode::Off,
            _ => bail!("choose one of off, single, or all"),
        };
        authorization.session.player.set_repeat(repeat).await?;
        let requester = mention(authorization.user_id);
        Ok(InteractionReply::message(match repeat {
            RepeatMode::Off => format!("{requester} turned repeat off."),
            RepeatMode::Single => format!("{requester} set the current track to repeat."),
            RepeatMode::All => format!("{requester} set the queue to repeat."),
        }))
    }

    async fn fair_queue(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let enabled = match mode_option(command) {
            Some("on") => true,
            Some("off") => false,
            _ => bail!("choose on or off"),
        };
        let channel = authorization
            .voice_channel_id
            .context("join Auxide's voice channel")?;
        authorization
            .session
            .player
            .set_fair(enabled, channel)
            .await?;
        let requester = mention(authorization.user_id);
        Ok(InteractionReply::message(if enabled {
            format!("{requester} turned fair queueing on. Waiting listeners take turns.")
        } else {
            format!(
                "{requester} turned fair queueing off. New tracks go to the end of the displayed queue."
            )
        }))
    }

    async fn shuffle(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        authorization: Authorization,
    ) -> Result<InteractionReply> {
        self.require_same_voice(ctx, &authorization).await?;
        let change = match mode_option(command) {
            Some("on") => ShuffleChange::Enable,
            Some("off") => ShuffleChange::Disable,
            Some("once") => ShuffleChange::Reorder,
            None => ShuffleChange::Toggle,
            Some(_) => bail!("choose one of on, off, or once"),
        };
        let transition = authorization.session.player.shuffle(change).await?;
        let requester = mention(authorization.user_id);
        if change == ShuffleChange::Reorder {
            return Ok(InteractionReply::message(format!(
                "{requester} reordered {} waiting track(s).",
                transition.snapshot.pending.len()
            )));
        }
        Ok(InteractionReply::message(format!(
            "{requester} turned shuffle {}.",
            if transition.snapshot.shuffle {
                "on"
            } else {
                "off"
            }
        )))
    }

    async fn require_same_voice(&self, ctx: &Context, authorization: &Authorization) -> Result<()> {
        let requester = authorization
            .voice_channel_id
            .context("join Auxide's voice channel before using that command")?;
        let snapshot = authorization.session.player.snapshot().await?;
        let current = snapshot
            .voice_channel_id
            .context("Auxide is not connected to voice in this server")?;
        let bot = ctx.cache.current_user().id;
        if current != requester
            || requester_voice_channel(ctx, authorization.guild_id, bot)
                .is_some_and(|channel| channel != current)
        {
            bail!("join Auxide's current voice channel before using that command");
        }
        Ok(())
    }

    async fn handle_component(&self, ctx: &Context, component: &ComponentInteraction) {
        let result = self.dispatch_component(ctx, component).await;
        let succeeded = result.is_ok();
        let (response, announcement) = match result {
            Ok(reply) => (
                CreateInteractionResponse::UpdateMessage(
                    update_message(reply.content)
                        .embeds(reply.embeds)
                        .components(reply.components),
                ),
                reply.announcement,
            ),
            Err(error) => {
                // A second click on a spent picker must not replace a newer
                // prompt that now occupies the same message.
                tracing::warn!(%error, custom_id = %component.data.custom_id, "component interaction failed");
                (
                    CreateInteractionResponse::Message(response_message(format!(
                        "Unable to use that selection: {error}"
                    ))),
                    None,
                )
            }
        };
        let response = component.create_response(&ctx.http, response).await;
        self.observability
            .record_interaction(succeeded && response.is_ok());
        if let Err(error) = response {
            tracing::warn!(%error, "failed to acknowledge component interaction");
        }

        // The picker this replaced was private, so telling the channel what was
        // chosen takes a second message. Losing it costs the announcement only;
        // the track is already queued either way.
        if let Some(announcement) = announcement
            && let Err(error) = component
                .create_followup(
                    &ctx.http,
                    followup_message(announcement.content).embeds(announcement.embeds),
                )
                .await
        {
            tracing::warn!(%error, "failed to announce a search selection");
        }
    }

    async fn dispatch_component(
        &self,
        ctx: &Context,
        component: &ComponentInteraction,
    ) -> Result<InteractionReply> {
        let authorization = self.authorize_component(ctx, component).await?;
        let (search_id, index) = parse_selection_id(&component.data.custom_id)?;
        let mut searches = self.pending_searches.lock().await;
        prune_searches(&mut searches);
        let pending = searches
            .get(&search_id)
            .context("this choice has expired or was already used")?;

        if pending.guild_id != authorization.guild_id
            || pending.response_channel_id != authorization.response_channel_id
            || pending.user_id != authorization.user_id
        {
            bail!("this search belongs to a different request");
        }
        if authorization.voice_channel_id != Some(pending.voice_channel_id) {
            bail!("return to the voice channel where the search was requested");
        }
        let pending = searches
            .remove(&search_id)
            .context("this choice has expired")?;
        drop(searches);
        if matches!(pending.duplicates, Duplicates::Confirm(..)) && index == 1 {
            return Ok(InteractionReply::message(
                "Cancelled. The queue is unchanged.",
            ));
        }
        let track = pending
            .tracks
            .get(index)
            .cloned()
            .context("the selected result does not exist")?;
        let title = single_line(&track.title, 150);
        let reply = self
            .enqueue_track(
                &authorization,
                pending.voice_channel_id,
                track,
                pending.placement,
                pending.duplicates,
            )
            .await?;
        if !reply.components.is_empty() {
            return Ok(reply);
        }
        let announcement = Announcement {
            content: reply.content,
            embeds: reply.embeds,
        };
        Ok(
            InteractionReply::message(format!("Sent **{title}** to the queue."))
                .announcing(announcement),
        )
    }
}

#[derive(Clone)]
struct Authorization {
    guild_id: u64,
    response_channel_id: u64,
    user_id: u64,
    voice_channel_id: Option<u64>,
    session: GuildSession,
}

impl Authorization {
    fn confirm_voice(&self, ctx: &Context, expected: u64) -> Result<()> {
        let current = requester_voice_channel(ctx, self.guild_id, UserId::new(self.user_id));
        if current != Some(expected) {
            bail!("your voice channel changed while the request was loading. Please try again");
        }
        Ok(())
    }
}

fn mode_option(command: &CommandInteraction) -> Option<&str> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == "mode")
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(value) => Some(value.as_str()),
            _ => None,
        })
}

fn member_roles(member: Option<&serenity::model::guild::Member>) -> Result<Vec<u64>> {
    let member = member.context("Discord did not supply server membership for this request")?;
    Ok(member.roles.iter().map(|role| role.get()).collect())
}

fn queue_limit(bulk: &crate::player::BulkEnqueue, limit: usize) -> String {
    if bulk.refused > 0 && bulk.transition.snapshot.fair && limit > 1 {
        format!("Fair queueing reserves the last of {limit} places for a single track.")
    } else {
        format!("The queue holds {limit} tracks.")
    }
}

fn duplicate_summary(bulk: &crate::player::BulkEnqueue) -> Option<String> {
    if bulk.skipped_duplicates > 0 {
        Some(format!("Skipped {} duplicate(s)", bulk.skipped_duplicates))
    } else if bulk.duplicates > 0 {
        Some(format!("Found {} duplicate(s)", bulk.duplicates))
    } else {
        None
    }
}

fn bool_option(command: &CommandInteraction, name: &str) -> bool {
    command.data.options.iter().any(|option| {
        option.name == name && matches!(option.value, CommandDataOptionValue::Boolean(true))
    })
}

fn integer_option(command: &CommandInteraction, name: &str) -> Option<u64> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::Integer(value) => u64::try_from(*value).ok(),
            _ => None,
        })
}

fn volume_option(command: &CommandInteraction) -> Option<u16> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == "level")
        .and_then(|option| match &option.value {
            CommandDataOptionValue::Integer(value) => u16::try_from(*value).ok(),
            _ => None,
        })
}

fn user_option(command: &CommandInteraction, name: &str) -> Option<u64> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::User(id) => Some(id.get()),
            _ => None,
        })
}

/// Reads `3` or `3-7` as the run of waiting positions it names.
///
/// Inclusive at both ends, because that is how the numbers in `/queue` read.
fn parse_track_range(spec: &str) -> Result<(usize, usize)> {
    let spec = spec.trim();
    let (first, last) = spec.split_once('-').unwrap_or((spec, spec));
    let unreadable = || format!("{spec:?} is not a position or a run of them, like 3 or 3-7");
    let first: usize = first.trim().parse().with_context(unreadable)?;
    let last: usize = last.trim().parse().with_context(unreadable)?;
    if first == 0 {
        bail!("positions start at 1");
    }
    if last < first {
        bail!("{spec:?} runs backwards");
    }
    Ok((first, last))
}

/// How many people have to agree before one of them cuts a track short.
///
/// Half the channel, but never fewer than two: with one other person present a
/// threshold of one would mean there was no vote at all. Somebody listening
/// alone never needs anybody's agreement.
fn votes_needed(listeners: usize) -> usize {
    if listeners <= 1 {
        return 1;
    }
    listeners.div_ceil(2).max(2)
}

fn query_option(command: &CommandInteraction) -> Option<&str> {
    string_option(command, "query")
}

fn string_option<'a>(command: &'a CommandInteraction, name: &str) -> Option<&'a str> {
    command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::String(value) => Some(value.as_str()),
            _ => None,
        })
}

/// Renders a requester as a mention, which [`no_mentions`] keeps from pinging.
fn mention(user_id: u64) -> String {
    format!("<@{user_id}>")
}

/// Builds the card Auxide shows for one track.
///
/// Everything on it was already being parsed out of the source and carried
/// through the queue: the uploader, the artwork, and who asked for it were
/// collected from the first version of the resolver and had never reached
/// Discord.
///
/// `heading` is what happened rather than what the track is — the same track
/// is a different event when it starts playing than when it joins a queue.
/// `position` is present only for a track that has to wait its turn.
fn track_embed(
    heading: &str,
    track: &TrackMetadata,
    requested_by: u64,
    position: Option<usize>,
    elapsed: Option<Duration>,
) -> CreateEmbed {
    let mut embed = CreateEmbed::new()
        .author(CreateEmbedAuthor::new(heading))
        .title(single_line(&track.title, EMBED_TITLE_CHARS))
        .url(track.canonical_url.as_str())
        .colour(EMBED_COLOUR);
    let total = format_duration(track.duration);
    embed = if let Some(elapsed) = elapsed {
        embed.field(
            "Progress",
            format!("{} / {total}", format_duration(elapsed.min(track.duration))),
            true,
        )
    } else {
        embed.field("Duration", total, true)
    };
    if let Some(position) = position {
        embed = embed.field("Position", position.to_string(), true);
    }
    // A mention resolves inside a field value, and `no_mentions` still keeps it
    // from notifying anybody — the same trade the plain-text replies make.
    embed = embed.field("Requested by", mention(requested_by), true);
    if let Some(channel) = &track.channel {
        // Footers are plain text, so an uploader called `**bold**` renders as
        // written rather than as markup.
        embed = embed.footer(CreateEmbedFooter::new(single_line(
            channel,
            EMBED_FOOTER_CHARS,
        )));
    }
    // Already parsed as an HTTPS URL by the resolver, which is what makes it
    // safe to hand to Discord to fetch.
    if let Some(thumbnail) = &track.thumbnail_url {
        embed = embed.thumbnail(thumbnail.as_str());
    }
    embed
}

/// Chooses where an unprompted message goes.
///
/// A configured channel is a decision and beats the fallback. Without one, the
/// channel the session was started from is where the people who care about the
/// answer already are.
fn announcement_channel(guild: Option<&GuildConfig>, origin: Option<u64>) -> Option<u64> {
    guild.and_then(|guild| guild.announce_channel_id).or(origin)
}

/// Names the state of the current track, so a held one does not read as playing.
const fn playback_heading(paused: bool) -> &'static str {
    if paused { "Paused" } else { "Now playing" }
}

/// Converts a session's whole-percent level into the scale Songbird takes.
fn volume_scale(percent: u16) -> f32 {
    f32::from(percent.clamp(1, MAX_VOLUME_PERCENT)) / 100.0
}

fn idle_hold(config: &Config) -> String {
    format_hold(Duration::from_secs(config.playback.idle_timeout_seconds))
}

/// Renders an idle timeout the way someone waiting through it would say it.
fn format_hold(hold: Duration) -> String {
    let minutes = hold.as_secs() / 60;
    match minutes {
        0 => "under a minute".to_owned(),
        1 => "1 minute".to_owned(),
        _ => format!("{minutes} minutes"),
    }
}

fn requester_voice_channel(ctx: &Context, guild_id: u64, user_id: UserId) -> Option<u64> {
    ctx.cache
        .guild(GuildId::new(guild_id))
        .and_then(|guild| {
            guild
                .voice_states
                .get(&user_id)
                .and_then(|state| state.channel_id)
        })
        .map(ChannelId::get)
}

/// A queue written out to a file, and read back from one.
///
/// Whole tracks rather than links, because the queue has always held canonical
/// identity and metadata while media URLs are resolved just before playback —
/// so a round trip costs no resolutions and expires nothing.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Export {
    tracks: Vec<TrackMetadata>,
}

impl Export {
    fn encode(&self) -> Result<Vec<u8>> {
        // A fixed slice stops serialization as soon as it exceeds the budget,
        // even when many tracks contain unusually long metadata.
        let mut bytes = vec![0; MAX_QUEUE_FILE_BYTES];
        let mut remaining = bytes.as_mut_slice();
        if let Err(error) = serde_json::to_writer(&mut remaining, self) {
            if error.io_error_kind() == Some(std::io::ErrorKind::WriteZero) {
                bail!(
                    "this queue exceeds the {} KiB file limit. Remove some tracks and try /export again",
                    MAX_QUEUE_FILE_BYTES / 1024
                );
            }
            return Err(error).context("failed to write the queue out");
        }
        let size = MAX_QUEUE_FILE_BYTES - remaining.len();
        bytes.truncate(size);
        Ok(bytes)
    }

    fn check_size(size: usize) -> Result<()> {
        if size > MAX_QUEUE_FILE_BYTES {
            bail!(
                "that file is larger than the {} KiB queue file limit",
                MAX_QUEUE_FILE_BYTES / 1024
            );
        }
        Ok(())
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        Self::check_size(bytes.len())?;
        serde_json::from_slice(bytes).context("that file is not one /export made")
    }
}

fn attachment_option<'a>(
    command: &'a CommandInteraction,
    name: &str,
) -> Option<&'a serenity::model::channel::Attachment> {
    let id = command
        .data
        .options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            CommandDataOptionValue::Attachment(id) => Some(*id),
            _ => None,
        })?;
    command.data.resolved.attachments.get(&id)
}

/// One occupant of a voice channel, reduced to what deciding to leave needs.
///
/// Reading the cache and judging it are separated so the judgement can be
/// tested without standing up a gateway, a cache, and a guild.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VoiceOccupant {
    user_id: u64,
    channel_id: Option<u64>,
    is_bot: bool,
}

/// What Auxide's own voice channel looks like right now.
///
/// The cache is authoritative here rather than the player's own record of the
/// channel, so an administrator dragging Auxide elsewhere moves the question to
/// the channel it actually sits in. Returning `None` while a join is still in
/// flight is what keeps that race from reading as an empty channel.
fn occupied_voice_channel(
    ctx: &Context,
    guild_id: GuildId,
    fallback: Option<u64>,
) -> Option<Occupancy> {
    let bot_user_id = ctx.cache.current_user().id.get();
    let guild = ctx.cache.guild(guild_id)?;
    let occupants = guild
        .voice_states
        .values()
        .map(|state| VoiceOccupant {
            user_id: state.user_id.get(),
            channel_id: state.channel_id.map(ChannelId::get),
            // A member reaches the cache with every voice state update, so this
            // is known for everyone who has moved since startup. Anyone
            // unaccounted for counts as a listener, which errs towards staying.
            is_bot: guild
                .members
                .get(&state.user_id)
                .or(state.member.as_ref())
                .is_some_and(|member| member.user.bot),
        })
        .collect::<Vec<_>>();
    occupancy(&occupants, bot_user_id, fallback)
}

/// Auxide's channel and the people listening there.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Occupancy {
    channel_id: u64,
    /// People in it, not counting Auxide or any other bot.
    listeners: BTreeSet<u64>,
}

/// Counts the people in whichever channel Auxide occupies.
fn occupancy(
    occupants: &[VoiceOccupant],
    bot_user_id: u64,
    fallback: Option<u64>,
) -> Option<Occupancy> {
    let channel_id = occupants
        .iter()
        .find(|occupant| occupant.user_id == bot_user_id)
        .and_then(|occupant| occupant.channel_id)
        .or(fallback)?;
    let listeners = occupants
        .iter()
        .filter(|occupant| {
            occupant.channel_id == Some(channel_id)
                && occupant.user_id != bot_user_id
                && !occupant.is_bot
        })
        .map(|occupant| occupant.user_id)
        .collect();
    Some(Occupancy {
        channel_id,
        listeners,
    })
}

fn parse_selection_id(custom_id: &str) -> Result<(Uuid, usize)> {
    let mut parts = custom_id.split(':');
    if parts.next() != Some("auxide") || parts.next() != Some("select") {
        bail!("unknown Auxide control");
    }
    let search_id = parts
        .next()
        .context("selection search ID was missing")?
        .parse()
        .context("selection search ID was invalid")?;
    let index = parts
        .next()
        .context("selection index was missing")?
        .parse()
        .context("selection index was invalid")?;
    if parts.next().is_some() {
        bail!("selection control had unexpected data");
    }
    Ok((search_id, index))
}

fn prune_searches(searches: &mut HashMap<Uuid, PendingSearch>) {
    let now = Instant::now();
    searches.retain(|_, pending| now.duration_since(pending.created_at) < SEARCH_SELECTION_TTL);
}

/// Renders the queue, or `None` when there is nothing in it.
///
/// Each line names who asked for the track. In a queue four people are filling
/// at once that is the thing worth knowing, and it was recorded on every item
/// from the first version of the player without ever being shown.
/// How many waiting tracks one page of `/queue` lists.
///
/// A fixed count rather than as many as fit, so a position printed on page two
/// is the position `/remove` takes, whatever the titles happen to be.
const QUEUE_PAGE_SIZE: usize = 20;

/// One page of the queue, and where it sits among the rest.
struct QueuePage {
    description: String,
    page: usize,
    pages: usize,
}

/// Renders a page of the queue, or `None` when there is nothing in it.
///
/// Each line names who asked for the track. In a queue four people are filling
/// at once that is the thing worth knowing, and it was recorded on every item
/// from the first version of the player without ever being shown.
fn format_queue(snapshot: &PlayerSnapshot, page: usize) -> Option<QueuePage> {
    let current = snapshot.current.as_ref()?;
    let pages = snapshot.pending.len().div_ceil(QUEUE_PAGE_SIZE).max(1);
    let page = page.clamp(1, pages);
    let mut description = format!(
        "**{}**\n{} ({}) — {}\n",
        playback_heading(snapshot.paused()),
        single_line(&current.track.title, 120),
        format_duration(current.track.duration),
        mention(current.requested_by)
    );
    if snapshot.pending.is_empty() {
        description.push_str("\nNo tracks are waiting.");
        return Some(QueuePage {
            description,
            page,
            pages,
        });
    }

    let first = (page - 1) * QUEUE_PAGE_SIZE;
    description.push_str("\n**Up next**\n");
    for (offset, item) in snapshot
        .pending
        .iter()
        .skip(first)
        .take(QUEUE_PAGE_SIZE)
        .enumerate()
    {
        // Numbered by position in the whole queue rather than on the page, so
        // the number a reader sees is the one `/remove` takes.
        let line = format!(
            "{}. {} ({}) — {}\n",
            first + offset + 1,
            single_line(&item.track.title, 100),
            format_duration(item.track.duration),
            mention(item.requested_by)
        );
        // A page is bounded by its track count, but titles are not bounded at
        // all, so the character limit is still the backstop.
        if description.chars().count() + line.chars().count() > EMBED_DESCRIPTION_CHARS {
            let _ = write!(description, "…and more.");
            break;
        }
        description.push_str(&line);
    }
    Some(QueuePage {
        description,
        page,
        pages,
    })
}

fn history_embed(history: &[QueueItem], page: usize) -> CreateEmbed {
    let pages = history.len().div_ceil(QUEUE_PAGE_SIZE).max(1);
    let page = page.clamp(1, pages);
    let mut description = String::new();
    for (offset, item) in history
        .iter()
        .skip((page - 1) * QUEUE_PAGE_SIZE)
        .take(QUEUE_PAGE_SIZE)
        .enumerate()
    {
        let _ = writeln!(
            description,
            "{}. {} ({}) — {}",
            (page - 1) * QUEUE_PAGE_SIZE + offset + 1,
            single_line(&item.track.title, 100),
            format_duration(item.track.duration),
            mention(item.requested_by)
        );
    }
    CreateEmbed::new()
        .author(CreateEmbedAuthor::new("Already played"))
        .description(bounded_embed(description))
        .colour(EMBED_COLOUR)
        .footer(CreateEmbedFooter::new(if pages > 1 {
            format!("Page {page} of {pages} · /history replay:N to queue one again")
        } else {
            "/history replay:N to queue one again".to_owned()
        }))
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn single_line(value: &str, max_chars: usize) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        normalized
    } else {
        normalized
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>()
            + "…"
    }
}

/// Trims a string to what an embed description will hold.
fn bounded_embed(value: String) -> String {
    if value.chars().count() <= EMBED_DESCRIPTION_CHARS {
        value
    } else {
        value
            .chars()
            .take(EMBED_DESCRIPTION_CHARS - 1)
            .collect::<String>()
            + "…"
    }
}

fn bounded_message(value: String) -> String {
    if value.chars().count() <= 1_950 {
        value
    } else {
        value.chars().take(1_949).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use anyhow::anyhow;

    use super::*;
    use crate::player::PlayerError;

    pub(super) fn guild() -> GuildConfig {
        GuildConfig {
            guild_id: 1,
            command_channel_ids: BTreeSet::new(),
            authorized_role_ids: BTreeSet::new(),
            authorized_user_ids: BTreeSet::new(),
            announce_channel_id: None,
            announce_tracks: false,
        }
    }

    #[test]
    fn selection_ids_are_strict() {
        let id = Uuid::new_v4();
        assert_eq!(
            parse_selection_id(&format!("auxide:select:{id}:3")).unwrap(),
            (id, 3)
        );
        assert!(parse_selection_id(&format!("auxide:select:{id}:3:extra")).is_err());
        assert!(parse_selection_id("something:else").is_err());
    }

    #[test]
    fn untrusted_titles_are_single_line_and_bounded() {
        assert_eq!(single_line("hello\n@everyone", 100), "hello @everyone");
        assert_eq!(single_line("abcdefgh", 5), "abcd…");
        assert!(bounded_message("x".repeat(4_000)).chars().count() <= 1_950);
    }

    fn track(title: &str) -> TrackMetadata {
        TrackMetadata {
            source_id: "id".to_owned(),
            canonical_url: Url::parse("https://www.youtube.com/watch?v=id").unwrap(),
            title: title.to_owned(),
            channel: Some("Example Channel".to_owned()),
            duration: Duration::from_secs(120),
            thumbnail_url: Some(Url::parse("https://i.ytimg.com/example.jpg").unwrap()),
        }
    }

    #[tokio::test]
    async fn progress_read_during_leave_or_replacement_cannot_describe_the_old_attempt() {
        let (player, _effects, _task) =
            crate::player::spawn_guild_player(1, 8, 8, 1, Duration::from_secs(60), 50);
        let voice = Arc::new(crate::voice::fake::FakeVoice::new());
        let session = GuildSession {
            player: player.clone(),
            voice: voice.clone(),
        };
        player
            .enqueue_all(
                vec![
                    QueueItem::new(track("a"), 1, 2),
                    QueueItem::new(track("b"), 1, 2),
                ],
                10,
            )
            .await
            .unwrap();
        // No active mixer handle yet. Duration is still available.
        let reply = BotRuntime::now_playing(&session).await.unwrap();
        let card = serde_json::to_value(&reply.embeds[0]).unwrap();
        assert_eq!(card["fields"][0]["name"], "Duration");
        for leave in [false, true] {
            let gate = Arc::new(tokio::sync::Barrier::new(2));
            voice.delay_position(gate.clone());
            let change = async {
                gate.wait().await;
                if leave {
                    player.park().await.unwrap();
                } else {
                    player.skip().await.unwrap();
                }
                gate.wait().await;
            };
            let (reply, ()) = tokio::join!(BotRuntime::now_playing(&session), async {
                time::timeout(Duration::from_secs(2), change).await.unwrap();
            });
            assert!(reply.unwrap().content.contains("track changed"));
        }
    }

    #[test]
    fn stale_duplicate_confirmations_expire_with_the_search_picker() {
        let choice = PendingSearch {
            duplicates: Duplicates::Confirm(crate::player::PlaybackId::default(), Some(10)),
            placement: Placement::Back(Uuid::new_v4()),
            created_at: Instant::now().checked_sub(SEARCH_SELECTION_TTL).unwrap(),
            guild_id: 1,
            response_channel_id: 2,
            voice_channel_id: 10,
            user_id: 3,
            tracks: vec![track("song")],
        };
        let mut choices = HashMap::from([(Uuid::new_v4(), choice)]);
        prune_searches(&mut choices);
        assert!(choices.is_empty());
    }

    #[test]
    fn saved_queues_round_trip_at_default_and_maximum_capacity() {
        let mut example = track(&"音楽 ".repeat(38));
        example.canonical_url = Url::parse("https://www.youtube.com/watch?v=abcdefghijk").unwrap();
        for count in [
            crate::config::PlaybackConfig::default().max_queue_length,
            1000,
        ] {
            let queue = Export {
                tracks: vec![example.clone(); count],
            };
            let old = serde_json::to_vec_pretty(&queue).unwrap();
            if count == 1000 {
                assert!(old.len() > 512 * 1024);
            }
            assert_eq!(Export::decode(&old).unwrap().tracks, queue.tracks);
            let bytes = queue.encode().unwrap();
            assert_eq!(Export::decode(&bytes).unwrap().tracks, queue.tracks);
        }
    }

    #[test]
    fn oversized_queue_files_are_refused_in_both_directions() {
        let queue = Export {
            tracks: vec![track(&"x".repeat(MAX_QUEUE_FILE_BYTES))],
        };
        assert!(
            queue
                .encode()
                .unwrap_err()
                .to_string()
                .contains("Remove some tracks")
        );
        assert!(Export::check_size(MAX_QUEUE_FILE_BYTES).is_ok());
        assert!(
            Export::decode(&vec![b' '; MAX_QUEUE_FILE_BYTES + 1])
                .unwrap_err()
                .to_string()
                .contains("file limit")
        );
    }

    #[test]
    fn full_history_pages_keep_every_replay_position_with_long_titles() {
        let item = QueueItem::new(track(&"x".repeat(500)), u64::MAX, 2);
        let history = vec![item; 21];
        for (page, positions) in [(1, 1..=20), (2, 21..=21)] {
            let embed = serde_json::to_value(history_embed(&history, page)).unwrap();
            let description = embed["description"].as_str().unwrap();
            assert!(description.chars().count() <= EMBED_DESCRIPTION_CHARS);
            assert_eq!(description.lines().count(), positions.clone().count());
            for (line, position) in description.lines().zip(positions) {
                assert!(line.starts_with(&format!("{position}. ")));
                assert!(line.ends_with(&mention(u64::MAX)));
            }
        }
    }

    #[test]
    fn queue_rendering_stays_inside_discord_limits() {
        let item = QueueItem::new(track(&"x".repeat(500)), 1, 2);
        let snapshot = PlayerSnapshot {
            current: Some(item.clone()),
            pending: vec![item; 100],
            voice_channel_id: Some(3),
            text_channel_id: Some(2),
            ..PlayerSnapshot::default()
        };
        let rendered = format_queue(&snapshot, 1).unwrap();
        assert!(rendered.description.chars().count() <= EMBED_DESCRIPTION_CHARS + 100);
        assert_eq!(rendered.pages, 5);
    }

    #[test]
    fn the_queue_names_who_asked_for_each_track() {
        let snapshot = PlayerSnapshot {
            current: Some(QueueItem::new(track("Playing"), 11, 2)),
            pending: vec![QueueItem::new(track("Waiting"), 22, 2)],
            voice_channel_id: Some(3),
            text_channel_id: Some(2),
            ..PlayerSnapshot::default()
        };
        let rendered = format_queue(&snapshot, 1).unwrap();
        assert!(
            rendered
                .description
                .contains("**Now playing**\nPlaying (2:00) — <@11>")
        );
        assert!(rendered.description.contains("1. Waiting (2:00) — <@22>"));
    }

    #[test]
    fn a_second_page_keeps_numbering_from_the_whole_queue() {
        let snapshot = PlayerSnapshot {
            current: Some(QueueItem::new(track("Playing"), 11, 2)),
            pending: (0..25)
                .map(|index| QueueItem::new(track(&format!("Waiting {index}")), 22, 2))
                .collect(),
            ..PlayerSnapshot::default()
        };

        let first = format_queue(&snapshot, 1).unwrap();
        assert_eq!((first.page, first.pages), (1, 2));
        assert!(first.description.contains("1. Waiting 0 "));
        assert!(first.description.contains("20. Waiting 19 "));
        assert!(!first.description.contains("21. "));

        // Positions continue rather than restarting, because the number a
        // reader sees is the number /remove takes.
        let second = format_queue(&snapshot, 2).unwrap();
        assert_eq!((second.page, second.pages), (2, 2));
        assert!(second.description.contains("21. Waiting 20 "));
        assert!(second.description.contains("25. Waiting 24 "));

        // A page past the end shows the last one rather than an empty list.
        assert_eq!(format_queue(&snapshot, 99).unwrap().page, 2);
    }

    #[test]
    fn an_empty_queue_has_nothing_to_render() {
        assert!(format_queue(&PlayerSnapshot::default(), 1).is_none());
    }

    #[test]
    fn a_track_card_carries_the_metadata_and_bounds_it() {
        let embed = track_embed(
            "Added to the queue",
            &track(&"y".repeat(400)),
            7,
            Some(3),
            None,
        );
        let json = serde_json::to_value(&embed).unwrap();
        assert_eq!(json["author"]["name"], "Added to the queue");
        assert_eq!(json["url"], "https://www.youtube.com/watch?v=id");
        assert_eq!(json["footer"]["text"], "Example Channel");
        assert_eq!(json["thumbnail"]["url"], "https://i.ytimg.com/example.jpg");
        let fields = json["fields"].as_array().unwrap();
        assert_eq!(fields[0]["value"], "2:00");
        assert_eq!(fields[1]["value"], "3");
        assert_eq!(fields[2]["value"], "<@7>");
        // Discord rejects a title over 256 characters outright, so an
        // over-long one has to be cut before it is sent, not after.
        assert!(json["title"].as_str().unwrap().chars().count() <= 256);
    }

    #[test]
    fn a_playing_track_has_no_position_to_wait_in() {
        let embed = track_embed("Now playing", &track("Playing"), 7, None, None);
        let json = serde_json::to_value(&embed).unwrap();
        let names: Vec<_> = json["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["Duration", "Requested by"]);
    }

    #[test]
    fn formats_track_durations() {
        assert_eq!(format_duration(Duration::from_secs(65)), "1:05");
        assert_eq!(format_duration(Duration::from_secs(3_665)), "1:01:05");
    }

    #[test]
    fn an_unprompted_message_prefers_a_configured_channel_over_the_request_it_came_from() {
        let mut config = guild();
        assert_eq!(announcement_channel(Some(&config), Some(50)), Some(50));
        config.announce_channel_id = Some(60);
        assert_eq!(announcement_channel(Some(&config), Some(50)), Some(60));
        assert_eq!(announcement_channel(Some(&config), None), Some(60));
    }

    #[test]
    fn a_server_with_no_entry_and_no_request_channel_stays_silent() {
        // Staying silent is the supported outcome, not a failure: it is how
        // every version before announcements behaved.
        assert_eq!(announcement_channel(None, None), None);
        assert_eq!(announcement_channel(Some(&guild()), None), None);
        assert_eq!(announcement_channel(None, Some(50)), Some(50));
    }

    #[test]
    fn a_vote_needs_half_the_room_and_never_fewer_than_two() {
        // Alone, there is nobody to agree with.
        assert_eq!(votes_needed(0), 1);
        assert_eq!(votes_needed(1), 1);
        // With one other person, half would be one — which is no vote at all.
        assert_eq!(votes_needed(2), 2);
        assert_eq!(votes_needed(3), 2);
        assert_eq!(votes_needed(4), 2);
        assert_eq!(votes_needed(5), 3);
        assert_eq!(votes_needed(9), 5);
    }

    #[test]
    fn a_run_of_positions_reads_the_way_the_queue_prints_them() {
        assert_eq!(parse_track_range("3").unwrap(), (3, 3));
        assert_eq!(parse_track_range("3-7").unwrap(), (3, 7));
        assert_eq!(parse_track_range(" 3 - 7 ").unwrap(), (3, 7));
        // Both ends are inclusive, so a single position is a run of one.
        assert_eq!(parse_track_range("7-7").unwrap(), (7, 7));

        for bad in ["0", "0-3", "7-3", "", "three", "3-", "-3", "3-4-5"] {
            assert!(parse_track_range(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn formats_the_idle_hold_in_whole_minutes() {
        assert_eq!(format_hold(Duration::from_secs(900)), "15 minutes");
        assert_eq!(format_hold(Duration::from_secs(60)), "1 minute");
        assert_eq!(format_hold(Duration::from_secs(30)), "under a minute");
    }

    #[test]
    fn a_percentage_becomes_the_scale_songbird_takes() {
        assert!((volume_scale(100) - 1.0).abs() < f32::EPSILON);
        assert!((volume_scale(30) - 0.3).abs() < f32::EPSILON);
        // Nothing should reach this clamped, but silence and amplification are
        // both worse failures than the nearest level that was asked for.
        assert!((volume_scale(0) - 0.01).abs() < f32::EPSILON);
        assert!((volume_scale(500) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn a_held_track_does_not_read_as_playing() {
        assert_eq!(playback_heading(false), "Now playing");
        assert_eq!(playback_heading(true), "Paused");
    }

    fn occupant(user_id: u64, channel_id: Option<u64>, is_bot: bool) -> VoiceOccupant {
        VoiceOccupant {
            user_id,
            channel_id,
            is_bot,
        }
    }

    #[test]
    fn skip_votes_count_the_target_room_while_voice_is_joining() {
        let waiting = [
            occupant(2, Some(10), false),
            occupant(3, Some(10), false),
            occupant(4, Some(11), false),
        ];
        assert!(occupancy(&waiting, 1, None).is_none());
        let room = occupancy(&waiting, 1, Some(10)).unwrap();
        assert_eq!(room.listeners, [2, 3].into());
        assert_eq!(votes_needed(room.listeners.len()), 2);
    }

    #[test]
    fn occupancy_counts_only_the_people_who_could_be_listening() {
        let bot = 1;
        let alone = [occupant(bot, Some(10), true)];
        assert_eq!(
            occupancy(&alone, bot, None),
            Some(Occupancy {
                channel_id: 10,
                listeners: BTreeSet::new()
            })
        );

        let attended = [occupant(bot, Some(10), true), occupant(2, Some(10), false)];
        assert_eq!(
            occupancy(&attended, bot, None).unwrap().listeners,
            [2].into()
        );

        // Someone listening somewhere else in the same server is not listening
        // here, and other music bots are not an audience either.
        let elsewhere = [
            occupant(bot, Some(10), true),
            occupant(2, Some(11), false),
            occupant(3, Some(10), true),
        ];
        assert_eq!(
            occupancy(&elsewhere, bot, None).unwrap().listeners,
            BTreeSet::new()
        );
    }

    #[test]
    fn player_errors_remain_safe_for_user_responses() {
        let error = anyhow!(PlayerError::QueueFull { max_tracks: 100 });
        assert_eq!(
            error.to_string(),
            "guild queue has reached its 100-track limit"
        );
    }
}
