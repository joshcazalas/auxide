//! Client side of the guild actor and the messages it accepts.

use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

use rand::{SeedableRng, rngs::StdRng};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use uuid::Uuid;

use super::{
    BulkEnqueue, ClearOutcome, Departure, Duplicates, GuildPlayer, Hold, Placement, PlaybackId,
    PlayerError, PlayerSnapshot, PlayerTransition, QueueItem, Release, RemoveOutcome,
    RemovedTracks, RepeatMode, ShuffleChange, SkipOutcome, SkipVerdict, StopWhen,
};

#[derive(Clone, Debug)]
pub struct GuildPlayerHandle {
    target: watch::Receiver<(Option<PlaybackId>, Option<u64>)>,
    queue_session: watch::Receiver<Uuid>,
    guild_id: u64,
    commands: mpsc::Sender<PlayerCommand>,
    connected: watch::Sender<Option<u64>>,
}

impl GuildPlayerHandle {
    #[must_use]
    pub const fn guild_id(&self) -> u64 {
        self.guild_id
    }

    /// Capture before resolving a request. The actor checks it atomically
    /// with enqueue, even if a replacement queue is already playing.
    pub(crate) fn queue_session(&self) -> Uuid {
        *self.queue_session.borrow()
    }

    /// Adds one item to the bounded guild queue.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::QueueFull`] when the configured track limit has been reached, or a
    /// channel error if the actor has stopped.
    pub async fn enqueue(
        &self,
        item: QueueItem,
        voice_channel_id: u64,
    ) -> Result<PlayerTransition, PlayerError> {
        self.enqueue_checked(
            item,
            voice_channel_id,
            Placement::Back(self.queue_session()),
            Duplicates::Allow,
        )
        .await
    }

