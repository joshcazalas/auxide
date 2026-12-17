//! Applies guild player transitions to voice and reports playback outcomes to the actor.

use std::sync::Arc;

use serenity::async_trait;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::{Announcement, Announcer, single_line, track_embed, volume_scale};
use crate::{
    observability::ObservabilityState,
    player::{GuildPlayerHandle, PlaybackDirective, PlaybackId, PlayerTransition, QueueItem},
    voice::{TrackEnded, VoiceError, VoiceGateway},
};

impl Announcer {
    fn expiry_notice(&self) -> Announcement {
        Announcement::text(format!(
            "The queue I kept when I left has expired after {}.",
            self.idle_hold()
        ))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn playback_worker(
    guild_id: u64,
    player: GuildPlayerHandle,
    mut transitions: mpsc::Receiver<PlayerTransition>,
    voice: Arc<dyn VoiceGateway>,
    announcer: Announcer,
    observability: ObservabilityState,
    cancellation: CancellationToken,
) {
    let (feedback, reports) = watch::channel(None::<WorkerFailure>);
    let playback = async {
        let mut deferred: Option<PlayerTransition> = None;

        loop {
            let transition = if let Some(transition) = deferred.take() {
                Some(transition)
            } else {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => None,
                    transition = transitions.recv() => transition,
                }
            };
            let Some(transition) = transition else {
                break;
            };
            // Every transition carries the session's level, so the worker never has
            // to be told it separately — a track starting later reads it from here
            // and a change to it while one plays arrives as its own directive.
            let volume = volume_scale(transition.snapshot.volume_percent);
            let origin = transition.snapshot.text_channel_id;

            match transition.directive {
                PlaybackDirective::None => {}
                PlaybackDirective::Stop => voice.stop().await,
                PlaybackDirective::Join(channel_id) => {
                    if let Err(error) = voice.join(channel_id).await {
                        tracing::warn!(%error, guild_id, channel_id, "failed to take a voice channel");
                        let failure = WorkerFailure::Channel {
                            channel_id,
                            attempt: transition.playback_id,
                            origin,
                            error: error.to_string(),
                        };
                        player.set_connection(None);
                        feedback.send_replace(Some(failure));
                    } else {
                        player.set_connection(Some(channel_id));
                    }
                }
                PlaybackDirective::Pause => voice.pause().await,
                PlaybackDirective::Resume => voice.resume().await,
                PlaybackDirective::SetVolume => voice.set_volume(volume).await,
                PlaybackDirective::StopAndDisconnect | PlaybackDirective::Disconnect => {
                    player.set_connection(None);
                    voice.leave().await;
                }
                PlaybackDirective::IdleExpired => {
                    announcer
                        .announce(guild_id, origin, announcer.expiry_notice())
                        .await;
                }
                PlaybackDirective::IdleDisconnect(_) | PlaybackDirective::ScheduledStop => {
                    player.set_connection(None);
                    voice.leave().await;
                    let notice =
                        if let PlaybackDirective::IdleDisconnect(hold) = transition.directive {
                            announcer.idle_disconnect_notice(hold)
                        } else {
                            Announcement::text(
                                "Stopped as scheduled, cleared the queue, and disconnected.",
                            )
                        };
                    announcer.announce(guild_id, origin, notice).await;
                }
                PlaybackDirective::Play(item) | PlaybackDirective::Replace(item) => {
                    voice.stop().await;
                    // start_track checks the live target after preparation.
                    match start_track(
                        guild_id,
                        &player,
                        &mut transitions,
                        voice.as_ref(),
                        &announcer,
                        &observability,
                        &cancellation,
                        item,
                        transition.playback_id,
                        volume,
                        transition.start_is_answered,
                        transition.snapshot.paused(),
                    )
                    .await
                    {
                        StartTrackOutcome::Started | StartTrackOutcome::Stale => {}
                        StartTrackOutcome::Failed(failure) => {
                            if matches!(failure, WorkerFailure::Channel { .. }) {
                                player.set_connection(None);
                            }
                            feedback.send_replace(Some(failure));
                        }
                        StartTrackOutcome::Superseded(next) => deferred = Some(*next),
                        StartTrackOutcome::Shutdown => break,
                    }
                }
            }
        }

        drop(transitions);
        drop(feedback);
        voice.leave().await;
    };
    let report = report_failures(guild_id, &player, &announcer, reports);
    tokio::join!(playback, report);
}

/// Report failures while playback keeps draining the actor's bounded output.
/// Only the latest pending failure can concern the current playback target.
async fn report_failures(
    guild_id: u64,
    player: &GuildPlayerHandle,
    announcer: &Announcer,
    mut reports: watch::Receiver<Option<WorkerFailure>>,
) {
    while reports.changed().await.is_ok() {
        let Some(failure) = reports.borrow_and_update().clone() else {
            continue;
        };
        match failure {
            WorkerFailure::Channel {
                channel_id,
                attempt,
                origin,
                error,
            } => {
                give_up_the_channel(
                    guild_id, player, announcer, channel_id, attempt, origin, &error,
                )
                .await;
            }
            WorkerFailure::Track(item, playback_id, error) => {
                fail_track(guild_id, player, announcer, &item, playback_id, &error).await;
            }
            WorkerFailure::Preparation(item, playback_id, error, unavailable) => {
                let Ok(transition) = player.preparation_failed(playback_id, unavailable).await
                else {
                    continue;
                };
                let message = match transition.directive {
                    PlaybackDirective::None => continue,
                    PlaybackDirective::Disconnect => format!(
                        "I couldn't prepare audio, so I left and kept the queue for {}. Use `/join` to retry. {}",
                        announcer.idle_hold(),
                        single_line(&error, 200)
                    ),
                    _ => format!(
                        "Skipping **{}** — {}.",
                        single_line(&item.track.title, 150),
                        single_line(&error, 200)
                    ),
                };
                tracing::warn!(guild_id, %error, "audio preparation failed");
                announcer
                    .announce(
                        guild_id,
                        Some(item.response_channel_id),
                        Announcement::text(message),
                    )
                    .await;
            }
        }
    }
}

/// Stops pretending to hold a channel that could not be taken, and says so.
///
/// The player records the channel as soon as somebody asks for it, before the
/// worker has tried. When the attempt fails, nothing used to correct that, and
/// the session went on believing it was connected: `/join` had already answered
/// that Auxide was in, `require_same_voice` agreed, so `/pause` and `/volume`
/// were accepted and did nothing at all against a connection that did not
/// exist. A quarter of an hour later the idle countdown announced leaving a
/// channel never entered.
///
/// Parking is the honest state — no channel held, the queue kept — and it is
/// also the recoverable one, because `/join` and `/play` both bring a parked
/// session back. So a failed join leaves something to retry rather than
/// something to restart.
///
/// The room is told because nothing else will. The reply to `/join` went out
/// before the attempt and cannot be taken back, and a `/play` whose track never
/// starts is otherwise just silence.
async fn give_up_the_channel(
    guild_id: u64,
    player: &GuildPlayerHandle,
    announcer: &Announcer,
    channel_id: u64,
    attempt: PlaybackId,
    text_channel_id: Option<u64>,
    error: &str,
) {
    if let Err(error) = player.park_in(channel_id, attempt).await {
        tracing::debug!(%error, guild_id, "the session had already given the channel up");
        return;
    }
    announcer
        .announce(
            guild_id,
            text_channel_id,
            Announcement::text(format!(
                "I could not join the voice channel — {}. Anything queued is kept for {}; \
                 `/play` or `/join` will try again.",
                single_line(error, 200),
                announcer.idle_hold()
            )),
        )
        .await;
}

#[derive(Clone)]
enum WorkerFailure {
    Channel {
        channel_id: u64,
        attempt: PlaybackId,
        origin: Option<u64>,
        error: String,
    },
    Track(Box<QueueItem>, PlaybackId, String),
    Preparation(Box<QueueItem>, PlaybackId, String, bool),
}

enum StartTrackOutcome {
    Started,
    Superseded(Box<PlayerTransition>),
    Failed(WorkerFailure),
    Stale,
    Shutdown,
}

#[allow(clippy::too_many_arguments)]
async fn start_track(
    guild_id: u64,
    player: &GuildPlayerHandle,
    transitions: &mut mpsc::Receiver<PlayerTransition>,
    voice: &dyn VoiceGateway,
    announcer: &Announcer,
    observability: &ObservabilityState,
    cancellation: &CancellationToken,
    item: QueueItem,
    playback_id: PlaybackId,
    volume: f32,
    // Whether the command that queued this track is already naming it.
    start_is_answered: bool,
    mut paused: bool,
) -> StartTrackOutcome {
    // Preparing reaches the network and takes seconds, so a skip arriving in
    // the middle of it has to be able to supersede the track being prepared.
    let preparation = voice.prepare(&item.track);
    tokio::pin!(preparation);
    let mut ready = None;
    let mut volume = volume;
    let prepared = loop {
        if !paused && let Some(input) = ready.take() {
            break input;
        }
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return StartTrackOutcome::Shutdown,
            next = transitions.recv() => {
                let Some(next) = next else { return StartTrackOutcome::Shutdown };
                match next.directive {
                    PlaybackDirective::SetVolume => volume = volume_scale(next.snapshot.volume_percent),
                    PlaybackDirective::Pause => paused = true,
                    PlaybackDirective::Resume => paused = false,
                    _ => return StartTrackOutcome::Superseded(Box::new(next)),
                }
            }
            result = &mut preparation, if ready.is_none() => {
                observability.record_source_resolution(result.is_ok());
                match result {
                    Ok(input) => ready = Some(input),
                    Err(error) => {
                        return StartTrackOutcome::Failed(WorkerFailure::Preparation(
                            Box::new(item.clone()), playback_id, error.to_string(), matches!(error, VoiceError::SourceUnavailable(_)),
                        ));
                    }
                }
            }
        }
    };
    let (current, channel_id) = player.playback_target();
    if current != Some(playback_id) {
        tracing::debug!(guild_id, queue_id = %item.queue_id, "discarding stale prepared source");
        return StartTrackOutcome::Stale;
    }
    let Some(channel_id) = channel_id else {
        return StartTrackOutcome::Stale;
    };

