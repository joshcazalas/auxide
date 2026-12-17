use std::{sync::Arc, time::Duration};

use tokio::time;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{Announcer, playback_worker};
use crate::{
    config::Config,
    discord::{BotRuntime, build_http},
    observability::ObservabilityState,
    player::{Hold, QueueItem, Release, RepeatMode, spawn_guild_player},
    source::{TrackMetadata, YouTubeResolver},
    voice::fake::{FakeVoice, VoiceAction},
};

const GUILD: u64 = 7;
const VOICE_CHANNEL: u64 = 10;

fn config() -> Arc<Config> {
    Arc::new(
        toml::from_str(
            r#"
[discord]
token_file = "/dev/null"

[playback]
idle_timeout_seconds = 900
"#,
        )
        .expect("the test configuration parses"),
    )
}

#[tokio::test]
async fn retiring_a_guild_stops_its_player_and_releases_its_slot() {
    let mut config = config();
    Arc::make_mut(&mut config).discord.max_guilds = 1;
    let resolver = Arc::new(YouTubeResolver::new(
        config.youtube.clone(),
        &config.playback,
    ));
    let runtime = BotRuntime::new(
        config,
        resolver,
        Arc::new(FakeVoice::new()),
        ObservabilityState::default(),
        CancellationToken::new(),
    );
    let http = Arc::new(build_http("test-token", None));
    let first = runtime.session(GUILD, &http).await.unwrap();
    assert!(runtime.session(GUILD + 1, &http).await.is_err());
    runtime.retire_session(GUILD).await;
    assert!(first.player.snapshot().await.is_err());
    assert!(runtime.session(GUILD + 1, &http).await.is_ok());
    runtime.shutdown().await;
}

fn item(id: u128) -> QueueItem {
    QueueItem {
        queue_id: uuid::Uuid::from_u128(id),
        track: TrackMetadata {
            source_id: format!("source-{id}"),
            canonical_url: Url::parse(&format!("https://www.youtube.com/watch?v=id{id}")).unwrap(),
            title: format!("Track {id}"),
            channel: None,
            duration: Duration::from_secs(60),
            thumbnail_url: None,
        },
        requested_by: 42,
        response_channel_id: 99,
    }
}

/// A player, a worker, and a fake voice channel, wired as production wires
/// them.
struct Session {
    player: crate::player::GuildPlayerHandle,
    voice: FakeVoice,
    cancellation: CancellationToken,
    worker: tokio::task::JoinHandle<()>,
    discord: Arc<crate::fake_discord::FakeDiscord>,
}

impl Session {
    async fn start(idle_timeout: Duration) -> Self {
        Self::with_config(idle_timeout, config()).await
    }

    async fn with_config(idle_timeout: Duration, config: Arc<Config>) -> Self {
        let (player, transitions, _actor) =
            spawn_guild_player(GUILD, 100, 128, 1, idle_timeout, 50);
        let voice = FakeVoice::new();
        let cancellation = CancellationToken::new();
        // Every announcement goes to a loopback fake, including failures
        // which fall back to the queue item's response channel.
        let discord = crate::fake_discord::FakeDiscord::start().await.unwrap();
        let announcer = Announcer {
            http: Arc::new(build_http("not-a-real-token", Some(&discord.api_base))),
            config,
        };
        let worker = tokio::spawn(playback_worker(
            GUILD,
            player.clone(),
            transitions,
            Arc::new(voice.clone()),
            announcer,
            ObservabilityState::default(),
            cancellation.child_token(),
        ));
        Self {
            player,
            voice,
            cancellation,
            worker,
            discord,
        }
    }

    async fn finish(self) {
        self.cancellation.cancel();
        let _ = time::timeout(Duration::from_secs(2), self.worker).await;
    }
}

fn played(id: u128, volume_percent: u16) -> VoiceAction {
    VoiceAction::Played {
        channel_id: VOICE_CHANNEL,
        source_id: format!("source-{id}"),
        volume_percent,
    }
}

