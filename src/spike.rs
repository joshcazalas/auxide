use crate::shutdown::shutdown_signal;
use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail};
use futures_util::{
    FutureExt as _,
    future::{Fuse, FusedFuture as _},
};
use secrecy::ExposeSecret;
use serenity::{
    Client,
    all::{ChannelId, GatewayIntents, GuildId, Ready},
    async_trait,
    client::{Context, EventHandler},
};
use songbird::{
    Event, EventContext, EventHandler as VoiceEventHandler, SerenityInit, Songbird, TrackEvent,
    input::{File, Input},
    tracks::PlayMode,
};
use tokio::{sync::oneshot, task::JoinHandle, time};
use url::Url;

use crate::{
    audio::{AudioPipeline, StreamHealth},
    config::Config,
    source::{SourceResolver, YouTubeResolver},
};

type ClientTask = Fuse<JoinHandle<serenity::Result<()>>>;

const GATEWAY_READY_TIMEOUT: Duration = Duration::from_secs(30);
const PLAYBACK_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub enum VoiceSpikeSource {
    File(PathBuf),
    YouTube(Url),
}

#[derive(Debug)]
struct ReadyHandler {
    ready: tokio::sync::Mutex<Option<oneshot::Sender<()>>>,
}

#[async_trait]
impl EventHandler for ReadyHandler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        tracing::info!(bot_user = %ready.user.name, "Discord gateway is ready");
        if let Some(ready) = self.ready.lock().await.take() {
            let _ = ready.send(());
        }
    }
}

#[derive(Debug)]
struct TrackFinished {
    health: StreamHealth,
    finished: tokio::sync::Mutex<Option<oneshot::Sender<Result<(), String>>>>,
}

#[async_trait]
impl VoiceEventHandler for TrackFinished {
    async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
        let result = if let EventContext::Track(tracks) = context {
            match *tracks {
                [(state, _)] => match &state.playing {
                    PlayMode::Errored(error) => Err(format!("{error}")),
                    _ => self.health.check(),
                },
                _ => Err("Songbird returned an unexpected track count".to_owned()),
            }
        } else {
            Err("Songbird returned an unexpected track event".to_owned())
        };
        if let Some(finished) = self.finished.lock().await.take() {
            let _ = finished.send(result);
        }
        Some(Event::Cancel)
    }
}

/// Runs a one-track, non-interactive Discord voice validation.
///
/// The caller must provide an already-created guild and voice channel. This function never
/// registers application commands or creates Discord resources.
///
/// # Errors
///
/// Returns an error if the guild is not allowlisted, source preparation fails, Discord cannot
/// connect, voice playback fails, or a safety timeout expires.
pub async fn run_voice_spike(
    config: &Config,
    guild_id: u64,
    channel_id: u64,
    source: VoiceSpikeSource,
) -> Result<()> {
    if guild_id == 0 || channel_id == 0 {
        bail!("guild and channel IDs must be non-zero Discord snowflakes");
    }
    if !config.allows_guild(guild_id) {
        bail!("guild {guild_id} is not in the configuration allowlist");
    }

    let token = config
        .load_discord_token()
        .context("failed to load the Discord token")?;
    let input = prepare_input(config, source).await?;
    let voice = Songbird::serenity();
    let (ready_tx, ready_rx) = oneshot::channel();
    let handler = ReadyHandler {
        ready: tokio::sync::Mutex::new(Some(ready_tx)),
    };
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let mut client = Client::builder(token.expose_secret(), intents)
        .event_handler(handler)
        .register_songbird_with(Arc::clone(&voice))
        .await
        .context("failed to construct the Discord client")?;
    let shard_manager = Arc::clone(&client.shard_manager);
    let mut client_task = tokio::spawn(async move { client.start().await }).fuse();

    let result = run_after_gateway_ready(
        config,
        GuildId::new(guild_id),
        ChannelId::new(channel_id),
        input,
        Arc::clone(&voice),
        ready_rx,
        &mut client_task,
    )
    .await;

    if let Err(error) = voice.remove(GuildId::new(guild_id)).await {
        tracing::warn!(%error, guild_id, "failed to leave voice cleanly");
    }
    shard_manager.shutdown_all().await;
    finish_client(client_task, result).await
}

async fn finish_client(client_task: ClientTask, result: Result<()>) -> Result<()> {
    // Either select may already have consumed the JoinHandle and reported
    // its result. Only a still-pending task needs the shutdown grace period.
    if client_task.is_terminated() {
        return result;
    }
    match time::timeout(Duration::from_secs(5), client_task).await {
        Ok(Ok(Err(error))) if result.is_ok() => {
            return Err(error).context("Discord client stopped unexpectedly");
        }
        Ok(Err(error)) if result.is_ok() => {
            return Err(error).context("Discord client task failed");
        }
        Err(_) => tracing::warn!("Discord client did not stop within the cleanup timeout"),
        _ => {}
    }

    result
}

async fn join_or_shutdown<T>(
    join: impl Future<Output = T>,
    shutdown: impl Future<Output = &'static str>,
) -> Result<T> {
    tokio::select! {
        biased;
        signal = shutdown => bail!("received {signal} while joining voice"),
        result = join => Ok(result),
    }
}