    pub(crate) async fn enqueue_checked(
        &self,
        item: QueueItem,
        voice_channel_id: u64,
        placement: Placement,
        duplicates: Duplicates,
    ) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Enqueue {
            item: Box::new(item),
            placement,
            duplicates,
            voice_channel_id,
            reply,
        })
        .await?
    }

    /// Adds as many items as the queue has room for, in one step.
    ///
    /// A playlist is one request, so it takes one pass through the actor rather
    /// than one per track: nobody else's addition can land in the middle of it,
    /// and it produces one answer rather than fifty.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::QueueFull`] only when there was no room for even
    /// one item, [`PlayerError::VoiceChannelConflict`] when a session is already
    /// running elsewhere, or a channel error if the actor has stopped.
    pub async fn enqueue_all(
        &self,
        items: Vec<QueueItem>,
        voice_channel_id: u64,
    ) -> Result<BulkEnqueue, PlayerError> {
        self.enqueue_batch(items, voice_channel_id, false, self.queue_session())
            .await
    }

    pub(crate) async fn enqueue_batch(
        &self,
        items: Vec<QueueItem>,
        voice_channel_id: u64,
        skip_duplicates: bool,
        queue_session: Uuid,
    ) -> Result<BulkEnqueue, PlayerError> {
        self.request(|reply| PlayerCommand::EnqueueAll {
            queue_session,
            items,
            skip_duplicates,
            voice_channel_id,
            reply,
        })
        .await?
    }

    pub(crate) async fn retain_voters(
        &self,
        channel_id: u64,
        listeners: BTreeSet<u64>,
    ) -> Result<(), PlayerError> {
        self.commands
            .send(PlayerCommand::RetainVoters {
                channel_id,
                listeners,
            })
            .await
            .map_err(|_| PlayerError::Stopped)
    }

    /// Counts a vote to skip the current track, and skips once enough agree.
    ///
    /// `needed` comes from how many people are listening, which the actor
    /// cannot see. Voting for a track twice is not an error and does not count
    /// twice.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::NothingPlaying`] when there is nothing to skip,
    /// or a channel error if the actor has stopped.
    pub async fn vote_skip(&self, user_id: u64, needed: usize) -> Result<SkipVerdict, PlayerError> {
        self.request(|reply| PlayerCommand::VoteSkip {
            user_id,
            needed,
            reply,
        })
        .await?
    }

    pub(crate) async fn move_track(
        &self,
        from: usize,
        to: usize,
        channel: u64,
    ) -> Result<PlayerSnapshot, PlayerError> {
        self.request(|reply| PlayerCommand::Move {
            from,
            to,
            channel,
            reply,
        })
        .await?
    }

    /// Drops a run of waiting tracks, counting from one.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::NoSuchPosition`] when the run starts past the end
    /// of the queue, or a channel error if the actor has stopped.
    pub async fn remove_range(&self, from: usize, to: usize) -> Result<RemovedTracks, PlayerError> {
        self.request(|reply| PlayerCommand::RemoveRange { from, to, reply })
            .await?
    }

    /// Drops every waiting track one person queued.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn remove_requester(&self, user_id: u64) -> Result<RemovedTracks, PlayerError> {
        self.request(|reply| PlayerCommand::RemoveRequester { user_id, reply })
            .await
    }

    /// Removes the current item and advances atomically to the next item, if any.
    ///
    /// Skipping the last track stops playback and starts the idle timer rather
    /// than disconnecting, so the queue can be refilled without rejoining.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn skip(&self) -> Result<SkipOutcome, PlayerError> {
        self.request(|reply| PlayerCommand::Skip { reply }).await
    }

    pub(crate) async fn schedule_stop(
        &self,
        channel: u64,
        origin: u64,
        when: Option<StopWhen>,
    ) -> Result<bool, PlayerError> {
        self.request(|reply| PlayerCommand::ScheduleStop {
            channel,
            origin,
            when,
            reply,
        })
        .await?
    }

    /// Clears the current item and all pending items.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn stop(&self) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Stop { reply }).await
    }

    /// Drops everything waiting, and leaves the current track playing.
    ///
    /// The difference from [`GuildPlayerHandle::stop`] is the whole point:
    /// throwing out a queue somebody filled with the wrong thing should not
    /// also mean ending the session.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn clear(&self) -> Result<ClearOutcome, PlayerError> {
        self.request(|reply| PlayerCommand::Clear { reply }).await
    }

    /// Takes one waiting track out of the queue, counting from one.
    ///
    /// Positions are the ones `/queue` prints, and they only ever refer to
    /// waiting tracks — the current one is `/skip`'s business.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::NoSuchPosition`] when nothing is waiting there,
    /// or a channel error if the actor has stopped.
    pub async fn remove(&self, position: usize) -> Result<RemoveOutcome, PlayerError> {
        self.request(|reply| PlayerCommand::Remove { position, reply })
            .await?
    }

    /// Stops the current track where it is, for the given reason.
    ///
    /// Holding starts the idle countdown. A held session is playing nothing to
    /// people who may well have wandered off, which is the same situation an
    /// exhausted queue is in, and it should end the same way.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::NothingPlaying`] when there is no current track,
    /// [`PlayerError::AlreadyPaused`] when it is already held, or a channel
    /// error if the actor has stopped.
    pub async fn hold(&self, reason: Hold) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Hold { reason, reply })
            .await?
    }

    /// Continues a held track.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::NotPaused`] when a [`Release::Anything`] finds
    /// nothing held, or a channel error if the actor has stopped. A narrower
    /// release finding nothing of its kind is not an error — somebody walking
    /// back in should not fail because nobody had left.
    pub async fn release(&self, scope: Release) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Release { scope, reply })
            .await?
    }

    /// Gives up the voice channel while keeping the queue.
    ///
    /// The difference from [`GuildPlayerHandle::stop`] is what makes leaving
    /// worth saying separately: coming back finds the queue as it was. The
    /// current track restarts rather than resuming, because the connection it
    /// was playing through is gone.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::NotConnected`] when there is no channel to give
    /// up, or a channel error if the actor has stopped.
    pub async fn park(&self) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Park {
            expected: None,
            reply,
        })
        .await?
    }

    /// Takes a voice channel, and picks a parked queue back up.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::VoiceChannelConflict`] when a session is already
    /// running elsewhere, or a channel error if the actor has stopped.
    pub async fn join(&self, voice_channel_id: u64) -> Result<PlayerTransition, PlayerError> {
        self.join_from(voice_channel_id, None).await
    }

    pub(crate) async fn join_from(
        &self,
        voice_channel_id: u64,
        origin: Option<u64>,
    ) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Join {
            voice_channel_id,
            origin,
            reply,
        })
        .await?
    }

    /// Sets the level every track in this session plays at.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerError::VolumeOutOfRange`] outside 1..=100, or a channel
    /// error if the actor has stopped.
    pub async fn set_volume(&self, percent: u16) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::SetVolume { percent, reply })
            .await?
    }

    pub(crate) async fn set_fair(&self, enabled: bool, channel: u64) -> Result<(), PlayerError> {
        self.request(|reply| PlayerCommand::SetFair {
            enabled,
            channel,
            reply,
        })
        .await?
    }

    /// Turns shuffle on or off, or reorders the waiting tracks once.
    ///
    /// Both use the actor's private random-number generator, so a run is
    /// reproducible from the seed it was started with.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped or fair queueing controls the order.
    pub async fn shuffle(&self, change: ShuffleChange) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Shuffle { change, reply })
            .await?
    }

    /// Sets what the queue does when a track ends.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn set_repeat(&self, repeat: RepeatMode) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::SetRepeat { repeat, reply })
            .await
    }

    /// Returns what has already played, most recent first.
    ///
    /// Off the snapshot deliberately: a snapshot is cloned onto every
    /// transition, and carrying fifty played tracks through each one would cost
    /// far more than the two commands that ask for them.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn history(&self) -> Result<Vec<QueueItem>, PlayerError> {
        self.request(|reply| PlayerCommand::History { reply }).await
    }

    /// Returns an immutable copy of the current guild state.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn snapshot(&self) -> Result<PlayerSnapshot, PlayerError> {
        self.request(|reply| PlayerCommand::Snapshot { reply })
            .await
    }

    /// Applies a completion only if it belongs to the current playback attempt.
    ///
    /// Stale callbacks are intentionally ignored, which prevents a late completion from a
    /// skipped track from advancing the replacement track.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn track_finished(
        &self,
        playback_id: PlaybackId,
    ) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::TrackFinished {
            playback_id,
            reason: Departure::Finished,
            reply,
        })
        .await
    }

    /// Removes a failed current track without repeating it or filing it in history.
    /// Stale failures leave the current track untouched.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has stopped.
    pub async fn track_failed(
        &self,
        playback_id: PlaybackId,
    ) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::TrackFinished {
            playback_id,
            reason: Departure::Failed,
            reply,
        })
        .await
    }

    /// Publish completed voice operations without waiting on the actor's
    /// mailbox while it may be waiting to send another playback directive.
    pub(crate) fn set_connection(&self, channel: Option<u64>) {
        self.connected.send_replace(channel);
    }

    pub(crate) async fn preparation_failed(
        &self,
        playback_id: PlaybackId,
        unavailable: bool,
    ) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::TrackFinished {
            playback_id,
            reason: if unavailable {
                Departure::SourceUnavailable
            } else {
                Departure::PreparationFailed
            },
            reply,
        })
        .await
    }

    /// Stops the actor after clearing its state.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has already stopped.
    pub async fn shutdown(&self) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Shutdown { reply })
            .await
    }

    pub(crate) fn playback_target(&self) -> (Option<PlaybackId>, Option<u64>) {
        *self.target.borrow()
    }

    /// Hold the watch read guard only for the synchronous mixer submission.
    /// The actor publishes its new target before acknowledging a stop or skip,
    /// so it cannot acknowledge one between this check and the submission.
    pub(crate) fn submit_if_current<T>(
        &self,
        playback: PlaybackId,
        channel: u64,
        submit: impl FnOnce() -> T,
    ) -> Option<T> {
        let target = self.target.borrow();
        (*target == (Some(playback), Some(channel))).then(submit)
    }

    pub(crate) async fn park_in(
        &self,
        channel_id: u64,
        attempt: PlaybackId,
    ) -> Result<PlayerTransition, PlayerError> {
        self.request(|reply| PlayerCommand::Park {
            expected: Some((channel_id, attempt)),
            reply,
        })
        .await?
    }

    pub(crate) async fn voice_moved(&self, from: u64, to: Option<u64>) -> Result<(), PlayerError> {
        self.connected.send_if_modified(|held| {
            if *held != Some(from) {
                return false;
            }
            *held = to;
            true
        });
        self.request(|reply| PlayerCommand::VoiceMoved { from, to, reply })
            .await
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> PlayerCommand,
    ) -> Result<T, PlayerError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(command(reply))
            .await
            .map_err(|_| PlayerError::Stopped)?;
        response.await.map_err(|_| PlayerError::ResponseDropped)
    }
}

