use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail};
use rand::random;
use serenity::http::Http;
use tokio::{task::JoinHandle, time};
use tokio_util::sync::CancellationToken;

use super::{BotRuntime, playback::playback_worker};
use crate::player::{GuildPlayerHandle, spawn_guild_player};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct GuildSession {
    pub(super) player: GuildPlayerHandle,
    pub(super) voice: Arc<dyn crate::voice::VoiceGateway>,
}

pub(super) struct RunningSession {
    handle: GuildSession,
    cancellation: CancellationToken,
    actor: JoinHandle<()>,
    worker: JoinHandle<()>,
}

impl RunningSession {
    async fn close(self) {
        self.cancellation.cancel();
        let deadline = time::Instant::now() + SHUTDOWN_TIMEOUT;
        let _ = time::timeout_at(deadline, self.handle.player.shutdown()).await;
        for mut task in [self.actor, self.worker] {
            if time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl BotRuntime {
    /// Returns this server's player, creating it on first use.
    ///
    /// Refusing past [`DiscordConfig::max_guilds`] keeps an unbounded number of
    /// servers from becoming an unbounded number of actors and queues. It is a
    /// per-request refusal, so servers already being served keep working.
    ///
    /// [`DiscordConfig::max_guilds`]: crate::config::DiscordConfig::max_guilds
    pub(super) async fn session(&self, guild_id: u64, http: &Arc<Http>) -> Result<GuildSession> {
        let mut sessions = self.sessions.lock().await;
        if self.cancellation.is_cancelled() {
            bail!("Auxide is shutting down");
        }
        if let Some(slot) = sessions.get(&guild_id) {
            return slot
                .as_ref()
                .map(|session| session.handle.clone())
                .context("this server is disconnecting");
        }
        if sessions.len() >= self.config.discord.max_guilds {
            bail!("Auxide is already serving as many servers as it is configured to hold");
        }

        let (player, transitions, actor_task) = spawn_guild_player(
            guild_id,
            self.config.playback.max_queue_length,
            self.config.playback.actor_mailbox_capacity,
            random(),
            Duration::from_secs(self.config.playback.idle_timeout_seconds),
            self.config.playback.starting_volume_percent(),
        );
        let voice = self.voice_factory.create(guild_id);
        let cancellation = self.cancellation.child_token();
        let worker_task = tokio::spawn(playback_worker(
            guild_id,
            player.clone(),
            transitions,
            Arc::clone(&voice),
            self.announcer(http),
            self.observability.clone(),
            cancellation.clone(),
        ));
        let session = GuildSession { player, voice };
        sessions.insert(
            guild_id,
            Some(RunningSession {
                handle: session.clone(),
                cancellation,
                actor: actor_task,
                worker: worker_task,
            }),
        );
        self.observability
            .set_guild_players(sessions.len().try_into().unwrap_or(u64::MAX));
        tracing::info!(guild_id, servers = sessions.len(), "started a guild player");
        Ok(session)
    }

    /// Returns a server's player only if it already has one.
    ///
    /// Voice traffic arrives for every server Auxide sits in, including ones
    /// that have never issued a command, so this deliberately cannot create a
    /// player the way [`BotRuntime::session`] does.
    pub(super) async fn existing_session(&self, guild_id: u64) -> Option<GuildSession> {
        self.sessions
            .lock()
            .await
            .get(&guild_id)
            .and_then(Option::as_ref)
            .map(|session| session.handle.clone())
    }

    pub(super) async fn retire_session(&self, guild_id: u64) {
        let entry = self
            .sessions
            .lock()
            .await
            .get_mut(&guild_id)
            .and_then(Option::take);
        if let Some(entry) = entry {
            entry.close().await;
            let mut sessions = self.sessions.lock().await;
            sessions.remove(&guild_id);
            self.observability
                .set_guild_players(sessions.len().try_into().unwrap_or(u64::MAX));
        }
    }

    pub(super) async fn shutdown(&self) {
        self.cancellation.cancel();
        let sessions = std::mem::take(&mut *self.sessions.lock().await);
        futures_util::future::join_all(sessions.into_values().flatten().map(RunningSession::close))
            .await;
        self.observability.set_guild_players(0);
    }
}