#[tokio::test]
async fn a_failed_first_preparation_only_holds_an_established_connection() {
    for connected in [false, true] {
        let session = Session::start(Duration::from_secs(900)).await;
        if connected {
            session.player.join(VOICE_CHANNEL).await.unwrap();
        }
        session.voice.refuse("source-1");
        session
            .player
            .enqueue(item(1), VOICE_CHANNEL)
            .await
            .unwrap();
        time::timeout(
            Duration::from_secs(3),
            session.voice.settle(if connected { 3 } else { 2 }),
        )
        .await
        .unwrap();
        let snapshot = session.player.snapshot().await.unwrap();
        assert_eq!(
            snapshot.voice_channel_id,
            connected.then_some(VOICE_CHANNEL)
        );
        assert_eq!(session.player.join(VOICE_CHANNEL).await.is_ok(), !connected);
        session.finish().await;
    }
}

#[tokio::test]
async fn a_failed_refill_in_another_room_keeps_only_the_original_connection() {
    let session = Session::start(Duration::from_secs(900)).await;
    let new_room = VOICE_CHANNEL + 1;
    session.player.join(VOICE_CHANNEL).await.unwrap();
    session.voice.refuse("source-1");
    session.player.enqueue(item(1), new_room).await.unwrap();
    let deadline = Duration::from_secs(3);
    time::timeout(deadline, session.voice.settle(3))
        .await
        .unwrap();
    let snapshot = session.player.snapshot().await.unwrap();
    assert_eq!(snapshot.voice_channel_id, Some(VOICE_CHANNEL));
    session.player.join(new_room).await.unwrap();
    time::timeout(deadline, session.voice.settle(4))
        .await
        .unwrap();
    assert_eq!(
        session.voice.actions().last(),
        Some(&VoiceAction::Joined(new_room))
    );
    session.finish().await;
}

#[tokio::test]
async fn skipping_during_first_preparation_does_not_invent_a_connection() {
    let session = Session::start(Duration::from_secs(900)).await;
    let preparing = session.voice.block_preparation();
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    let deadline = Duration::from_secs(3);
    time::timeout(deadline, preparing).await.unwrap().unwrap();
    let skipped = session.player.skip().await.unwrap();
    assert_eq!(skipped.transition.snapshot.voice_channel_id, None);
    session.player.join(VOICE_CHANNEL).await.unwrap();
    time::timeout(deadline, session.voice.settle(3))
        .await
        .unwrap();
    assert_eq!(
        session.voice.actions(),
        [
            VoiceAction::Stopped,
            VoiceAction::Left,
            VoiceAction::Joined(VOICE_CHANNEL)
        ]
    );
    session.finish().await;
}

#[tokio::test]
async fn a_channel_that_refuses_leaves_the_session_holding_nothing() {
    let session = Session::start(Duration::from_secs(900)).await;
    session.voice.refuse_the_channel();

    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    // The worker gives the channel up on its way out of the failure, which
    // is the action to wait for — there is no successful one coming.
    session.voice.settle(2).await;

    // The player records the channel the moment somebody asks for it,
    // before the worker has tried. Nothing used to correct that, so the
    // session went on believing it was connected: /pause and /volume were
    // accepted and did nothing at all, and a quarter of an hour later the
    // idle countdown announced leaving somewhere it had never been.
    let snapshot = session.player.snapshot().await.unwrap();
    assert_eq!(
        snapshot.voice_channel_id, None,
        "the session still believes it holds a channel it never took"
    );
    // Parked rather than emptied, because parked is the state /play and
    // /join both know how to come back from.
    assert_eq!(snapshot.len(), 1, "the queue was thrown away");

    session.finish().await;
}

#[tokio::test]
async fn a_refused_channel_is_not_worked_through_a_whole_queue() {
    let session = Session::start(Duration::from_secs(900)).await;
    session.voice.refuse_the_channel();
    for id in 1..=3 {
        session
            .player
            .enqueue(item(id), VOICE_CHANNEL)
            .await
            .unwrap();
    }
    session.voice.settle(2).await;

    // Advancing past a track the *channel* refused would try every track in
    // turn, each failing identically and each costing a resolution, to
    // arrive where the first one already did. The error says which of the
    // two is at fault, so only a track's own failure moves the queue on.
    let snapshot = session.player.snapshot().await.unwrap();
    assert_eq!(snapshot.len(), 3, "the queue was worked through and lost");
    assert!(
        !session
            .voice
            .actions()
            .iter()
            .any(|action| matches!(action, VoiceAction::Played { .. })),
        "something played through a channel that refused: {:?}",
        session.voice.actions()
    );

    session.finish().await;
}