/// Starts one serialized player state machine for a guild.
///
/// `shuffle_seed` is injected so tests can reproduce a shuffle. A production supervisor should
/// derive a fresh seed at process start and keep it private to the guild actor.
///
/// # Panics
///
/// Panics if either bound is zero. Configuration validation prevents those values in normal use.
#[must_use]
pub fn spawn_guild_player(
    guild_id: u64,
    max_tracks: usize,
    mailbox_capacity: usize,
    shuffle_seed: u64,
    idle_timeout: Duration,
    volume_percent: u16,
) -> (
    GuildPlayerHandle,
    mpsc::Receiver<PlayerTransition>,
    JoinHandle<()>,
) {
    assert!(max_tracks > 0, "max_tracks must be positive");
    assert!(mailbox_capacity > 0, "mailbox_capacity must be positive");
    assert!(!idle_timeout.is_zero(), "idle_timeout must be positive");
    let connected = watch::Sender::new(None);
    let (commands, receiver) = mpsc::channel(mailbox_capacity);
    let (transitions, transition_receiver) = mpsc::channel(mailbox_capacity);
    let (target, target_rx) = watch::channel((None, None));
    let (queue_session, session_rx) = watch::channel(Uuid::new_v4());
    let actor = GuildPlayer {
        target,
        queue_session,
        max_tracks,
        // Even an empty queue can have an outstanding search picker. A
        // replacement guild session must never accept the previous one's choice.
        playback_id: PlaybackId(uuid::Uuid::new_v4()),
        current: None,
        failed_predecessor: None,
        pending: VecDeque::new(),
        voice_channel_id: None,
        text_channel_id: None,
        hold: None,
        votes: BTreeSet::new(),
        history: VecDeque::new(),
        repeat: RepeatMode::Off,
        shuffle: false,
        fair: false,
        volume_percent,
        idle_deadline: None,
        scheduled_stop: None,
        idle_timeout,
        random: StdRng::seed_from_u64(shuffle_seed),
        receiver,
        transitions,
        connected: connected.clone(),
    };
    let task = tokio::spawn(actor.run());
    (
        GuildPlayerHandle {
            connected,
            guild_id,
            commands,
            target: target_rx,
            queue_session: session_rx,
        },
        transition_receiver,
        task,
    )
}

