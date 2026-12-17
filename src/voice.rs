//! The seam between deciding what to play and actually playing it.
//!
//! [`crate::source::SourceResolver`] already lets a test hand the player a fake
//! `YouTube`. This is the matching boundary on the other side: without it, the
//! only way to exercise the playback worker is to connect to Discord, so the
//! step between a queue deciding something and a voice channel hearing it was
//! the one part of Auxide with no tests at all.
//!
//! One implementation per guild session rather than one shared across servers,
//! because a worker is per guild too — it removes the guild id from every
//! method and gives the implementation somewhere to keep the track it started.

use std::{any::Any, fmt::Write as _, sync::Arc};

use async_trait::async_trait;
use serenity::model::id::{ChannelId, GuildId};
use songbird::{
    Call, CoreEvent, Event, EventContext, EventHandler as VoiceEventHandler, Songbird, TrackEvent,
    events::context_data::{DisconnectKind, DisconnectReason},
    input::Input,
    tracks::{PlayMode, TrackHandle},
};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::{
    audio::{AudioPipeline, StreamHealth},
    player::{GuildPlayerHandle, PlaybackId},
    source::TrackMetadata,
};

/// Reports outcomes for a particular playback attempt. A driver can give up
/// without ever producing a track end.
#[async_trait]
pub trait TrackEnded: Send + Sync + 'static {
    async fn ended(&self, result: Result<(), String>);
    async fn disconnected(&self, channel_id: u64);
}

/// Everything the playback worker does to a voice channel.
///
/// Preparing is separate from playing because preparing reaches the network and
/// takes seconds, and a skip arriving during it has to be able to supersede the
/// track being prepared. Keeping them apart is what lets the worker race the
/// two against each other.
#[async_trait]
pub trait VoiceGateway: Send + Sync + 'static {
    /// Resolves a track into something playable, without playing it.
    async fn prepare(&self, track: &TrackMetadata) -> Result<Prepared, VoiceError>;

    /// Takes a voice channel without playing anything through it.
    async fn join(&self, channel_id: u64) -> Result<(), VoiceError>;

    /// Join, then submit only if the player still wants this attempt.
    async fn play(
        &self,
        player: &GuildPlayerHandle,
        channel_id: u64,
        playback_id: PlaybackId,
        prepared: Prepared,
        volume: f32,
        ended: Arc<dyn TrackEnded>,
    ) -> Result<(), VoiceError>;

    /// Read the position only if the mixer is playing the requested attempt.
    async fn position(&self, playback_id: PlaybackId) -> Option<std::time::Duration>;

    async fn pause(&self);
    async fn resume(&self);
    async fn set_volume(&self, volume: f32);

    /// Stops what is playing and keeps the channel.
    async fn stop(&self);

    /// Stops what is playing and gives up the channel.
    async fn leave(&self);
}

/// A source made ready to play, opaque to everything but the gateway that made it.
///
/// Boxed rather than an associated type so the trait stays object-safe, which
/// is what lets the whole runtime be handed a different gateway without every
/// type between here and `run` becoming generic. The worker only ever passes
/// this straight back to the gateway it came from.
pub struct Prepared(Box<dyn Any + Send>);

impl Prepared {
    #[must_use]
    pub fn new<T: Send + 'static>(value: T) -> Self {
        Self(Box::new(value))
    }

    /// Recovers what [`Prepared::new`] was given.
    ///
    /// # Panics
    ///
    /// Panics if a gateway is handed something another gateway prepared, which
    /// the worker's structure makes impossible: it passes back exactly what the
    /// same gateway just returned.
    #[must_use]
    pub fn take<T: Send + 'static>(self) -> T {
        *self
            .0
            .downcast()
            .expect("a gateway only ever receives what it prepared")
    }
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Prepared").finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum VoiceError {
    /// The resolver itself cannot run for any track.
    #[error("{0}")]
    SourceUnavailable(String),
    /// A preparation failure that could be specific to this track.
    #[error("{0}")]
    Prepare(String),
    #[error("failed to join voice: {0}")]
    Join(String),
    #[error("failed to start playback: {0}")]
    Play(String),
}