#[tokio::test]
async fn a_queued_track_reaches_the_voice_channel_at_the_session_level() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;

    // Stopped first: starting a track replaces whatever was playing, and
    // doing that in the other order would cut off the track it started.
    assert_eq!(
        session.voice.actions(),
        [VoiceAction::Stopped, played(1, 50)]
    );
    session.finish().await;
}

#[tokio::test]
async fn a_whole_playlist_produces_one_join_and_one_play() {
    let session = Session::start(Duration::from_secs(900)).await;
    let items = (1..=5).map(item).collect::<Vec<_>>();
    let bulk = session
        .player
        .enqueue_all(items, VOICE_CHANNEL)
        .await
        .unwrap();
    assert_eq!(bulk.accepted, 5);
    session.voice.settle(2).await;

    // The bug this pins: returning the last transition of a batch rather
    // than the first meaningful one told the worker to play nothing, so a
    // playlist queued silently and never started.
    assert_eq!(
        session.voice.actions(),
        [VoiceAction::Stopped, played(1, 50)]
    );
    session.finish().await;
}

#[tokio::test]
async fn a_track_that_cannot_be_prepared_is_skipped_rather_than_stalling() {
    let session = Session::start(Duration::from_secs(900)).await;
    session.voice.refuse("source-1");
    session
        .player
        .enqueue_all(vec![item(1), item(2)], VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(3).await;

    // The first never plays, and the queue moves past it on its own.
    assert_eq!(
        session.voice.actions(),
        [VoiceAction::Stopped, VoiceAction::Stopped, played(2, 50)]
    );
    session.finish().await;
}

#[tokio::test]
async fn repeated_preparation_failures_park_the_queue_until_manual_retry() {
    let session = Session::start(Duration::from_secs(900)).await;
    let tracks: Vec<_> = (1..=6).map(item).collect();
    for track in &tracks {
        session.voice.refuse(&track.track.source_id);
    }
    session
        .player
        .enqueue_all(tracks.clone(), VOICE_CHANNEL)
        .await
        .unwrap();
    time::timeout(Duration::from_secs(2), session.voice.settle(3))
        .await
        .unwrap();
    assert_eq!(
        session.voice.actions(),
        [
            VoiceAction::Stopped,
            VoiceAction::Stopped,
            VoiceAction::Left
        ]
    );
    let snapshot = session.player.snapshot().await.unwrap();
    assert_eq!(snapshot.voice_channel_id, None);
    assert_eq!(snapshot.current, Some(item(1)));
    assert_eq!(snapshot.pending, tracks[1..]);
    assert_eq!(
        session.player.history().await.unwrap(),
        Vec::<QueueItem>::new()
    );
    session.discord.settle(2).await.unwrap();
    assert!(
        session.discord.requests().last().unwrap().body["content"]
            .as_str()
            .unwrap()
            .contains("/join")
    );
    session.voice.recover();
    session.player.join(VOICE_CHANNEL).await.unwrap();
    time::timeout(Duration::from_secs(2), session.voice.settle(5))
        .await
        .unwrap();
    assert_eq!(session.voice.actions().last(), Some(&played(1, 50)));
    session.finish().await;
}

#[tokio::test]
async fn controls_during_connection_prevent_stale_audio_and_announcements() {
    for stop in [true, false] {
        let mut settings = config();
        Arc::make_mut(&mut settings)
            .discord
            .guilds
            .push(toml::from_str(&format!("guild_id = {GUILD}\nannounce_tracks = true")).unwrap());
        let session = Session::with_config(Duration::from_secs(900), settings).await;
        session
            .player
            .enqueue(item(1), VOICE_CHANNEL)
            .await
            .unwrap();
        session
            .player
            .enqueue_all(vec![item(2), item(3)], VOICE_CHANNEL)
            .await
            .unwrap();
        let deadline = Duration::from_secs(5);
        time::timeout(deadline, session.voice.settle(2))
            .await
            .unwrap();
        // Track two starts automatically, so it would normally get a card.
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        session.voice.delay_connection(gate.clone());
        session.voice.finish_track().await;
        time::timeout(deadline, gate.wait()).await.unwrap();
        if stop {
            session.player.stop().await.unwrap();
        } else {
            session.player.skip().await.unwrap();
        }
        time::timeout(deadline, gate.wait()).await.unwrap();
        time::timeout(deadline, session.voice.settle(if stop { 4 } else { 5 }))
            .await
            .unwrap();
        let actions = session.voice.actions();
        assert!(!actions.contains(&played(2, 50)), "{actions:?}");
        if stop {
            assert_eq!(actions.last(), Some(&VoiceAction::Left));
            assert!(session.discord.requests().is_empty());
        } else {
            assert_eq!(actions.last(), Some(&played(3, 50)));
            session.discord.settle(1).await.unwrap();
            assert_eq!(
                session.discord.requests()[0].body["embeds"][0]["title"],
                "Track 3"
            );
        }
        session.finish().await;
    }
}

#[tokio::test]
async fn controls_during_preparation_apply_to_the_track_being_started() {
    let (player, mut transitions, _actor) =
        spawn_guild_player(GUILD, 10, 8, 1, Duration::from_secs(60), 50);
    let queued = item(1);
    player.enqueue(queued.clone(), VOICE_CHANNEL).await.unwrap();
    transitions.recv().await.unwrap();
    player.hold(Hold::Requested).await.unwrap();
    player.set_volume(30).await.unwrap();
    let voice = FakeVoice::new();
    let announcer = Announcer {
        http: Arc::new(build_http("test-token", None)),
        config: config(),
    };
    let metrics = ObservabilityState::default();
    let cancellation = CancellationToken::new();
    let start = super::start_track(
        GUILD,
        &player,
        &mut transitions,
        &voice,
        &announcer,
        &metrics,
        &cancellation,
        queued,
        player.playback_target().0.unwrap(),
        0.5,
        true,
        false,
    );
    tokio::pin!(start);
    assert!(
        time::timeout(Duration::from_millis(20), &mut start)
            .await
            .is_err()
    );
    assert_eq!(voice.actions(), []);
    player.release(Release::Anything).await.unwrap();
    assert!(matches!(start.await, super::StartTrackOutcome::Started));
    assert_eq!(voice.actions(), [played(1, 30)]);
}

#[tokio::test]
async fn holding_and_continuing_reach_the_track_that_is_playing() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;

    session.player.hold(Hold::Requested).await.unwrap();
    session.voice.settle(3).await;
    session.player.release(Release::Anything).await.unwrap();
    session.voice.settle(4).await;
    session.player.set_volume(30).await.unwrap();
    session.voice.settle(5).await;

    assert_eq!(
        session.voice.actions()[2..],
        [
            VoiceAction::Paused,
            VoiceAction::Resumed,
            VoiceAction::VolumeSet(30)
        ]
    );
    session.finish().await;
}