#[derive(Debug)]
pub(super) enum PlayerCommand {
    Enqueue {
        duplicates: Duplicates,
        placement: Placement,
        item: Box<QueueItem>,
        voice_channel_id: u64,
        reply: oneshot::Sender<Result<PlayerTransition, PlayerError>>,
    },
    Skip {
        reply: oneshot::Sender<SkipOutcome>,
    },
    RetainVoters {
        channel_id: u64,
        listeners: BTreeSet<u64>,
    },
    VoteSkip {
        user_id: u64,
        needed: usize,
        reply: oneshot::Sender<Result<SkipVerdict, PlayerError>>,
    },
    Move {
        channel: u64,
        from: usize,
        to: usize,
        reply: oneshot::Sender<Result<PlayerSnapshot, PlayerError>>,
    },
    RemoveRange {
        from: usize,
        to: usize,
        reply: oneshot::Sender<Result<RemovedTracks, PlayerError>>,
    },
    RemoveRequester {
        user_id: u64,
        reply: oneshot::Sender<RemovedTracks>,
    },
    ScheduleStop {
        channel: u64,
        origin: u64,
        when: Option<StopWhen>,
        reply: oneshot::Sender<Result<bool, PlayerError>>,
    },
    Stop {
        reply: oneshot::Sender<PlayerTransition>,
    },
    Clear {
        reply: oneshot::Sender<ClearOutcome>,
    },
    Remove {
        position: usize,
        reply: oneshot::Sender<Result<RemoveOutcome, PlayerError>>,
    },
    EnqueueAll {
        queue_session: Uuid,
        skip_duplicates: bool,
        items: Vec<QueueItem>,
        voice_channel_id: u64,
        reply: oneshot::Sender<Result<BulkEnqueue, PlayerError>>,
    },
    Hold {
        reason: Hold,
        reply: oneshot::Sender<Result<PlayerTransition, PlayerError>>,
    },
    Release {
        scope: Release,
        reply: oneshot::Sender<Result<PlayerTransition, PlayerError>>,
    },
    Park {
        expected: Option<(u64, PlaybackId)>,
        reply: oneshot::Sender<Result<PlayerTransition, PlayerError>>,
    },
    Join {
        voice_channel_id: u64,
        origin: Option<u64>,
        reply: oneshot::Sender<Result<PlayerTransition, PlayerError>>,
    },
    SetVolume {
        percent: u16,
        reply: oneshot::Sender<Result<PlayerTransition, PlayerError>>,
    },
    SetFair {
        enabled: bool,
        channel: u64,
        reply: oneshot::Sender<Result<(), PlayerError>>,
    },
    Shuffle {
        change: ShuffleChange,
        reply: oneshot::Sender<Result<PlayerTransition, PlayerError>>,
    },
    SetRepeat {
        repeat: RepeatMode,
        reply: oneshot::Sender<PlayerTransition>,
    },
    History {
        reply: oneshot::Sender<Vec<QueueItem>>,
    },
    Snapshot {
        reply: oneshot::Sender<PlayerSnapshot>,
    },
    TrackFinished {
        playback_id: PlaybackId,
        reason: Departure,
        reply: oneshot::Sender<PlayerTransition>,
    },
    VoiceMoved {
        from: u64,
        to: Option<u64>,
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<PlayerTransition>,
    },
}