/// Everything an error has to say, not only its outermost sentence.
///
/// Songbird renders every driver failure as the same sentence — `establishing
/// connection failed` — and keeps what distinguishes them, a close code from
/// Discord or a refused socket or a crypto mode the server would not offer,
/// behind [`Error::source`]. Logging the error on its own therefore records
/// only that something went wrong, which is the one thing the journal already
/// knew, and leaves an operator unable to tell a revoked permission apart from
/// a blocked port. The other ways a join can fail each say what they were, so
/// this is a no-op for them.
///
/// [`Error::source`]: std::error::Error::source
fn full_cause(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        // Writing into a String cannot fail, so there is nothing to report.
        let _ = write!(message, ": {next}");
        cause = next.source();
    }
    message
}

/// Makes a gateway for a guild, the first time that guild needs one.
///
/// A session's gateway cannot be built before the session exists, so the
/// runtime is given something that builds them rather than one to share. It is
/// also the seam a test replaces to run the whole bot without touching voice.
pub trait VoiceGatewayFactory: Send + Sync + 'static {
    fn create(&self, guild_id: u64) -> Arc<dyn VoiceGateway>;
}

/// Builds Songbird-backed gateways, one per guild.
pub struct SongbirdVoice {
    songbird: Arc<Songbird>,
    pipeline: AudioPipeline,
}

impl SongbirdVoice {
    #[must_use]
    pub const fn new(songbird: Arc<Songbird>, pipeline: AudioPipeline) -> Self {
        Self { songbird, pipeline }
    }
}

impl VoiceGatewayFactory for SongbirdVoice {
    fn create(&self, guild_id: u64) -> Arc<dyn VoiceGateway> {
        Arc::new(SongbirdGateway::new(
            Arc::clone(&self.songbird),
            self.pipeline.clone(),
            guild_id,
        ))
    }
}

/// The real thing: Songbird, driving one guild's voice connection.
pub struct SongbirdGateway {
    songbird: Arc<Songbird>,
    pipeline: AudioPipeline,
    guild_id: u64,
    /// The track currently playing, if any.
    ///
    /// Held here rather than by the worker so that pausing and setting a level
    /// are things done to a voice channel rather than things the worker has to
    /// keep bookkeeping for.
    active: Mutex<Option<ActiveTrack>>,
}

struct ActiveTrack {
    id: PlaybackId,
    handle: TrackHandle,
    cancel: tokio_util::sync::DropGuard,
}

impl SongbirdGateway {
    #[must_use]
    pub fn new(songbird: Arc<Songbird>, pipeline: AudioPipeline, guild_id: u64) -> Self {
        Self {
            songbird,
            pipeline,
            guild_id,
            active: Mutex::new(None),
        }
    }

    /// Takes the voice channel, and leaves nothing behind if it cannot.
    ///
    /// A driver failure leaves Songbird still holding the endpoint, token, and
    /// session Discord issued for the attempt, with the gateway half of the
    /// handshake marked complete. The next join sees a finished handshake for
    /// the same channel, skips the gateway entirely, and retries the driver
    /// against those same details. When Discord has invalidated the session
    /// behind them — the case seen in the wild — every later attempt then fails
    /// exactly as the first did, and only something that gives the channel up
    /// breaks the cycle. Songbird's own guidance for this error is to leave the
    /// server on the gateway before re-attempting, so that is done here on the
    /// way out of the failure rather than left for `/leave` or the idle
    /// countdown to do a quarter of an hour later.
    ///
    /// The other half of why this matters is that the gateway half of the join
    /// did succeed. Until Discord is told otherwise it counts Auxide as sitting
    /// in the channel, which holds the channel against the people who actually
    /// wanted to use it.
    async fn connect(&self, channel_id: u64) -> Result<Arc<Mutex<Call>>, VoiceError> {
        let guild = GuildId::new(self.guild_id);
        match self.songbird.join(guild, ChannelId::new(channel_id)).await {
            Ok(call) => Ok(call),
            Err(error) => {
                let reason = full_cause(&error);
                if let Err(error) = self.songbird.remove(guild).await {
                    tracing::debug!(
                        %error,
                        guild_id = self.guild_id,
                        "could not discard the failed voice session"
                    );
                }
                Err(VoiceError::Join(reason))
            }
        }
    }