#[tokio::test]
async fn a_level_set_mid_session_applies_to_the_next_track_too() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session
        .player
        .enqueue(item(2), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;
    session.player.set_volume(20).await.unwrap();
    session.voice.settle(3).await;

    session.voice.finish_track().await;
    session.voice.settle(5).await;
    assert_eq!(
        session.voice.actions()[3..],
        [VoiceAction::Stopped, played(2, 20)]
    );
    session.finish().await;
}

#[tokio::test]
async fn an_exhausted_queue_stops_playing_but_keeps_the_channel() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;

    session.voice.finish_track().await;
    session.voice.settle(3).await;
    // Stopped, not Left: the channel is held for the whole idle timeout so
    // the next request joins a bot that is already connected.
    assert_eq!(session.voice.actions()[2..], [VoiceAction::Stopped]);
    session.finish().await;
}

#[tokio::test]
async fn losing_the_driver_parks_once_and_a_late_disconnect_cannot_interrupt_retry() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue_all(vec![item(1), item(2)], VOICE_CHANNEL)
        .await
        .unwrap();
    time::timeout(Duration::from_secs(3), session.voice.settle(2))
        .await
        .unwrap();
    let lost = session.voice.completion().unwrap();
    lost.disconnected(VOICE_CHANNEL + 1).await;
    assert!(session.discord.requests().is_empty());
    lost.disconnected(VOICE_CHANNEL).await;
    time::timeout(Duration::from_secs(3), session.voice.settle(3))
        .await
        .unwrap();
    let parked = session.player.snapshot().await.unwrap();
    assert_eq!(parked.voice_channel_id, None);
    assert_eq!(parked.current.unwrap().queue_id, item(1).queue_id);
    assert_eq!(parked.pending[0].queue_id, item(2).queue_id);
    assert_eq!(session.voice.actions()[2], VoiceAction::Left);
    lost.disconnected(VOICE_CHANNEL).await;
    lost.ended(Ok(())).await;
    session.player.join(VOICE_CHANNEL).await.unwrap();
    time::timeout(Duration::from_secs(3), session.voice.settle(5))
        .await
        .unwrap();
    lost.disconnected(VOICE_CHANNEL).await;
    assert_eq!(
        session.voice.actions()[3..],
        [VoiceAction::Stopped, played(1, 50)]
    );
    let retried = session.player.snapshot().await.unwrap();
    assert_eq!(retried.voice_channel_id, Some(VOICE_CHANNEL));
    assert_eq!(retried.len(), 2);
    let requests = session.discord.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].path.ends_with("/channels/99/messages"));
    let notice = requests[0].body["content"].as_str().unwrap();
    assert!(notice.contains("lost the voice connection") && notice.contains("/join"));
    session.finish().await;
}