    let ended = Arc::new(RuntimeTrackFinished {
        playback_id,
        player: player.clone(),
        guild_id,
        item: item.clone(),
        announcer: announcer.clone(),
    });
    if let Err(error) = voice
        .play(player, channel_id, playback_id, prepared, volume, ended)
        .await
    {
        // Whether the channel or the track is at fault decides what to do next,
        // and the error already says which. Advancing past a track the channel
        // refused would work through the whole queue at a quarter of a minute
        // each, failing identically every time and saying nothing.
        if matches!(error, VoiceError::Join(_)) {
            tracing::warn!(%error, guild_id, channel_id, "failed to take a voice channel for a track");
            return StartTrackOutcome::Failed(WorkerFailure::Channel {
                channel_id,
                attempt: playback_id,
                origin: Some(item.response_channel_id),
                error: error.to_string(),
            });
        }
        return StartTrackOutcome::Failed(WorkerFailure::Track(
            Box::new(item.clone()),
            playback_id,
            error.to_string(),
        ));
    }
    // The join succeeded even if the target changed while connecting. Let
    // the queued control handle that connection without announcing old audio.
    if player.playback_target() != (Some(playback_id), Some(channel_id)) {
        return StartTrackOutcome::Started;
    }
    tracing::info!(
        guild_id,
        channel_id,
        queue_id = %item.queue_id,
        source_id = %item.track.source_id,
        title = %single_line(&item.track.title, 200),
        "playback submitted"
    );
    player.set_connection(Some(channel_id));
    // A track that started the moment somebody asked for it has already been
    // named, by the reply to the command that asked. Saying it again here put
    // the same card in the same channel twice, seconds apart.
    if announcer.announces_tracks(guild_id) && !start_is_answered {
        announcer
            .announce(
                guild_id,
                Some(item.response_channel_id),
                Announcement::card(track_embed(
                    "Now playing",
                    &item.track,
                    item.requested_by,
                    None,
                    None,
                )),
            )
            .await;
    }
    StartTrackOutcome::Started
}