    /// Applies something to the current track, if there is one.
    ///
    /// Every one of these is a no-op with nothing playing, which is the right
    /// answer: the actor refuses to hold an empty session, and a level set
    /// while the queue is empty is remembered for whatever starts next.
    async fn adjust(
        &self,
        what: &'static str,
        apply: impl Fn(&TrackHandle) -> songbird::error::TrackResult<()>,
    ) {
        let active = self.active.lock().await;
        let Some(ActiveTrack { handle, .. }) = active.as_ref() else {
            return;
        };
        if let Err(error) = apply(handle) {
            tracing::warn!(%error, guild_id = self.guild_id, what, "failed to adjust the current track");
        }
    }
}

#[async_trait]
impl VoiceGateway for SongbirdGateway {
    async fn prepare(&self, track: &TrackMetadata) -> Result<Prepared, VoiceError> {
        self.pipeline
            .prepare_tracked(track)
            .await
            .map(Prepared::new)
            // `{:#}` rather than `to_string`, which on an anyhow error prints
            // the outermost context and silently drops everything under it.
            //
            // Today that changes one path. A refused resolution arrives as a
            // single `SourceError` that already says what yt-dlp said, so both
            // render the same; a header the source got wrong arrives with the
            // name it got wrong wrapped underneath, and only this shows it.
            // The reason to write it anyway is that the failing direction is
            // silent: any `.context` added along here later would be thrown
            // away with nothing to notice it had been.
            .map_err(|error| {
                use crate::source::SourceError;
                if matches!(
                    error.downcast_ref::<SourceError>(),
                    Some(
                        SourceError::Disabled
                            | SourceError::Process(crate::process::ProcessError::Spawn { .. })
                    )
                ) {
                    VoiceError::SourceUnavailable(format!("{error:#}"))
                } else {
                    VoiceError::Prepare(format!("{error:#}"))
                }
            })
    }

    async fn join(&self, channel_id: u64) -> Result<(), VoiceError> {
        self.connect(channel_id).await.map(|_| ())
    }

    async fn play(
        &self,
        player: &GuildPlayerHandle,
        channel_id: u64,
        playback_id: PlaybackId,
        prepared: Prepared,
        volume: f32,
        ended: Arc<dyn TrackEnded>,
    ) -> Result<(), VoiceError> {
        let (prepared, health): (Input, StreamHealth) = prepared.take();
        let cancel = health.cancel_on_drop();
        let call = self.connect(channel_id).await?;
        {
            let mut call = call.lock().await;
            // Auxide owns this call's only global listener. Replace it on
            // each attempt so a long playlist never accumulates callbacks.
            // Track completion handlers are local to their tracks.
            let session_id = call
                .current_connection()
                .ok_or_else(|| VoiceError::Join("voice session ended during join".into()))?
                .session_id
                .clone();
            call.remove_all_global_events();
            call.add_global_event(
                Event::Core(CoreEvent::DriverDisconnect),
                DriverLost {
                    session_id,
                    ended: Arc::clone(&ended),
                },
            );
        }
        let track = playback_track(prepared, volume, EndedEvent { health, ended });
        let handle = {
            let mut call = call.lock().await;
            let Some(handle) =
                player.submit_if_current(playback_id, channel_id, || call.play_only(track))
            else {
                return Ok(());
            };
            handle
        };
        *self.active.lock().await = Some(ActiveTrack {
            id: playback_id,
            handle,
            cancel,
        });
        Ok(())
    }

    async fn position(&self, playback_id: PlaybackId) -> Option<std::time::Duration> {
        // Release the lock before asking the mixer so a slow response cannot block stop.
        let handle = {
            let active = self.active.lock().await;
            let track = active.as_ref().filter(|track| track.id == playback_id)?;
            track.handle.clone()
        };
        let state = handle.get_info().await.ok()?;
        matches!(state.playing, PlayMode::Play | PlayMode::Pause).then_some(state.position)
    }

    async fn pause(&self) {
        self.adjust("pause", TrackHandle::pause).await;
    }

    async fn resume(&self) {
        self.adjust("resume", TrackHandle::play).await;
    }

    async fn set_volume(&self, volume: f32) {
        self.adjust("volume", |handle| handle.set_volume(volume))
            .await;
    }

    async fn stop(&self) {
        if let Some(ActiveTrack { handle, cancel, .. }) = self.active.lock().await.take() {
            // Unblock the mixer even when it cannot yet process the stop command.
            drop(cancel);
            let _ = handle.stop();
        }
    }