#[tokio::test]
async fn playback_errors_are_announced_once_and_never_repeated() {
    for mode in [RepeatMode::Single, RepeatMode::All] {
        let session = Session::start(Duration::from_secs(900)).await;
        session
            .player
            .enqueue_all(vec![item(1), item(2)], VOICE_CHANNEL)
            .await
            .unwrap();
        session.voice.settle(2).await;
        session.player.set_repeat(mode).await.unwrap();
        let completion = session.voice.completion().unwrap();

        session
            .voice
            .fail_track("malformed stream: unexpected EBML element\n@everyone")
            .await;
        session.voice.settle(4).await;
        let snapshot = session.player.snapshot().await.unwrap();
        assert_eq!(snapshot.current.unwrap().queue_id, item(2).queue_id);
        assert!(
            snapshot.pending.is_empty(),
            "a failed track must not cycle under repeat all"
        );
        assert_eq!(session.player.history().await.unwrap(), []);
        assert_eq!(
            session.voice.actions()[2..],
            [VoiceAction::Stopped, played(2, 50)]
        );

        let requests = session.discord.requests();
        let notices: Vec<_> = requests
            .iter()
            .filter(|request| request.path.ends_with("/channels/99/messages"))
            .collect();
        assert_eq!(notices.len(), 1);
        let notice = &notices[0].body;
        assert!(
            notice["content"]
                .as_str()
                .unwrap()
                .contains("Skipping **Track 1**")
        );
        assert!(
            notice["content"]
                .as_str()
                .unwrap()
                .contains("unexpected EBML element")
        );
        assert!(!notice["content"].as_str().unwrap().contains('\n'));
        assert_eq!(notice["allowed_mentions"]["parse"], serde_json::json!([]));

        completion.ended(Err("duplicate failure".to_owned())).await;
        assert_eq!(session.discord.requests().len(), requests.len());
        session.finish().await;
    }
}