async fn run_after_gateway_ready(
    config: &Config,
    guild_id: GuildId,
    channel_id: ChannelId,
    prepared: (Input, StreamHealth),
    voice: Arc<Songbird>,
    ready: oneshot::Receiver<()>,
    client_task: &mut ClientTask,
) -> Result<()> {
    // Keep the same listeners registered from gateway startup through playback.
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        signal = &mut shutdown => {
            bail!("received {signal} before Discord gateway became ready");
        }
        ready = ready => ready.context("Discord gateway stopped before becoming ready")?,
        client = &mut *client_task => {
            return match client {
                Ok(Ok(())) => Err(anyhow!("Discord client stopped before becoming ready")),
                Ok(Err(error)) => Err(error).context("Discord client failed before becoming ready"),
                Err(error) => Err(error).context("Discord client task failed before becoming ready"),
            };
        }
        () = time::sleep(GATEWAY_READY_TIMEOUT) => {
            bail!("Discord gateway did not become ready within {GATEWAY_READY_TIMEOUT:?}");
        }
    }

    tracing::info!(
        guild_id = guild_id.get(),
        channel_id = channel_id.get(),
        "joining voice"
    );
    let call = join_or_shutdown(voice.join(guild_id, channel_id), &mut shutdown)
        .await?
        .context("failed to join the Discord voice channel")?;
    tracing::info!(
        guild_id = guild_id.get(),
        channel_id = channel_id.get(),
        "voice connection established"
    );

    let (input, health) = prepared;
    let _cancel = health.cancel_on_drop();
    let handle = call.lock().await.play_only_input(input);
    // The spike is the control case for the acceptance gate, so it has to be
    // as loud as the bot proper rather than a different reference point.
    handle
        .set_volume(config.playback.output_volume)
        .context("failed to set playback volume")?;
    let (finished_tx, finished_rx) = oneshot::channel();
    handle
        .add_event(
            Event::Track(TrackEvent::End),
            TrackFinished {
                health,
                finished: tokio::sync::Mutex::new(Some(finished_tx)),
            },
        )
        .context("failed to subscribe to track completion")?;

    let playback_timeout = Duration::from_secs(config.playback.max_track_duration_seconds)
        .saturating_add(PLAYBACK_GRACE);
    tracing::info!(?playback_timeout, "voice playback started");
    let result = tokio::select! {
        finished = finished_rx => match finished {
            Ok(Ok(())) => {
                tracing::info!("voice playback completed");
                Ok(())
            }
            Ok(Err(error)) => Err(anyhow!("voice playback failed: {error}")),
            Err(_) => Err(anyhow!("voice playback completion event was dropped")),
        },
        client = &mut *client_task => match client {
            Ok(Ok(())) => Err(anyhow!("Discord client stopped during voice playback")),
            Ok(Err(error)) => Err(error).context("Discord client failed during voice playback"),
            Err(error) => Err(error).context("Discord client task failed during voice playback"),
        },
        () = time::sleep(playback_timeout) => {
            Err(anyhow!("voice playback exceeded its {playback_timeout:?} safety timeout"))
        }
        signal = &mut shutdown => {
            tracing::info!(signal, "shutdown requested during voice playback");
            Ok(())
        }
    };
    let _ = handle.stop();
    result
}

async fn prepare_input(config: &Config, source: VoiceSpikeSource) -> Result<(Input, StreamHealth)> {
    match source {
        VoiceSpikeSource::File(path) => {
            let path = tokio::fs::canonicalize(&path).await.with_context(|| {
                format!("failed to resolve local audio file {}", path.display())
            })?;
            let metadata = tokio::fs::metadata(&path).await.with_context(|| {
                format!("failed to inspect local audio file {}", path.display())
            })?;
            if !metadata.is_file() {
                bail!(
                    "local audio source is not a regular file: {}",
                    path.display()
                );
            }
            Ok((File::new(path).into(), StreamHealth::default()))
        }
        VoiceSpikeSource::YouTube(url) => {
            let resolver = Arc::new(YouTubeResolver::new(
                config.youtube.clone(),
                &config.playback,
            ));
            let metadata = resolver.inspect(&url).await?;
            tracing::info!(
                source_id = %metadata.source_id,
                duration_seconds = metadata.duration.as_secs(),
                title = %metadata.title,
                "YouTube source inspected"
            );
            AudioPipeline::new(resolver, config.playback.output_volume)?
                .prepare_tracked(&metadata)
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_interrupts_a_pending_voice_handshake() {
        let (started, joining) = oneshot::channel();
        let join = async {
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        };
        let shutdown = async {
            joining.await.unwrap();
            "SIGTERM"
        };
        let error = time::timeout(Duration::from_secs(1), join_or_shutdown(join, shutdown))
            .await
            .expect("a pending join must not delay shutdown")
            .unwrap_err();
        assert!(error.to_string().contains("SIGTERM"));
    }

    #[tokio::test]
    async fn cleanup_preserves_the_error_after_either_client_exit() {
        for stage in ["before becoming ready", "during voice playback"] {
            let mut client: ClientTask = tokio::spawn(async { Ok(()) }).fuse();
            (&mut client).await.unwrap().unwrap();
            let error = time::timeout(
                Duration::from_secs(1),
                finish_client(client, Err(anyhow!(stage))),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert_eq!(error.to_string(), stage);
        }
    }

    #[tokio::test]
    async fn cleanup_observes_unconsumed_completion_and_cancellation() {
        let client = tokio::spawn(async { Ok(()) }).fuse();
        finish_client(client, Ok(())).await.unwrap();

        let client = tokio::spawn(std::future::pending::<serenity::Result<()>>());
        client.abort();
        let error = finish_client(client.fuse(), Ok(())).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<tokio::task::JoinError>()
                .unwrap()
                .is_cancelled()
        );
    }
}