    async fn leave(&self) {
        self.stop().await;
        if let Err(error) = self.songbird.remove(GuildId::new(self.guild_id)).await {
            tracing::debug!(%error, guild_id = self.guild_id, "voice session was already absent");
        }
    }
}

/// Set both volume and completion handling before the first mixer tick.
pub(crate) fn playback_track(
    input: Input,
    volume: f32,
    ended: impl VoiceEventHandler + 'static,
) -> songbird::tracks::Track {
    let mut track = songbird::tracks::Track::new(input).volume(volume);
    track.events.add_event(
        songbird::events::EventData::new(Event::Track(TrackEvent::End), ended),
        std::time::Duration::ZERO,
    );
    track
}

struct DriverLost {
    session_id: String,
    ended: Arc<dyn TrackEnded>,
}

fn terminal_disconnect(kind: DisconnectKind, reason: Option<DisconnectReason>) -> bool {
    // Initial join failures are already returned directly by connect().
    matches!(kind, DisconnectKind::Reconnect | DisconnectKind::Runtime)
        && !matches!(
            reason,
            None | Some(DisconnectReason::Requested | DisconnectReason::AttemptDiscarded)
        )
}

#[async_trait]
impl VoiceEventHandler for DriverLost {
    async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
        if let EventContext::DriverDisconnect(data) = context
            && data.session_id == self.session_id
            && terminal_disconnect(data.kind, data.reason)
        {
            let ended = Arc::clone(&self.ended);
            let channel = data.channel_id.0.get();
            tokio::spawn(async move { ended.disconnected(channel).await });
            return Some(Event::Cancel);
        }
        None
    }
}

/// Bridges Songbird's completion event onto [`TrackEnded`].
struct EndedEvent {
    health: StreamHealth,
    ended: Arc<dyn TrackEnded>,
}

#[async_trait]
impl VoiceEventHandler for EndedEvent {
    async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
        let result = match context {
            EventContext::Track([(state, _)]) => match &state.playing {
                PlayMode::Stop => return Some(Event::Cancel),
                PlayMode::Errored(error) => Err(error.to_string()),
                _ => self.health.check(),
            },
            _ => Err("unexpected track completion event".to_owned()),
        };
        // Reporting an error can send an HTTP message. Keep that work off
        // Songbird's event loop so it cannot delay other track events.
        let ended = Arc::clone(&self.ended);
        tokio::spawn(async move {
            ended.ended(result).await;
        });
        Some(Event::Cancel)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use async_trait::async_trait;
    use serenity::model::id::{GuildId, UserId};
    use songbird::{
        Config, Songbird,
        error::{ConnectionError, JoinError},
    };
    use url::Url;

    use super::{AudioPipeline, SongbirdGateway, VoiceGateway, full_cause};
    use crate::source::{Playlist, ResolvedAudio, SourceError, SourceResolver, TrackMetadata};

    const GUILD: u64 = 730_675_093_197_422_623;
    const VOICE_CHANNEL: u64 = 222;

    struct Finished(tokio::sync::mpsc::UnboundedSender<Result<(), String>>);

    #[async_trait]
    impl super::TrackEnded for Finished {
        async fn ended(&self, result: Result<(), String>) {
            self.0.send(result).unwrap();
        }

        async fn disconnected(&self, _: u64) {
            panic!("unexpected disconnect");
        }
    }

    #[test]
    fn only_unexpected_losses_after_join_require_recovery() {
        use super::{DisconnectKind::*, DisconnectReason::*, terminal_disconnect};
        assert!(terminal_disconnect(Reconnect, Some(TimedOut)));
        assert!(terminal_disconnect(Runtime, Some(WsClosed(None))));
        assert!(!terminal_disconnect(Connect, Some(Io)));
        assert!(!terminal_disconnect(Runtime, None));
        assert!(!terminal_disconnect(Runtime, Some(Requested)));
        assert!(!terminal_disconnect(Reconnect, Some(AttemptDiscarded)));
    }

    #[test]
    fn low_volume_is_applied_before_submitting_to_the_mixer() {
        let (sent, _received) = tokio::sync::mpsc::unbounded_channel();
        let handler = super::EndedEvent {
            health: super::StreamHealth::default(),
            ended: Arc::new(Finished(sent)),
        };
        let track = super::playback_track(
            songbird::input::Input::from(Vec::<u8>::new()),
            0.01,
            handler,
        );
        assert!((track.volume - 0.01).abs() < f32::EPSILON);
    }

