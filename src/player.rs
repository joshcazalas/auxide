mod fair;
mod handle;

use handle::PlayerCommand;
pub use handle::{GuildPlayerHandle, spawn_guild_player};

use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

use rand::{RngExt, rngs::StdRng, seq::SliceRandom};
use thiserror::Error;
use tokio::{
    sync::{mpsc, watch},
    time::{self, Instant},
};
use uuid::Uuid;

use crate::{config::MAX_VOLUME_PERCENT, source::TrackMetadata};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Duplicates {
    Allow,
    Warn,
    Confirm(PlaybackId, Option<u64>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Placement {
    /// A queue append can outlive a track change, but not a stop or departure.
    Back(Uuid),
    /// Capture the attempt even in an empty queue, and its connected or parked state.
    Next(PlaybackId, Option<u64>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueItem {
    pub queue_id: Uuid,
    pub track: TrackMetadata,
    pub requested_by: u64,
    pub response_channel_id: u64,
}

impl QueueItem {
    #[must_use]
    pub fn new(track: TrackMetadata, requested_by: u64, response_channel_id: u64) -> Self {
        Self {
            queue_id: Uuid::new_v4(),
            track,
            requested_by,
            response_channel_id,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlayerSnapshot {
    /// Identifies the exact playback attempt represented by this snapshot.
    pub playback_id: PlaybackId,
    pub current: Option<QueueItem>,
    pub pending: Vec<QueueItem>,
    pub voice_channel_id: Option<u64>,

    /// Where the most recent request came from.
    ///
    /// Carried on the snapshot rather than read off the current item because
    /// the events that most need somewhere to speak — a queue that ran out, a
    /// channel everyone left — are precisely the ones with no item left to ask.
    pub text_channel_id: Option<u64>,

    /// Why the session is not playing, if it is not.
    pub hold: Option<Hold>,
    pub repeat: RepeatMode,

    /// Pick the next track at random instead of in order.
    ///
    /// Distinct from the one-shot reorder, which rearranges what is waiting
    /// once and leaves anything queued afterwards to land in order behind it.
    pub shuffle: bool,
    pub fair: bool,

    /// Playback level as whole percent of the source's own.
    ///
    /// Percent rather than the configuration's float so that a transition stays
    /// exactly comparable, which is what every test in this module relies on.
    pub volume_percent: u16,
}

impl PlayerSnapshot {
    #[must_use]
    pub const fn paused(&self) -> bool {
        self.hold.is_some()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        usize::from(self.current.is_some()) + self.pending.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.current.is_none() && self.pending.is_empty()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum PlaybackDirective {
    #[default]
    None,
    Play(QueueItem),
    Replace(QueueItem),
    /// Stop what is playing but stay in the voice channel.
    ///
    /// Emptying the queue is not a reason to leave. Auxide holds the channel
    /// until the idle timer expires, so the next request joins an already
    /// connected bot instead of waiting through another handshake.
    Stop,
    /// Take a voice channel without playing anything through it yet.
    Join(u64),
    /// Hold the current track where it is.
    Pause,
    /// Continue a held track.
    Resume,
    /// Apply [`PlayerSnapshot::volume_percent`] to what is playing now.
    ///
    /// The level itself travels on the snapshot, as session state rather than
    /// as a property of one message, so a track starting later plays at it too.
    SetVolume,
    StopAndDisconnect,
    ScheduledStop,
    Disconnect,
    /// Leave after the idle timeout. Preserve the reason for a pause even
    /// though the session has been cleared. `None` means the queue was empty.
    IdleDisconnect(Option<Hold>),
    /// Let go of a queue `/leave` asked to be kept, now that the hold has run out.
    ///
    /// The same countdown as [`PlaybackDirective::IdleDisconnect`], reached from
    /// the other kind of idle session: this one gave up its voice channel when
    /// it was parked, so there is nothing left to leave. Kept apart because the
    /// two need different things said about them, and announcing a departure
    /// from a channel Auxide walked out of a quarter of an hour earlier
    /// describes something that did not happen.
    IdleExpired,
}

/// Identifies one bare join or track start, including repeats and rejoins.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlaybackId(Uuid);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlayerTransition {
    pub playback_id: PlaybackId,
    pub directive: PlaybackDirective,
    pub snapshot: PlayerSnapshot,
    /// Whether the command that caused this is already reporting the result.
    ///
    /// A track that starts the moment somebody asks for it gets named twice:
    /// once by the reply to the command that asked, and once by the
    /// announcement made as it starts. Both are the same card, in the same
    /// channel, seconds apart. The reply is the one that cannot go missing —
    /// it travels on the interaction's own token and needs no permission to
    /// post — so the announcement is the one that gives way.
    ///
    /// Only the player can tell the two apart. A track beginning because
    /// somebody just queued it and a track beginning because the queue moved on
    /// reach the worker as the same directive, so the difference is recorded
    /// here, where it is still visible.
    ///
    /// It belongs on the transition rather than on the queued track: it
    /// describes this one occasion of something starting, not the track, which
    /// may come round again under a repeat mode with nobody waiting to hear.
    pub start_is_answered: bool,
}

/// Why a session is not playing.
///
/// Telling these apart is what lets somebody coming back resume a session the
/// room emptying paused, without also undoing a pause somebody asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hold {
    /// Somebody asked for it, and only somebody can undo it.
    Requested,
    /// Everybody left, so it lifts when anybody comes back.
    Abandoned,
}

/// Which holds a release applies to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Release {
    /// Continue whatever the reason it stopped.
    Anything,
    /// Continue only what the room emptying paused.
    OnlyAbandoned,
}

/// What a queue does when a track ends.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RepeatMode {
    /// Move on, and stop when nothing is left.
    #[default]
    Off,
    /// Play the same track again.
    Single,
    /// Send each finished track to the back, so the queue cycles.
    All,
}

impl RepeatMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Single => "single",
            Self::All => "all",
        }
    }
}

/// Why a track is being moved off.
///
/// Repeat modes have to tell these apart: a track that ended may be owed
/// another play, and a track somebody skipped past may not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Departure {
    Finished,
    Skipped,
    Failed,
    PreparationFailed,
    SourceUnavailable,
}

/// What a shuffle request asks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShuffleChange {
    Enable,
    Disable,
    Toggle,
    /// Rearrange what is waiting, without changing how the next is chosen.
    Reorder,
}