#[tokio::test]
async fn a_restarted_track_ignores_callbacks_from_before_leaving() {
    let session = Session::start(Duration::from_secs(900)).await;
    let player = &session.player;
    player
        .enqueue_all(vec![item(1), item(2)], VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;
    let old = session.voice.completion().unwrap();
    player.park().await.unwrap();
    session.voice.settle(3).await;
    player.join(VOICE_CHANNEL).await.unwrap();
    session.voice.settle(5).await;
    let current = session.voice.completion().unwrap();
    let vote = player.vote_skip(100, 3).await.unwrap();
    old.ended(Ok(())).await;
    old.ended(Err("old error".into())).await;
    assert_eq!(player.snapshot().await.unwrap().current, Some(item(1)));
    assert_eq!(player.history().await.unwrap(), []);
    assert_eq!(player.vote_skip(100, 3).await.unwrap(), vote);
    assert!(session.discord.requests().is_empty());
    current.ended(Ok(())).await;
    current.ended(Ok(())).await;
    session.voice.settle(7).await;
    assert_eq!(player.snapshot().await.unwrap().current, Some(item(2)));
    assert_eq!(player.history().await.unwrap(), [item(1)]);
    session.finish().await;
}

#[tokio::test]
async fn an_error_after_skip_does_not_touch_or_announce_the_replacement() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue_all(vec![item(1), item(2)], VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;
    let stale = session.voice.completion().unwrap();
    session.player.skip().await.unwrap();
    session.voice.settle(4).await;
    stale.ended(Err("late error".to_owned())).await;
    assert_eq!(
        session
            .player
            .snapshot()
            .await
            .unwrap()
            .current
            .unwrap()
            .queue_id,
        item(2).queue_id
    );
    assert!(session.discord.requests().is_empty());
    session.finish().await;
}

#[tokio::test]
async fn preparation_errors_advance_even_with_repeat_enabled() {
    for mode in [RepeatMode::Single, RepeatMode::All] {
        let session = Session::start(Duration::from_secs(900)).await;
        session.voice.refuse("source-1");
        session.player.set_repeat(mode).await.unwrap();
        session
            .player
            .enqueue_all(vec![item(1), item(2)], VOICE_CHANNEL)
            .await
            .unwrap();
        time::timeout(Duration::from_secs(2), session.voice.settle(3))
            .await
            .unwrap();
        let snapshot = session.player.snapshot().await.unwrap();
        assert_eq!(snapshot.current.unwrap().queue_id, item(2).queue_id);
        assert_eq!(snapshot.pending, []);
        session.discord.settle(1).await.unwrap();
        assert_eq!(session.discord.requests().len(), 1);
        session.finish().await;
    }
}

#[tokio::test]
async fn timeout_notices_follow_the_last_session_and_distinguish_parked_queues() {
    let session = Session::start(Duration::from_millis(100)).await;
    let cases = [
        (
            Some(Hold::Requested),
            "Playback was paused for 15 minutes, so I cleared the queue and left the voice channel.",
        ),
        (
            Some(Hold::Abandoned),
            "No one returned for 15 minutes, so I cleared the queue and left the voice channel.",
        ),
        (
            None,
            "The queue I kept when I left has expired after 15 minutes.",
        ),
    ];
    for (index, (hold, expected)) in cases.into_iter().enumerate() {
        let channel = 90 + index as u64;
        let mut tracks = vec![item(1), item(2)];
        for track in &mut tracks {
            track.response_channel_id = channel;
        }
        session
            .player
            .enqueue_all(tracks, VOICE_CHANNEL)
            .await
            .unwrap();
        if let Some(reason) = hold {
            session.player.hold(reason).await.unwrap();
        } else {
            session.player.park().await.unwrap();
        }
        time::timeout(Duration::from_secs(3), session.discord.settle(index + 1))
            .await
            .unwrap()
            .unwrap();
        let requests = session.discord.requests();
        let notice = &requests[index];
        assert!(
            notice
                .path
                .ends_with(&format!("/channels/{channel}/messages"))
        );
        assert_eq!(notice.body["content"], expected);
        assert_eq!(
            session.player.snapshot().await.unwrap().text_channel_id,
            None
        );
    }
    session.finish().await;
}

#[tokio::test]
async fn an_expired_sleep_timer_leaves_and_reports_to_the_scheduling_channel_once() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue_all(vec![item(1), item(2)], VOICE_CHANNEL)
        .await
        .unwrap();
    time::timeout(Duration::from_secs(3), session.voice.settle(2))
        .await
        .unwrap();
    session
        .player
        .schedule_stop(
            VOICE_CHANNEL,
            88,
            Some(crate::player::StopWhen::At(time::Instant::now())),
        )
        .await
        .unwrap();
    time::timeout(Duration::from_secs(3), session.discord.settle(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        session.voice.actions(),
        [VoiceAction::Stopped, played(1, 50), VoiceAction::Left]
    );
    let notices = session.discord.requests();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].path.ends_with("/channels/88/messages"));
    assert!(
        notices[0].body["content"]
            .as_str()
            .unwrap()
            .contains("Stopped as scheduled")
    );
    assert!(session.player.snapshot().await.unwrap().is_empty());
    session.finish().await;
}