    #[tokio::test]
    async fn songbird_completion_preserves_errors_and_normal_endings() {
        use songbird::{
            Driver, Event, EventContext, EventHandler as _,
            input::Input,
            tracks::{PlayError, PlayMode, Track, TrackState},
        };

        // The driver stays disconnected. Its paused track supplies a handle
        // for the event context without opening or playing any audio.
        let mut driver = Driver::default();
        let handle = driver.play(Track::new(Input::from(Vec::<u8>::new())).pause());
        let error = PlayError::Parse(Arc::new(symphonia::core::errors::Error::DecodeError(
            "mkv: unexpected EBML element",
        )));
        for playing in [PlayMode::Stop, PlayMode::End, PlayMode::Errored(error)] {
            let manually_stopped = matches!(playing, PlayMode::Stop);
            let expected_error = matches!(playing, PlayMode::Errored(_));
            let state = TrackState {
                playing,
                ..TrackState::default()
            };
            let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
            let handler = super::EndedEvent {
                health: super::StreamHealth::default(),
                ended: Arc::new(Finished(sent)),
            };
            let event = handler
                .act(&EventContext::Track(&[(&state, &handle)]))
                .await;
            assert!(matches!(event, Some(Event::Cancel)));
            drop(handler);
            if manually_stopped {
                assert!(received.recv().await.is_none());
                continue;
            }
            let result = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await
                .unwrap()
                .unwrap();
            if expected_error {
                assert!(result.unwrap_err().contains("mkv: unexpected EBML element"));
            } else {
                assert_eq!(result, Ok(()));
            }
        }
    }

    /// A resolver that is never reached.
    ///
    /// Building a gateway needs a pipeline and a pipeline needs a resolver, but
    /// a join that fails never gets as far as asking for audio.
    struct UnusedSource;

    #[async_trait]
    impl SourceResolver for UnusedSource {
        async fn search(&self, _query: &str) -> Result<Vec<TrackMetadata>, SourceError> {
            Err(SourceError::Disabled)
        }

        async fn inspect(&self, _url: &Url) -> Result<TrackMetadata, SourceError> {
            Err(SourceError::Disabled)
        }

        async fn resolve(&self, _track: &TrackMetadata) -> Result<ResolvedAudio, SourceError> {
            Err(SourceError::Disabled)
        }

        fn accepts(&self, _url: &Url) -> Result<(), SourceError> {
            Err(SourceError::Disabled)
        }

        async fn playlist(&self, _url: &Url) -> Result<Option<Playlist>, SourceError> {
            Err(SourceError::Disabled)
        }
    }

    #[tokio::test]
    async fn a_join_that_fails_does_not_leave_auxide_holding_the_channel() {
        // The whole point of the fix, and it needs no network: Songbird buffers
        // gateway sends when no shard is registered, so the handshake it is
        // waiting on simply never arrives and the configured timeout ends it.
        //
        // What is asserted is that the session is gone afterwards. While one
        // exists, Songbird believes the gateway half of the join is complete —
        // so it skips the gateway on the next attempt and replays details
        // Discord may already have invalidated, and Discord goes on counting
        // Auxide as an occupant of a channel it never reached.
        let songbird = Songbird::serenity();
        songbird.initialise_client_data(1, UserId::new(1));
        songbird.set_config(Config::default().gateway_timeout(Some(Duration::from_millis(10))));

        let pipeline = AudioPipeline::new(Arc::new(UnusedSource), 0.5).expect("a pipeline builds");
        let gateway = SongbirdGateway::new(Arc::clone(&songbird), pipeline, GUILD);

        let error = gateway
            .join(VOICE_CHANNEL)
            .await
            .expect_err("no shard is registered, so the join cannot complete");
        assert!(
            error.to_string().contains("failed to join voice"),
            "unexpected failure: {error}"
        );
        assert!(
            songbird.get(GuildId::new(GUILD)).is_none(),
            "a failed join left the voice session in place"
        );
    }