/// How many played tracks a session remembers.
///
/// Ephemeral like the queue itself, and bounded for the same reason: a session
/// left running all week should not grow without limit.
pub const HISTORY_LENGTH: usize = 50;

/// Waiting tracks that were taken out together.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RemovedTracks {
    pub removed: Vec<QueueItem>,
    pub transition: PlayerTransition,
}

/// The result of a [`GuildPlayerHandle::enqueue_all`].
///
/// A bulk addition can be partly refused where a single one can only be
/// accepted or rejected, so the answer has to say how much of it landed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BulkEnqueue {
    pub accepted: usize,
    /// Matching videos encountered, including repeated entries in the batch.
    pub duplicates: usize,
    pub skipped_duplicates: usize,
    /// Total playing time of just the accepted prefix of this batch.
    pub duration: Duration,
    /// Items the queue had no room for.
    pub refused: usize,
    pub transition: PlayerTransition,
}

/// The result of a [`GuildPlayerHandle::clear`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClearOutcome {
    /// How many waiting tracks were dropped.
    pub removed: usize,
    pub transition: PlayerTransition,
}

/// The result of a [`GuildPlayerHandle::remove`], carrying what was taken out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoveOutcome {
    pub removed: QueueItem,
    pub transition: PlayerTransition,
}

/// What came of asking to skip the current track.
///
/// A shared queue needs somebody else to agree before one person can cut off
/// what everybody is listening to, so asking is not the same as it happening.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SkipVerdict {
    /// Enough people wanted it, or it was the asker's own track.
    Skipped(Box<SkipOutcome>),
    /// Counted, and waiting for others.
    Pending { have: usize, needed: usize },
}

/// The result of a [`GuildPlayerHandle::skip`], carrying what was interrupted.
///
/// The transition alone describes only what plays next, and announcing a skip
/// means naming the track that was cut short, which is gone from the snapshot by
/// the time the caller sees it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SkipOutcome {
    /// The track that was playing, or `None` when nothing was.
    pub skipped: Option<QueueItem>,
    pub transition: PlayerTransition,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StopWhen {
    AfterCurrent,
    At(Instant),
}

#[derive(Debug)]
struct GuildPlayer {
    /// Also keep the channel where listeners asked for the final notice.
    scheduled_stop: Option<(StopWhen, u64)>,
    target: watch::Sender<(Option<PlaybackId>, Option<u64>)>,
    queue_session: watch::Sender<Uuid>,
    max_tracks: usize,
    playback_id: PlaybackId,
    current: Option<QueueItem>,
    /// Retain one failed item while trying its successor. A second failed
    /// preparation is grounds to park the queue and offer a manual retry.
    failed_predecessor: Option<QueueItem>,
    pending: VecDeque<QueueItem>,
    voice_channel_id: Option<u64>,
    text_channel_id: Option<u64>,
    hold: Option<Hold>,
    /// Who has asked to cut the current track short.
    votes: BTreeSet<u64>,
    /// What has already played, oldest first.
    history: VecDeque<QueueItem>,
    repeat: RepeatMode,
    shuffle: bool,
    fair: bool,
    volume_percent: u16,
    idle_deadline: Option<Instant>,
    idle_timeout: Duration,
    random: StdRng,
    receiver: mpsc::Receiver<PlayerCommand>,
    transitions: mpsc::Sender<PlayerTransition>,
    /// A requested channel can be ahead of the actual voice connection.
    connected: watch::Sender<Option<u64>>,
}

impl GuildPlayer {
    async fn run(mut self) {
        loop {
            let scheduled = match self.scheduled_stop {
                Some((StopWhen::At(at), _)) => Some(at),
                _ => None,
            };
            let first = self.idle_deadline.into_iter().chain(scheduled).min();
            let command = if let Some(deadline) = first {
                tokio::select! {
                    biased;
                    () = time::sleep_until(deadline) => {
                        let transition = if scheduled == Some(deadline) {
                            self.finish_schedule()
                        } else {
                            self.expire_idle()
                        };
                        if !self.emit(transition).await {
                            break;
                        }
                        continue;
                    }
                    command = self.receiver.recv() => command,
                }
            } else {
                self.receiver.recv().await
            };

            let Some(command) = command else {
                break;
            };
            if !self.handle(command).await {
                break;
            }
        }
    }