#[tokio::test]
async fn an_expired_idle_hold_gives_up_the_channel() {
    let session = Session::start(Duration::from_millis(80)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;
    session.voice.finish_track().await;

    time::timeout(Duration::from_secs(2), session.voice.settle(4))
        .await
        .expect("the idle hold expired without leaving");
    assert_eq!(
        session.voice.actions()[2..],
        [VoiceAction::Stopped, VoiceAction::Left]
    );
    session.discord.settle(1).await.unwrap();
    let notices = session.discord.requests();
    assert!(notices[0].path.ends_with("/channels/99/messages"));
    assert_eq!(
        notices[0].body["content"],
        "The queue was empty for 15 minutes, so I left the voice channel."
    );
    session.finish().await;
}

#[tokio::test]
async fn a_track_queued_inside_the_idle_window_keeps_the_channel() {
    let session = Session::start(Duration::from_millis(200)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;
    session.voice.finish_track().await;
    session.voice.settle(3).await;

    session
        .player
        .enqueue(item(2), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(5).await;
    time::sleep(Duration::from_millis(400)).await;
    assert!(
        !session.voice.actions().contains(&VoiceAction::Left),
        "the disconnect armed by the first track survived the second"
    );
    session.finish().await;
}

#[tokio::test]
async fn clearing_the_queue_never_reaches_the_voice_channel() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session
        .player
        .enqueue(item(2), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;

    session.player.clear().await.unwrap();
    // Nothing at all: the track carries on and the channel is kept. This is
    // the entire difference between /clear and /stop, and it is invisible
    // at the actor, which reports the same empty pending list either way.
    time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        session.voice.actions(),
        [VoiceAction::Stopped, played(1, 50)]
    );

    // And the cleared track really is gone, so finishing moves to silence
    // rather than to what used to be queued behind it.
    session.voice.finish_track().await;
    session.voice.settle(3).await;
    assert_eq!(session.voice.actions()[2..], [VoiceAction::Stopped]);
    session.finish().await;
}

#[tokio::test]
async fn removing_a_waiting_track_never_reaches_the_voice_channel() {
    let session = Session::start(Duration::from_secs(900)).await;
    for id in 1..=3 {
        session
            .player
            .enqueue(item(id), VOICE_CHANNEL)
            .await
            .unwrap();
    }
    session.voice.settle(2).await;

    session.player.remove(1).await.unwrap();
    time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        session.voice.actions().len(),
        2,
        "removing disturbed playback"
    );

    // The one that was removed is skipped over, and the one behind it plays.
    session.voice.finish_track().await;
    session.voice.settle(4).await;
    assert_eq!(
        session.voice.actions()[2..],
        [VoiceAction::Stopped, played(3, 50)]
    );
    session.finish().await;
}

#[tokio::test]
async fn a_repeating_queue_plays_the_same_track_again() {
    let session = Session::start(Duration::from_millis(80)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;
    session.player.set_repeat(RepeatMode::Single).await.unwrap();

    session.voice.finish_track().await;
    session.voice.settle(4).await;
    assert_eq!(
        session.voice.actions()[2..],
        [VoiceAction::Stopped, played(1, 50)]
    );
    // A cycling queue never runs dry, so the idle hold it would otherwise
    // have armed never fires.
    time::sleep(Duration::from_millis(250)).await;
    assert!(!session.voice.actions().contains(&VoiceAction::Left));
    session.finish().await;
}

#[tokio::test]
async fn an_empty_room_pauses_and_a_return_continues() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;

    // Everyone left: the track is held rather than the session ended, so
    // the queue survives a trip to the kitchen.
    session.player.hold(Hold::Abandoned).await.unwrap();
    session.voice.settle(3).await;
    assert_eq!(session.voice.actions()[2..], [VoiceAction::Paused]);

    session
        .player
        .release(Release::OnlyAbandoned)
        .await
        .unwrap();
    session.voice.settle(4).await;
    assert_eq!(session.voice.actions()[3..], [VoiceAction::Resumed]);
    assert!(
        !session.voice.actions().contains(&VoiceAction::Left),
        "an empty room gave up the channel instead of waiting"
    );
    session.finish().await;
}

#[tokio::test]
async fn stopping_gives_up_the_channel_where_an_empty_queue_does_not() {
    let session = Session::start(Duration::from_secs(900)).await;
    session
        .player
        .enqueue(item(1), VOICE_CHANNEL)
        .await
        .unwrap();
    session.voice.settle(2).await;

    session.player.stop().await.unwrap();
    session.voice.settle(3).await;
    assert_eq!(session.voice.actions()[2..], [VoiceAction::Left]);
    session.finish().await;
}