    #[test]
    fn a_failed_join_reports_the_reason_and_not_only_the_summary() {
        // Every driver failure Songbird can have — a close code from Discord, a
        // refused socket, a crypto mode the server would not offer — displays
        // as the same sentence, and only the cause behind it tells them apart.
        //
        // Written against the real error, and pinned to its exact wording,
        // because `songbird = "=0.6.0"` means no passive bump can break this.
        // It can only fail when somebody moves the pin deliberately, which is
        // the moment to find out that the cause is no longer being carried —
        // rather than months later, in a journal, mid-incident.
        let error = JoinError::Driver(ConnectionError::CryptoModeUnavailable);
        assert_eq!(
            error.to_string(),
            "failed to join voice channel: establishing connection failed"
        );
        assert_eq!(
            full_cause(&error),
            "failed to join voice channel: establishing connection failed: failed to connect to \
             Discord RTP server: server did not offer chosen encryption mode"
        );
    }
}

/// A gateway that records what was asked of it instead of doing it.
///
/// Public within the crate rather than private to one test module, because the
/// tests that need it are in `discord`, beside the worker it stands in for.
#[cfg(test)]
pub mod fake {
    // A poisoned lock here means a test panicked while holding it, which the
    // panic already reports. Documenting that on every accessor would say
    // nothing a reader of a test double needs.
    #![allow(clippy::missing_panics_doc)]

    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::{GuildPlayerHandle, PlaybackId, Prepared, TrackEnded, VoiceError, VoiceGateway};
    use crate::source::TrackMetadata;