    /// Applies one command, and reports whether the actor should keep running.
    async fn handle(&mut self, command: PlayerCommand) -> bool {
        match command {
            PlayerCommand::Enqueue {
                item,
                voice_channel_id,
                placement,
                duplicates,
                reply,
            } => {
                let result = self.enqueue(*item, voice_channel_id, placement, duplicates);
                if let Ok(transition) = &result {
                    self.emit(transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::Skip { reply } => {
                let outcome = self.skip();
                self.emit(outcome.transition.clone()).await;
                let _ = reply.send(outcome);
            }
            PlayerCommand::Stop { reply } => {
                let transition = self.stop();
                self.emit(transition.clone()).await;
                let _ = reply.send(transition);
            }
            PlayerCommand::EnqueueAll {
                items,
                skip_duplicates,
                voice_channel_id: channel,
                queue_session: session,
                reply,
            } => {
                let result = self.enqueue_all(items, channel, skip_duplicates, session);
                if let Ok(bulk) = &result {
                    self.emit(bulk.transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::ScheduleStop {
                channel,
                origin,
                when,
                reply,
            } => {
                let _ = reply.send(self.schedule_stop(channel, origin, when));
            }
            PlayerCommand::Clear { reply } => {
                let removed = self.pending.len();
                self.pending.clear();
                self.failed_predecessor = None;
                // No directive: what is playing is untouched, and the channel
                // is kept. Only the waiting list changed.
                let _ = reply.send(ClearOutcome {
                    removed,
                    transition: self.transition(PlaybackDirective::None),
                });
            }
            PlayerCommand::Remove { position, reply } => {
                let _ = reply.send(self.remove(position));
            }
            PlayerCommand::RetainVoters {
                channel_id,
                listeners,
            } => {
                if self.voice_channel_id == Some(channel_id) {
                    self.votes.retain(|user| listeners.contains(user));
                }
            }
            PlayerCommand::VoteSkip {
                user_id,
                needed,
                reply,
            } => {
                let result = self.vote_skip(user_id, needed);
                if let Ok(SkipVerdict::Skipped(outcome)) = &result {
                    self.emit(outcome.transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::Move {
                from,
                to,
                channel,
                reply,
            } => {
                let result = if self.voice_channel_id == Some(channel) {
                    self.move_track(from, to)
                } else {
                    Err(PlayerError::NotConnected)
                };
                let _ = reply.send(result);
            }
            PlayerCommand::RemoveRange { from, to, reply } => {
                let _ = reply.send(self.remove_range(from, to));
            }
            PlayerCommand::RemoveRequester { user_id, reply } => {
                let _ = reply.send(self.remove_requester(user_id));
            }
            other => return self.handle_playback(other).await,
        }
        true
    }

    /// Applies the commands about what is playing, rather than what is queued.
    async fn handle_playback(&mut self, command: PlayerCommand) -> bool {
        match command {
            PlayerCommand::Hold { reason, reply } => {
                let result = self.hold(reason);
                if let Ok(transition) = &result {
                    self.emit(transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::Release { scope, reply } => {
                let result = self.release(scope);
                if let Ok(transition) = &result {
                    self.emit(transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::Park { expected, reply } => {
                let result = if expected.is_some_and(|(channel, attempt)| {
                    self.voice_channel_id != Some(channel) || self.playback_id != attempt
                }) {
                    Err(PlayerError::NotConnected)
                } else {
                    self.park()
                };
                if let Ok(transition) = &result {
                    self.emit(transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::Join {
                voice_channel_id,
                origin,
                reply,
            } => {
                let result = self.join(voice_channel_id, origin);
                if let Ok(transition) = &result {
                    self.emit(transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::SetVolume { percent, reply } => {
                let result = self.set_volume(percent);
                if let Ok(transition) = &result {
                    self.emit(transition.clone()).await;
                }
                let _ = reply.send(result);
            }
            PlayerCommand::SetFair {
                enabled,
                channel,
                reply,
            } => {
                let _ = reply.send(self.set_fair(enabled, channel));
            }
            PlayerCommand::Shuffle { change, reply } => {
                let _ = reply.send(self.change_shuffle(change));
            }
            PlayerCommand::SetRepeat { repeat, reply } => {
                let _ = reply.send(self.set_repeat(repeat));
            }
            PlayerCommand::History { reply } => {
                let _ = reply.send(self.history.iter().rev().cloned().collect());
            }
            PlayerCommand::Snapshot { reply } => {
                let _ = reply.send(self.snapshot());
            }
            PlayerCommand::TrackFinished {
                playback_id,
                reason,
                reply,
            } => {
                let transition = self.track_finished(playback_id, reason);
                self.emit(transition.clone()).await;
                let _ = reply.send(transition);
            }
            PlayerCommand::VoiceMoved { from, to, reply } => {
                if self.voice_channel_id == Some(from) {
                    if let Some(channel) = to {
                        self.take_channel(channel);
                        self.publish_target();
                    } else if let Ok(transition) = self.park() {
                        self.emit(transition).await;
                    }
                }
                let _ = reply.send(());
            }
            PlayerCommand::Shutdown { reply } => {
                let transition = self.stop();
                self.emit(transition.clone()).await;
                let _ = reply.send(transition);
                return false;
            }
            forwarded => unreachable!("{forwarded:?} is handled before this point"),
        }
        true
    }

    fn publish_target(&self) {
        let current = (
            self.current.as_ref().map(|_| self.playback_id),
            self.voice_channel_id,
        );
        self.target.send_if_modified(|previous| {
            if *previous == current {
                return false;
            }
            *previous = current;
            true
        });
    }

    async fn emit(&self, transition: PlayerTransition) -> bool {
        // A new request can reach the actor before the worker finishes
        // leaving. Never carry that old connection into the new queue.
        if transition.snapshot.voice_channel_id.is_none() {
            self.connected.send_replace(None);
        }
        self.publish_target();
        if transition.directive == PlaybackDirective::None {
            return true;
        }
        self.transitions.send(transition).await.is_ok()
    }

    fn enqueue(
        &mut self,
        item: QueueItem,
        voice_channel_id: u64,
        placement: Placement,
        duplicates: Duplicates,
    ) -> Result<PlayerTransition, PlayerError> {
        if let Placement::Back(session) = placement
            && session != *self.queue_session.borrow()
        {
            return Err(PlayerError::SessionChanged);
        }
        if self.len() >= self.max_tracks {
            return Err(PlayerError::QueueFull {
                max_tracks: self.max_tracks,
            });
        }
        self.check_voice_channel(voice_channel_id)?;
        if let Placement::Next(expected, channel) = placement {
            self.require_manual_order()?;
            if self.playback_id != expected || self.voice_channel_id != channel {
                return Err(PlayerError::TrackChanged);
            }
            if self.after_current() {
                return Err(PlayerError::StoppingAfterCurrent);
            }
            if self.current.is_some() && (self.shuffle || self.repeat == RepeatMode::Single) {
                return Err(PlayerError::OrderConflict);
            }
        }
        match duplicates {
            Duplicates::Warn => {
                if let Some((index, other)) = self
                    .current
                    .iter()
                    .chain(&self.pending)
                    .enumerate()
                    .find(|(_, queued)| queued.track.source_id == item.track.source_id)
                {
                    return Err(PlayerError::Duplicate {
                        position: index,
                        requester: other.requested_by,
                        playback: self.playback_id,
                        channel: self.voice_channel_id,
                    });
                }
            }
            Duplicates::Confirm(id, channel)
                if self.current.is_none()
                    || id != self.playback_id
                    || channel != self.voice_channel_id =>
            {
                return Err(PlayerError::TrackChanged);
            }
            _ => {}
        }
        self.text_channel_id = Some(item.response_channel_id);
        if self.current.is_none() {
            self.idle_deadline = None;
            self.take_channel(voice_channel_id);
            self.playback_id = PlaybackId(Uuid::new_v4());
            self.current = Some(item.clone());
            return Ok(self.answered(PlaybackDirective::Play(item)));
        }

        match placement {
            Placement::Next(..) => self.pending.push_front(item),
            Placement::Back(_) => self.pending.push_back(item),
        }
        self.rotate_requesters();
        // A parked queue resumes its original track before any new requests.
        if self.voice_channel_id.is_none()
            && let Some(current) = self.current.clone()
        {
            return Ok(self.resume_held(voice_channel_id, current));
        }
        Ok(self.transition(PlaybackDirective::None))
    }

    fn enqueue_all(
        &mut self,
        items: Vec<QueueItem>,
        voice_channel_id: u64,
        skip_duplicates: bool,
        queue_session: Uuid,
    ) -> Result<BulkEnqueue, PlayerError> {
        if queue_session != *self.queue_session.borrow() {
            return Err(PlayerError::SessionChanged);
        }
        let offered = items.len();
        let room = self.max_tracks.saturating_sub(self.len());
        if room == 0 {
            return Err(PlayerError::QueueFull {
                max_tracks: self.max_tracks,
            });
        }
        self.check_voice_channel(voice_channel_id)?;

        let mut seen: BTreeSet<_> = self
            .current
            .iter()
            .chain(&self.pending)
            .map(|item| item.track.source_id.clone())
            .collect();
        let mut duplicates = 0;
        let mut items = items;
        items.retain(|item| {
            let duplicate = !seen.insert(item.track.source_id.clone());
            duplicates += usize::from(duplicate);
            !duplicate || !skip_duplicates
        });
        let skipped_duplicates = offered - items.len();
        // In fair mode a single large request should not claim the last
        // available place. A single song can always use it.
        let reserve = self.fair && self.max_tracks > 1 && items.len() > 1;
        items.truncate(room - usize::from(reserve));
        let accepted = items.len();
        let duration = items.iter().fold(Duration::ZERO, |total, item| {
            total.saturating_add(item.track.duration)
        });
        let mut items = items.into_iter();
        let directive = if let Some(first) = items.next() {
            let directive = self
                .enqueue(
                    first,
                    voice_channel_id,
                    Placement::Back(queue_session),
                    Duplicates::Allow,
                )?
                .directive;
            if let Some(last) = items.as_slice().last() {
                self.text_channel_id = Some(last.response_channel_id);
            }
            self.pending.extend(items);
            self.rotate_requesters();
            directive
        } else {
            PlaybackDirective::None
        };
        Ok(BulkEnqueue {
            accepted,
            duration,
            duplicates,
            skipped_duplicates,
            refused: offered - accepted - skipped_duplicates,
            transition: self.transition(directive),
        })
    }

    // A refill or bare join during the idle window can move us before
    // Discord reports the move. Only the original room owns its timer.
    fn take_channel(&mut self, channel: u64) {
        if self.voice_channel_id != Some(channel) {
            self.votes.clear();
            self.scheduled_stop = None;
        }
        self.voice_channel_id = Some(channel);
    }

    fn check_voice_channel(&self, voice_channel_id: u64) -> Result<(), PlayerError> {
        if self.current.is_some()
            && self
                .voice_channel_id
                .is_some_and(|current| current != voice_channel_id)
        {
            return Err(PlayerError::VoiceChannelConflict {
                channel_id: self.voice_channel_id.expect("checked above"),
            });
        }
        Ok(())
    }

    fn skip(&mut self) -> SkipOutcome {
        let Some(skipped) = self.current.take() else {
            // Nothing was playing, so there is nothing to skip and no reason to
            // give up the channel. Any idle countdown already under way keeps
            // running, because a command that changed nothing should not
            // shorten or extend the hold.
            return SkipOutcome {
                skipped: None,
                transition: self.transition(PlaybackDirective::None),
            };
        };
        if self.after_current() {
            self.remember(skipped.clone());
            return SkipOutcome {
                skipped: Some(skipped),
                transition: self.finish_schedule(),
            };
        }
        let directive = match self.advance(Some(skipped.clone()), Departure::Skipped) {
            Some(next) => PlaybackDirective::Replace(next),
            None if self.voice_channel_id.is_some() => PlaybackDirective::Stop,
            // A join may still finish after this skip. Release it rather
            // than leaving an untracked idle connection behind.
            None => PlaybackDirective::Disconnect,
        };
        SkipOutcome {
            skipped: Some(skipped),
            transition: self.transition(directive),
        }
    }

    fn schedule_stop(
        &mut self,
        channel: u64,
        origin: u64,
        when: Option<StopWhen>,
    ) -> Result<bool, PlayerError> {
        if self.voice_channel_id != Some(channel) {
            return Err(PlayerError::NotConnected);
        }
        if let Some(when) = when {
            if self.current.is_none() {
                return Err(PlayerError::NothingPlaying);
            }
            return Ok(self.scheduled_stop.replace((when, origin)).is_some());
        }
        self.scheduled_stop
            .take()
            .ok_or(PlayerError::NoScheduledStop)?;
        Ok(true)
    }

    fn after_current(&self) -> bool {
        matches!(self.scheduled_stop, Some((StopWhen::AfterCurrent, _)))
    }

    fn finish_schedule(&mut self) -> PlayerTransition {
        let (_, origin) = self
            .scheduled_stop
            .expect("only called for a scheduled stop");
        self.clear_with_notice(PlaybackDirective::ScheduledStop, Some(origin))
    }

    fn expire_idle(&mut self) -> PlayerTransition {
        let directive = if self.voice_channel_id.is_some() {
            PlaybackDirective::IdleDisconnect(self.hold)
        } else if !self.is_empty() {
            PlaybackDirective::IdleExpired
        } else {
            PlaybackDirective::None
        };
        self.clear_with_notice(directive, self.text_channel_id)
    }

    fn clear_with_notice(
        &mut self,
        directive: PlaybackDirective,
        origin: Option<u64>,
    ) -> PlayerTransition {
        self.queue_session.send_replace(Uuid::new_v4());
        self.clear();
        let mut transition = self.transition(directive);
        transition.snapshot.text_channel_id = origin;
        transition
    }

    fn stop(&mut self) -> PlayerTransition {
        let had_tracks = !self.is_empty();
        self.queue_session.send_replace(Uuid::new_v4());
        self.clear();
        let directive = if had_tracks {
            PlaybackDirective::StopAndDisconnect
        } else {
            PlaybackDirective::Disconnect
        };
        self.transition(directive)
    }

    /// Drops the queue and everything that was true of it.
    ///
    /// Two things deliberately survive, and both are about the room rather than
    /// about the queue. Volume is what the room is comfortable with. History is
    /// what the room has heard, which is the whole reason anybody looks it up —
    /// `/stop` and a quarter of an hour of nobody queueing anything are exactly
    /// the moments somebody wants the track from earlier back, and a record
    /// wiped by the thing that ended the session would never be there for it.
    /// It is bounded at [`HISTORY_LENGTH`] and lives only in memory, so keeping
    /// it costs nothing that grows.
    ///
    /// Repeat and shuffle are about a particular queue, and that queue is what
    /// this throws away.
    fn clear(&mut self) {
        self.scheduled_stop = None;
        self.playback_id = PlaybackId(Uuid::new_v4());
        self.current = None;
        self.failed_predecessor = None;
        self.pending.clear();
        self.voice_channel_id = None;
        self.text_channel_id = None;
        self.idle_deadline = None;
        self.hold = None;
        self.votes.clear();
        self.repeat = RepeatMode::Off;
        self.shuffle = false;
        self.fair = false;
    }

    fn waiting_index(&self, position: usize) -> Result<usize, PlayerError> {
        position
            .checked_sub(1)
            .filter(|index| *index < self.pending.len())
            .ok_or(PlayerError::NoSuchPosition {
                position,
                waiting: self.pending.len(),
            })
    }

    fn move_track(&mut self, from: usize, to: usize) -> Result<PlayerSnapshot, PlayerError> {
        self.require_manual_order()?;
        // Validate both endpoints against the same queue before changing either.
        let from = self.waiting_index(from)?;
        let to = self.waiting_index(to)?;
        if from == to {
            return Err(PlayerError::SamePosition);
        }
        let item = self
            .pending
            .remove(from)
            .expect("validated waiting position");
        self.pending.insert(to, item);
        Ok(self.snapshot())
    }

    fn remove(&mut self, position: usize) -> Result<RemoveOutcome, PlayerError> {
        let index = self.waiting_index(position)?;
        let removed = self
            .pending
            .remove(index)
            .expect("the index was just bounds-checked");
        self.rotate_requesters();
        Ok(RemoveOutcome {
            removed,
            transition: self.transition(PlaybackDirective::None),
        })
    }

    /// Counts one vote, and skips once enough people have asked.
    ///
    /// Somebody may always skip what they queued themselves. That is what keeps
    /// a vote from being a way to trap the room with your own choice, and it
    /// means the rule only ever gets in the way of cutting off somebody else.
    fn vote_skip(&mut self, user_id: u64, needed: usize) -> Result<SkipVerdict, PlayerError> {
        let current = self.current.as_ref().ok_or(PlayerError::NothingPlaying)?;
        if current.requested_by == user_id {
            return Ok(SkipVerdict::Skipped(Box::new(self.skip())));
        }
        self.votes.insert(user_id);
        let have = self.votes.len();
        if have >= needed {
            return Ok(SkipVerdict::Skipped(Box::new(self.skip())));
        }
        Ok(SkipVerdict::Pending { have, needed })
    }

    fn remove_range(&mut self, from: usize, to: usize) -> Result<RemovedTracks, PlayerError> {
        let first = from
            .checked_sub(1)
            .filter(|first| *first < self.pending.len());
        let Some(first) = first else {
            return Err(PlayerError::NoSuchPosition {
                position: from,
                waiting: self.pending.len(),
            });
        };
        // A run reaching past the end takes what is there rather than failing.
        // Asking to clear "everything from ten onwards" should not depend on
        // knowing how long the queue is.
        let last = to.max(from).min(self.pending.len());
        let removed = self.pending.drain(first..last).collect();
        self.rotate_requesters();
        Ok(RemovedTracks {
            removed,
            transition: self.transition(PlaybackDirective::None),
        })
    }

    /// Drops every waiting track one person queued, leaving everyone else's.
    ///
    /// The current track is deliberately untouched: cutting off what the room
    /// is listening to is what the vote is for.
    fn remove_requester(&mut self, user_id: u64) -> RemovedTracks {
        let mut removed = Vec::new();
        let mut kept = VecDeque::with_capacity(self.pending.len());
        for item in std::mem::take(&mut self.pending) {
            if item.requested_by == user_id {
                removed.push(item);
            } else {
                kept.push_back(item);
            }
        }
        self.pending = kept;
        self.rotate_requesters();
        RemovedTracks {
            removed,
            transition: self.transition(PlaybackDirective::None),
        }
    }

    fn hold(&mut self, reason: Hold) -> Result<PlayerTransition, PlayerError> {
        if self.current.is_none() {
            return Err(PlayerError::NothingPlaying);
        }
        if self.hold.is_some() {
            return Err(PlayerError::AlreadyPaused);
        }
        self.hold = Some(reason);
        // A held session is playing nothing to a channel people may have left,
        // which is the position an exhausted queue is in. Counting it down is
        // what keeps a forgotten pause, or a room nobody came back to, from
        // holding the channel all night; the hold is long enough that anything
        // somebody returns from survives it.
        self.idle_deadline = Some(Instant::now() + self.idle_timeout);
        Ok(self.transition(PlaybackDirective::Pause))
    }

    fn release(&mut self, scope: Release) -> Result<PlayerTransition, PlayerError> {
        match (self.hold, scope) {
            (Some(_), Release::Anything) | (Some(Hold::Abandoned), Release::OnlyAbandoned) => {}
            // Walking back into a room where nobody had left, or where somebody
            // deliberately paused, is not a failure — it just changes nothing.
            (Some(Hold::Requested) | None, Release::OnlyAbandoned) => {
                return Ok(self.transition(PlaybackDirective::None));
            }
            (None, Release::Anything) => return Err(PlayerError::NotPaused),
        }
        self.hold = None;
        self.idle_deadline = None;
        Ok(self.transition(PlaybackDirective::Resume))
    }

    /// Gives up the channel and keeps everything queued for it.
    fn park(&mut self) -> Result<PlayerTransition, PlayerError> {
        if self.voice_channel_id.take().is_none() {
            return Err(PlayerError::NotConnected);
        }
        self.queue_session.send_replace(Uuid::new_v4());
        self.failed_predecessor = None;
        self.scheduled_stop = None;
        // Held rather than merely stopped, so coming back knows to start the
        // current track again rather than treating it as already playing.
        if self.current.is_some() {
            self.hold = Some(Hold::Requested);
        }
        self.idle_deadline = Some(Instant::now() + self.idle_timeout);
        Ok(self.transition(PlaybackDirective::Disconnect))
    }

    /// Takes a channel, and starts a parked queue playing again.
    fn join(
        &mut self,
        voice_channel_id: u64,
        origin: Option<u64>,
    ) -> Result<PlayerTransition, PlayerError> {
        self.check_voice_channel(voice_channel_id)?;
        // Refused rather than repeated, and the mirror of what parking an
        // already-parked session does. Coming back restarts the current track
        // from the beginning, which is right when the connection it was playing
        // through is gone and wrong when it is still playing: `/join` typed by
        // somebody who is already listening would otherwise cut the song off
        // and start it over for the whole room.
        if self.voice_channel_id == Some(voice_channel_id) {
            return Err(PlayerError::AlreadyConnected);
        }
        self.text_channel_id = origin.or(self.text_channel_id);
        let Some(current) = self.current.clone() else {
            // Nothing to play, so this is somebody asking Auxide to be present.
            // It waits exactly as long as an exhausted queue would.
            self.take_channel(voice_channel_id);
            self.idle_deadline = Some(Instant::now() + self.idle_timeout);
            // Bare joins also need an identity. A late error must not park
            // a subsequent attempt to join the same room.
            self.playback_id = PlaybackId(Uuid::new_v4());
            return Ok(self.transition(PlaybackDirective::Join(voice_channel_id)));
        };
        Ok(self.resume_held(voice_channel_id, current))
    }

    /// Takes a channel and starts the track a parked session kept, from the top.
    ///
    /// The connection that track was playing through is gone, so there is no
    /// position left to resume to and it begins again rather than continuing.
    /// That makes it a different performance from the one the room was voting
    /// on, so the votes cast against the last one do not carry into it — this
    /// is the one way what is playing changes without going through `advance`
    /// or `clear`, which is why it has to say so itself.
    fn resume_held(&mut self, voice_channel_id: u64, current: QueueItem) -> PlayerTransition {
        self.playback_id = PlaybackId(Uuid::new_v4());
        self.take_channel(voice_channel_id);
        self.hold = None;
        self.idle_deadline = None;
        self.votes.clear();
        // Both ways back into a parked session — `/join`, and `/play` queueing
        // into one — reply by naming the track they are starting again, so the
        // announcement would be the second time the room was told.
        self.answered(PlaybackDirective::Play(current))
    }

    fn set_volume(&mut self, percent: u16) -> Result<PlayerTransition, PlayerError> {
        if percent == 0 || percent > MAX_VOLUME_PERCENT {
            return Err(PlayerError::VolumeOutOfRange {
                max_percent: MAX_VOLUME_PERCENT,
            });
        }
        self.volume_percent = percent;
        Ok(self.transition(PlaybackDirective::SetVolume))
    }

    fn track_finished(&mut self, playback_id: PlaybackId, reason: Departure) -> PlayerTransition {
        if self.voice_channel_id.is_none()
            || self.current.is_none()
            || self.playback_id != playback_id
        {
            return self.transition(PlaybackDirective::None);
        }
        if self.after_current() {
            if reason == Departure::Finished
                && let Some(item) = self.current.take()
            {
                self.remember(item);
            }
            return self.finish_schedule();
        }
        if reason == Departure::SourceUnavailable
            || (reason == Departure::PreparationFailed && self.failed_predecessor.is_some())
        {
            // A concurrent enqueue may already have filled the freed slot.
            // Never evict an accepted request or exceed the configured bound.
            if self.len() < self.max_tracks
                && let Some(previous) = self.failed_predecessor.take()
                && let Some(next) = self.current.replace(previous)
            {
                self.pending.push_front(next);
                self.rotate_requesters();
            }
            return self.park().expect("the channel was checked above");
        }
        // Unlike a requested pause, abandonment is a property of the
        // room. Automatic advancement must respect its original deadline.
        let abandoned = self
            .idle_deadline
            .filter(|_| self.hold == Some(Hold::Abandoned));
        let finished = self.current.take();
        let directive = self
            .advance(finished, reason)
            .map_or(PlaybackDirective::Stop, PlaybackDirective::Play);
        if let Some(deadline) = abandoned
            && self.current.is_some()
        {
            self.hold = Some(Hold::Abandoned);
            self.idle_deadline = Some(deadline);
        }
        self.transition(directive)
    }

    /// Takes the next queued item, or starts the idle countdown when none is left.
    ///
    /// Running out of tracks is not a reason to leave: the channel is held for
    /// the whole idle timeout, and each track that begins playing cancels the
    /// countdown, so a queue kept fed never reaches it. A repeating queue never
    /// runs out at all, so it never reaches the countdown either.
    ///
    /// `left` is the track being moved off, which a repeat mode may put back.
    fn advance(&mut self, left: Option<QueueItem>, reason: Departure) -> Option<QueueItem> {
        self.playback_id = PlaybackId(Uuid::new_v4());
        // A hold, and the votes to cut a track short, both belong to the track
        // they were placed on rather than to the session.
        self.hold = None;
        self.votes.clear();
        self.failed_predecessor = None;
        if reason == Departure::PreparationFailed && !self.pending.is_empty() {
            self.failed_predecessor.clone_from(&left);
        }
        if matches!(reason, Departure::Finished | Departure::Skipped)
            && let Some(left) = &left
        {
            self.remember(left.clone());
        }
        if let Some(left) = left {
            match (self.repeat, reason) {
                // Asking to move on has to move on. Replaying the same track
                // would make the skip do nothing, which is a worse answer than
                // ignoring the mode for one command.
                (RepeatMode::Single, Departure::Finished) => {
                    self.current = Some(left);
                    self.idle_deadline = None;
                    return self.current.clone();
                }
                // Repeating everything means the rotation survives a skip too,
                // so a skipped track comes round again rather than being lost.
                (RepeatMode::All, Departure::Finished | Departure::Skipped) => {
                    self.pending.push_back(left);
                }
                _ => {}
            }
        }

        self.current = if self.shuffle {
            self.take_random()
        } else {
            self.pending.pop_front()
        };
        self.rotate_requesters();
        if self.current.is_none()
            && matches!(reason, Departure::Skipped | Departure::PreparationFailed)
        {
            // The first track may never have reached voice. A failed refill
            // in another room can also leave the original connection intact.
            let held = *self.connected.borrow();
            if let Some(channel) = held
                && (reason == Departure::PreparationFailed
                    || Some(channel) == self.voice_channel_id)
            {
                self.take_channel(channel);
            } else {
                self.clear();
                return None;
            }
        }
        self.idle_deadline = if self.current.is_some() {
            None
        } else {
            Some(Instant::now() + self.idle_timeout)
        };
        self.current.clone()
    }

    /// Files a track under what has already played.
    ///
    /// A repeated track is not filed twice in a row: under `single` it would
    /// otherwise fill the whole history with one title.
    fn remember(&mut self, item: QueueItem) {
        if self.history.back().map(|last| last.queue_id) == Some(item.queue_id) {
            return;
        }
        if self.history.len() == HISTORY_LENGTH {
            self.history.pop_front();
        }
        self.history.push_back(item);
    }

    fn take_random(&mut self) -> Option<QueueItem> {
        if self.pending.is_empty() {
            return None;
        }
        let index = self.random.random_range(0..self.pending.len());
        self.pending.remove(index)
    }

    fn set_repeat(&mut self, repeat: RepeatMode) -> PlayerTransition {
        self.repeat = repeat;
        self.transition(PlaybackDirective::None)
    }

    /// Applies a shuffle request, and reports whether the mode ended up on.
    fn change_shuffle(&mut self, change: ShuffleChange) -> Result<PlayerTransition, PlayerError> {
        if change != ShuffleChange::Disable {
            self.require_manual_order()?;
        }
        match change {
            ShuffleChange::Enable => self.shuffle = true,
            ShuffleChange::Disable => self.shuffle = false,
            ShuffleChange::Toggle => self.shuffle = !self.shuffle,
            // The one-shot reorder, which rearranges what is already waiting
            // and leaves how the next track gets chosen alone.
            ShuffleChange::Reorder => self.pending.make_contiguous().shuffle(&mut self.random),
        }
        Ok(self.transition(PlaybackDirective::None))
    }

    fn transition(&self, directive: PlaybackDirective) -> PlayerTransition {
        PlayerTransition {
            directive,
            snapshot: self.snapshot(),
            playback_id: self.playback_id,
            start_is_answered: false,
        }
    }

    /// A transition whose command is already telling the room what happened.
    ///
    /// Used by the two commands that start a track and then name it in their
    /// own reply: queueing into a session with nothing playing, and coming back
    /// to a parked one. Everything else reaches a listener only if the
    /// announcement makes it.
    fn answered(&self, directive: PlaybackDirective) -> PlayerTransition {
        PlayerTransition {
            start_is_answered: true,
            ..self.transition(directive)
        }
    }

    fn snapshot(&self) -> PlayerSnapshot {
        PlayerSnapshot {
            playback_id: self.playback_id,
            current: self.current.clone(),
            pending: self.pending.iter().cloned().collect(),
            voice_channel_id: self.voice_channel_id,
            text_channel_id: self.text_channel_id,
            hold: self.hold,
            repeat: self.repeat,
            shuffle: self.shuffle,
            fair: self.fair,
            volume_percent: self.volume_percent,
        }
    }

    fn len(&self) -> usize {
        usize::from(self.current.is_some()) + self.pending.len()
    }

    fn is_empty(&self) -> bool {
        self.current.is_none() && self.pending.is_empty()
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum PlayerError {
    #[error("guild queue has reached its {max_tracks}-track limit")]
    QueueFull { max_tracks: usize },
    #[error("guild player has stopped")]
    Stopped,
    #[error("guild player dropped a command response")]
    ResponseDropped,
    #[error("guild player is already active in voice channel {channel_id}")]
    VoiceChannelConflict { channel_id: u64 },
    #[error("nothing is playing")]
    NothingPlaying,
    #[error("playback is already paused")]
    AlreadyPaused,
    #[error("playback is not paused")]
    NotPaused,
    #[error("Auxide is not in a voice channel")]
    NotConnected,
    #[error("there is no scheduled stop to cancel")]
    NoScheduledStop,
    #[error("a stop is scheduled after this track. Cancel it before using /play-next")]
    StoppingAfterCurrent,
    #[error("Auxide is already in that voice channel")]
    AlreadyConnected,
    #[error("volume must be between 1 and {max_percent}")]
    VolumeOutOfRange { max_percent: u16 },
    #[error("there is no track waiting at position {position}; {waiting} are queued")]
    NoSuchPosition { position: usize, waiting: usize },
    #[error("the track is already at that position")]
    SamePosition,
    #[error("this track is already in the queue")]
    Duplicate {
        position: usize,
        requester: u64,
        playback: PlaybackId,
        channel: Option<u64>,
    },
    #[error("the track changed while you were choosing. Please try again")]
    TrackChanged,
    #[error("the listening session ended before this request finished. Please try again")]
    SessionChanged,
    #[error("turn off shuffle and repeat-single before using /play-next")]
    OrderConflict,
    #[error("turn off fair queueing with /fairqueue mode:off before changing the order")]
    FairOrder,
    #[error("turn off shuffle before enabling fair queueing")]
    ShuffleActive,
}

#[cfg(test)]
mod tests;