/// Applies the failure atomically before reporting it. Late errors from a
/// skipped track neither advance its replacement nor send a stale notice.
async fn fail_track(
    guild_id: u64,
    player: &GuildPlayerHandle,
    announcer: &Announcer,
    item: &QueueItem,
    playback_id: PlaybackId,
    error: &str,
) {
    let Ok(transition) = player.track_failed(playback_id).await else {
        return;
    };
    if matches!(transition.directive, PlaybackDirective::None) {
        return;
    }
    tracing::warn!(
        error, guild_id, queue_id = %item.queue_id,
        source_id = %item.track.source_id, "track failed; advancing"
    );
    announcer
        .announce(
            guild_id,
            Some(item.response_channel_id),
            Announcement::text(format!(
                "Skipping **{}** — {}.",
                single_line(&item.track.title, 150),
                single_line(error, 200),
            )),
        )
        .await;
}

struct RuntimeTrackFinished {
    playback_id: PlaybackId,
    player: GuildPlayerHandle,
    guild_id: u64,
    item: QueueItem,
    announcer: Announcer,
}

#[async_trait]
impl TrackEnded for RuntimeTrackFinished {
    async fn disconnected(&self, channel_id: u64) {
        if self
            .player
            .park_in(channel_id, self.playback_id)
            .await
            .is_err()
        {
            return;
        }
        tracing::warn!(
            guild_id = self.guild_id,
            channel_id,
            "lost voice connection"
        );
        self.announcer.announce(
            self.guild_id,
            Some(self.item.response_channel_id),
            Announcement::text(format!(
                "I lost the voice connection. I'll keep the queue for {}. Use `/join` to restart the current track.",
                self.announcer.idle_hold()
            )),
        ).await;
    }

    async fn ended(&self, result: Result<(), String>) {
        if let Err(error) = result {
            fail_track(
                self.guild_id,
                &self.player,
                &self.announcer,
                &self.item,
                self.playback_id,
                &error,
            )
            .await;
        } else if let Err(error) = self.player.track_finished(self.playback_id).await {
            tracing::debug!(%error, guild_id = self.guild_id, queue_id = %self.item.queue_id, "track completion arrived after shutdown");
        }
    }
}

/// End-to-end tests of a real player driving a real worker, with a fake voice
/// channel on the far side.
///
/// Everything here was unprovable before the gateway became a trait: each test
/// asserts on the sequence of things that reached voice, which is the step
/// between a queue deciding something and anybody hearing it.
#[cfg(test)]
mod tests;