    /// One thing that happened to a voice channel.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub enum VoiceAction {
        Joined(u64),
        Played {
            channel_id: u64,
            source_id: String,
            volume_percent: u16,
        },
        Paused,
        Resumed,
        VolumeSet(u16),
        Stopped,
        Left,
    }

    #[derive(Default)]
    struct State {
        actions: Vec<VoiceAction>,
        position: Option<(PlaybackId, std::time::Duration)>,
        position_gate: Option<Arc<tokio::sync::Barrier>>,
        connection_gate: Option<Arc<tokio::sync::Barrier>>,
        /// Source ids `prepare` should refuse, and why.
        unplayable: Vec<String>,
        /// Whether taking the voice channel fails, as a driver failure does.
        channel_refused: bool,
        /// The end-of-track callback for whatever is playing.
        ended: Option<Arc<dyn TrackEnded>>,
        blocked_preparation: Option<tokio::sync::oneshot::Sender<()>>,
    }

    /// Records the sequence of things done to a voice channel.
    #[derive(Clone, Default)]
    pub struct FakeVoice {
        state: Arc<Mutex<State>>,
        acted: Arc<Notify>,
    }

    impl FakeVoice {
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        pub fn delay_position(&self, gate: Arc<tokio::sync::Barrier>) {
            self.state.lock().unwrap().position_gate = Some(gate);
        }

        pub fn delay_connection(&self, gate: Arc<tokio::sync::Barrier>) {
            self.state.lock().unwrap().connection_gate = Some(gate);
        }

        pub fn set_position(&self, elapsed: std::time::Duration) {
            let mut state = self.state.lock().unwrap();
            state.position.as_mut().unwrap().1 = elapsed;
        }

        /// Makes the voice channel refuse to be taken.
        ///
        /// What a driver failure looks like from above: the gateway half of the
        /// join succeeded, so Discord believes Auxide is in the channel, and
        /// nothing is playing through it. Without this the fake could only ever
        /// succeed, which is why the worker's behaviour on a failed join went
        /// unexamined for as long as it did.
        pub fn refuse_the_channel(&self) {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .channel_refused = true;
        }

        fn channel_is_refused(&self) -> bool {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .channel_refused
        }

        /// Makes one source refuse to prepare, as an unplayable track would.
        pub fn refuse(&self, source_id: &str) {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .unplayable
                .push(source_id.to_owned());
        }

        pub fn recover(&self) {
            self.state.lock().unwrap().unplayable.clear();
        }

        /// Signal when the next preparation starts and wait for cancellation.
        #[must_use]
        pub fn block_preparation(&self) -> tokio::sync::oneshot::Receiver<()> {
            let (started, waiting) = tokio::sync::oneshot::channel();
            self.state.lock().unwrap().blocked_preparation = Some(started);
            waiting
        }

        #[must_use]
        pub fn actions(&self) -> Vec<VoiceAction> {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .actions
                .clone()
        }

        /// Ends whatever is playing, as Songbird would at the end of a track.
        pub async fn finish_track(&self) {
            self.end_track(Ok(())).await;
        }

        pub async fn fail_track(&self, error: &str) {
            self.end_track(Err(error.to_owned())).await;
        }

        #[must_use]
        pub fn completion(&self) -> Option<Arc<dyn TrackEnded>> {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .ended
                .clone()
        }

        async fn end_track(&self, result: Result<(), String>) {
            let ended = self
                .state
                .lock()
                .expect("fake voice state is not poisoned")
                .ended
                .take();
            if let Some(ended) = ended {
                ended.ended(result).await;
            }
        }

        /// Waits until at least `count` actions have been recorded.
        ///
        /// The worker acts on its own task, so a test that asserted straight
        /// after sending a command would be racing it.
        pub async fn settle(&self, count: usize) {
            while self.actions().len() < count {
                self.acted.notified().await;
            }
        }

        fn record(&self, action: VoiceAction) {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .actions
                .push(action);
            self.acted.notify_waiters();
        }
    }

    impl super::VoiceGatewayFactory for FakeVoice {
        fn create(&self, _guild_id: u64) -> Arc<dyn VoiceGateway> {
            Arc::new(self.clone())
        }
    }

    #[async_trait]
    impl VoiceGateway for FakeVoice {
        async fn prepare(&self, track: &TrackMetadata) -> Result<Prepared, VoiceError> {
            let blocked = self.state.lock().unwrap().blocked_preparation.take();
            if let Some(started) = blocked {
                let _ = started.send(());
                return std::future::pending().await;
            }
            if self
                .state
                .lock()
                .expect("fake voice state is not poisoned")
                .unplayable
                .contains(&track.source_id)
            {
                return Err(VoiceError::Prepare(
                    "live streams are not supported".to_owned(),
                ));
            }
            Ok(Prepared::new(track.source_id.clone()))
        }

        async fn join(&self, channel_id: u64) -> Result<(), VoiceError> {
            if self.channel_is_refused() {
                return Err(VoiceError::Join(
                    "establishing connection failed".to_owned(),
                ));
            }
            self.record(VoiceAction::Joined(channel_id));
            Ok(())
        }

        async fn play(
            &self,
            player: &GuildPlayerHandle,
            channel_id: u64,
            playback_id: PlaybackId,
            prepared: Prepared,
            volume: f32,
            ended: Arc<dyn TrackEnded>,
        ) -> Result<(), VoiceError> {
            if self.channel_is_refused() {
                return Err(VoiceError::Join(
                    "establishing connection failed".to_owned(),
                ));
            }
            let gate = self.state.lock().unwrap().connection_gate.take();
            if let Some(gate) = gate {
                gate.wait().await;
                gate.wait().await;
            }
            player.submit_if_current(playback_id, channel_id, || {
                let source_id: String = prepared.take();
                let mut state = self.state.lock().unwrap();
                state.ended = Some(ended);
                state.position = Some((playback_id, std::time::Duration::ZERO));
                drop(state);
                self.record(VoiceAction::Played {
                    channel_id,
                    source_id,
                    volume_percent: percent(volume),
                });
            });
            Ok(())
        }

        async fn position(&self, playback_id: PlaybackId) -> Option<std::time::Duration> {
            let gate = self.state.lock().unwrap().position_gate.take();
            if let Some(gate) = gate {
                gate.wait().await;
                gate.wait().await;
            }
            let state = self.state.lock().unwrap();
            state.ended.as_ref()?;
            state
                .position
                .filter(|(id, _)| *id == playback_id)
                .map(|(_, elapsed)| elapsed)
        }

        async fn pause(&self) {
            self.record(VoiceAction::Paused);
        }

        async fn resume(&self) {
            self.record(VoiceAction::Resumed);
        }

        async fn set_volume(&self, volume: f32) {
            self.record(VoiceAction::VolumeSet(percent(volume)));
        }

        async fn stop(&self) {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .ended = None;
            self.record(VoiceAction::Stopped);
        }

        async fn leave(&self) {
            self.state
                .lock()
                .expect("fake voice state is not poisoned")
                .ended = None;
            self.record(VoiceAction::Left);
        }
    }

    /// Back to whole percent, so assertions read in the units commands use.
    fn percent(volume: f32) -> u16 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let percent = (volume * 100.0).round() as u16;
        percent
    }
}
