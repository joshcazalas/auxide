use std::time::Duration;

use url::Url;

use super::*;

fn playing(player: &GuildPlayerHandle) -> PlaybackId {
    player.playback_target().0.unwrap()
}

fn item(id: u128) -> QueueItem {
    QueueItem {
        queue_id: Uuid::from_u128(id),
        track: TrackMetadata {
            source_id: format!("source-{id}"),
            canonical_url: Url::parse(&format!("https://example.test/{id}")).unwrap(),
            title: format!("Track {id}"),
            channel: None,
            duration: Duration::from_secs(60),
            thumbnail_url: None,
        },
        requested_by: 42,
        response_channel_id: 99,
    }
}

#[tokio::test]
async fn playback_target_is_readable_while_transition_delivery_waits() {
    let (player, mut effects, _actor) = spawn_guild_player(7, 8, 1, 1, Duration::from_secs(30), 50);
    player
        .enqueue_all(vec![item(1), item(2)], 10)
        .await
        .unwrap();
    let initial = player.playback_target();
    let control = player.clone();
    let skip = tokio::spawn(async move { control.skip().await.unwrap() });
    time::timeout(Duration::from_secs(2), async {
        while player.playback_target() == initial {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    effects.recv().await.unwrap();
    skip.await.unwrap();
}

#[tokio::test]
async fn serializes_enqueue_and_advancement() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    let first = item(1);
    let second = item(2);

    let transition = player.enqueue(first.clone(), 10).await.unwrap();
    assert_eq!(transition.directive, PlaybackDirective::Play(first.clone()));
    assert_eq!(transitions.recv().await.unwrap(), transition);
    assert_eq!(
        player
            .enqueue(second.clone(), 10)
            .await
            .unwrap()
            .snapshot
            .len(),
        2
    );

    let transition = player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(
        transition.directive,
        PlaybackDirective::Play(second.clone())
    );
    assert_eq!(transition.snapshot.current, Some(second));
    assert_eq!(transitions.recv().await.unwrap(), transition);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_batch_starts_playing_and_lands_as_one_addition() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    let items = (1..=3).map(item).collect::<Vec<_>>();

    let bulk = player.enqueue_all(items, 10).await.unwrap();
    assert_eq!(bulk.accepted, 3);
    assert_eq!(bulk.refused, 0);
    // Only the first of a batch can start playback, and the snapshot beside
    // it has to describe the whole batch rather than the moment that one
    // item landed.
    assert_eq!(bulk.transition.directive, PlaybackDirective::Play(item(1)));
    assert_eq!(bulk.transition.snapshot.len(), 3);
    assert_eq!(transitions.recv().await.unwrap(), bulk.transition);
    assert!(
        time::timeout(Duration::from_millis(50), transitions.recv())
            .await
            .is_err(),
        "a batch produced more than one directive"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn batch_duration_only_includes_accepted_tracks() {
    for (limit, seconds) in [(2, 120), (3, 420)] {
        let (player, _effects, task) =
            spawn_guild_player(7, limit, 8, 1, Duration::from_secs(30), 50);
        player.enqueue(item(1), 10).await.unwrap();
        let mut short = item(2);
        short.track.duration = Duration::from_secs(120);
        let mut long = item(3);
        long.track.duration = Duration::from_secs(300);
        let batch = player.enqueue_all(vec![short, long], 10).await.unwrap();
        assert_eq!(batch.duration, Duration::from_secs(seconds));
        assert_eq!(batch.accepted, limit - 1);
        assert_eq!(batch.refused, 3 - limit);
        player.shutdown().await.unwrap();
        task.await.unwrap();
    }
}

#[tokio::test]
async fn a_batch_takes_what_fits_and_reports_the_rest() {
    let (player, _transitions, task) = spawn_guild_player(7, 2, 8, 1, Duration::from_secs(30), 50);
    let bulk = player
        .enqueue_all((1..=5).map(item).collect(), 10)
        .await
        .unwrap();
    assert_eq!(bulk.accepted, 2);
    assert_eq!(bulk.refused, 3);
    assert_eq!(bulk.transition.snapshot.len(), 2);

    // With no room at all there is nothing partial to report, so this is
    // the same refusal a single track gets.
    assert_eq!(
        player.enqueue_all(vec![item(9)], 10).await,
        Err(PlayerError::QueueFull { max_tracks: 2 })
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn clearing_empties_the_queue_and_leaves_the_track_playing() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    transitions.recv().await.unwrap();
    for id in 2..=4 {
        player.enqueue(item(id), 10).await.unwrap();
    }

    let cleared = player.clear().await.unwrap();
    assert_eq!(cleared.removed, 3);
    // The difference from stop, which is the whole point of the command.
    assert_eq!(cleared.transition.snapshot.current, Some(item(1)));
    assert_eq!(cleared.transition.snapshot.voice_channel_id, Some(10));
    assert_eq!(cleared.transition.snapshot.pending, []);
    assert_eq!(
        cleared.transition.directive,
        PlaybackDirective::None,
        "clearing the queue disturbed playback"
    );

    // Clearing again has nothing to drop, and still does not stop anything.
    assert_eq!(player.clear().await.unwrap().removed, 0);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn removing_takes_the_track_the_printed_position_names() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    for id in 1..=4 {
        player.enqueue(item(id), 10).await.unwrap();
    }

    // Position one is the first *waiting* track, because the current one is
    // what /skip is for.
    let removed = player.remove(1).await.unwrap();
    assert_eq!(removed.removed, item(2));
    assert_eq!(
        removed.transition.snapshot.pending,
        vec![item(3), item(4)],
        "removing renumbered the wrong way"
    );
    assert_eq!(removed.transition.snapshot.current, Some(item(1)));

    // And the positions shift up, so the same number now names a new track.
    assert_eq!(player.remove(1).await.unwrap().removed, item(3));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn removing_refuses_a_position_that_is_not_there() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();

    for position in [0, 2, 99] {
        assert_eq!(
            player.remove(position).await,
            Err(PlayerError::NoSuchPosition {
                position,
                waiting: 1
            }),
            "accepted position {position}"
        );
    }

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn skipping_your_own_track_never_needs_anybody_else() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();

    // item()'s requester is 42, and a threshold of five would be
    // unreachable — which is the point: your own track ignores it.
    let verdict = player.vote_skip(42, 5).await.unwrap();
    let SkipVerdict::Skipped(outcome) = verdict else {
        panic!("a requester could not skip their own track: {verdict:?}");
    };
    assert_eq!(outcome.skipped, Some(item(1)));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn cutting_somebody_elses_track_short_waits_for_agreement() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();

    assert_eq!(
        player.vote_skip(100, 2).await.unwrap(),
        SkipVerdict::Pending { have: 1, needed: 2 }
    );
    // Voting twice is not an error, and does not count twice.
    assert_eq!(
        player.vote_skip(100, 2).await.unwrap(),
        SkipVerdict::Pending { have: 1, needed: 2 }
    );
    assert!(matches!(
        player.vote_skip(200, 2).await.unwrap(),
        SkipVerdict::Skipped(_)
    ));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn votes_expire_on_departure_and_do_not_return_on_rejoin_or_move() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    let one = SkipVerdict::Pending { have: 1, needed: 2 };
    assert_eq!(player.vote_skip(100, 2).await.unwrap(), one);
    player.retain_voters(10, [42, 200].into()).await.unwrap();
    player
        .retain_voters(10, [42, 100, 200].into())
        .await
        .unwrap();
    assert_eq!(player.vote_skip(200, 2).await.unwrap(), one);
    player.voice_moved(10, Some(11)).await.unwrap();
    assert_eq!(player.vote_skip(300, 2).await.unwrap(), one);
    player.retain_voters(10, [].into()).await.unwrap();
    assert!(matches!(
        player.vote_skip(400, 2).await.unwrap(),
        SkipVerdict::Skipped(_)
    ));
    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn votes_belong_to_the_track_they_were_cast_against() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();
    player.vote_skip(100, 3).await.unwrap();

    // The track it was cast against is gone, so the vote goes with it —
    // otherwise a track could arrive already part-way to being skipped.
    player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(
        player.vote_skip(200, 3).await.unwrap(),
        SkipVerdict::Pending { have: 1, needed: 3 }
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_run_of_waiting_tracks_comes_out_together() {
    let (player, _transitions, task) = spawn_guild_player(7, 9, 8, 1, Duration::from_secs(30), 50);
    for id in 1..=6 {
        player.enqueue(item(id), 10).await.unwrap();
    }

    let removed = player.remove_range(2, 4).await.unwrap();
    assert_eq!(removed.removed, vec![item(3), item(4), item(5)]);
    assert_eq!(removed.transition.snapshot.pending, vec![item(2), item(6)]);
    // The current track is never in range; cutting that short is the vote's
    // business.
    assert_eq!(removed.transition.snapshot.current, Some(item(1)));

    // A run reaching past the end takes what is there, so clearing
    // "everything from here" does not need the queue's length.
    let rest = player.remove_range(1, 99).await.unwrap();
    assert_eq!(rest.removed.len(), 2);
    assert_eq!(rest.transition.snapshot.pending, []);

    assert_eq!(
        player.remove_range(1, 2).await,
        Err(PlayerError::NoSuchPosition {
            position: 1,
            waiting: 0
        })
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn everything_one_person_queued_comes_out_and_nobody_elses() {
    let (player, _transitions, task) = spawn_guild_player(7, 9, 8, 1, Duration::from_secs(30), 50);
    let mine = |id| QueueItem {
        requested_by: 500,
        ..item(id)
    };
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(mine(2), 10).await.unwrap();
    player.enqueue(item(3), 10).await.unwrap();
    player.enqueue(mine(4), 10).await.unwrap();

    let removed = player.remove_requester(500).await.unwrap();
    assert_eq!(removed.removed, vec![mine(2), mine(4)]);
    assert_eq!(removed.transition.snapshot.pending, vec![item(3)]);
    assert_eq!(removed.transition.snapshot.current, Some(item(1)));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn what_played_is_remembered_newest_first_and_bounded() {
    // Enough room for every transition these tracks produce. A full
    // channel stalls the actor, which is the right production behaviour and
    // the wrong thing for a test that never listens to it.
    let (player, _transitions, task) =
        spawn_guild_player(7, 200, 256, 1, Duration::from_secs(30), 50);
    assert_eq!(player.history().await.unwrap(), []);

    for id in 1..=(HISTORY_LENGTH as u128 + 5) {
        player.enqueue(item(id), 10).await.unwrap();
        player.track_finished(playing(&player)).await.unwrap();
    }

    let history = player.history().await.unwrap();
    assert_eq!(history.len(), HISTORY_LENGTH);
    // Newest first, because the thing worth finding is usually the thing
    // that just played.
    assert_eq!(history[0], item(HISTORY_LENGTH as u128 + 5));
    assert_eq!(history[HISTORY_LENGTH - 1], item(6));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_repeated_track_is_not_filed_twice_in_a_row() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.set_repeat(RepeatMode::Single).await.unwrap();

    for _ in 0..4 {
        player.track_finished(playing(&player)).await.unwrap();
    }
    // Otherwise repeating one track would fill the whole history with it.
    assert_eq!(player.history().await.unwrap(), vec![item(1)]);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_skipped_track_is_remembered_too() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();

    player.skip().await.unwrap();
    // Cutting a track short is still having played it, and it is exactly
    // the case somebody wants to find again.
    assert_eq!(player.history().await.unwrap(), vec![item(1)]);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn leaving_gives_up_the_channel_and_keeps_the_queue() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();
    transitions.recv().await.unwrap();

    let parked = player.park().await.unwrap();
    assert_eq!(parked.directive, PlaybackDirective::Disconnect);
    // The whole difference from stopping: the queue is still there.
    assert_eq!(parked.snapshot.len(), 2);
    assert_eq!(parked.snapshot.voice_channel_id, None);
    assert!(parked.snapshot.paused());
    assert_eq!(transitions.recv().await.unwrap(), parked);

    // Coming back starts the current track again rather than resuming it:
    // the connection it was playing through is gone, so there is no
    // position left to resume to.
    let rejoined = player.join(11).await.unwrap();
    assert_eq!(rejoined.directive, PlaybackDirective::Play(item(1)));
    assert_eq!(rejoined.snapshot.voice_channel_id, Some(11));
    assert!(!rejoined.snapshot.paused());

    assert_eq!(player.park().await.unwrap().snapshot.len(), 2);
    assert_eq!(player.park().await, Err(PlayerError::NotConnected));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn joining_with_nothing_queued_waits_like_an_emptied_queue() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_millis(80), 50);

    let joined = player.join(10).await.unwrap();
    assert_eq!(joined.directive, PlaybackDirective::Join(10));
    assert_eq!(transitions.recv().await.unwrap(), joined);

    // Being asked to be present is not a reason to stay for ever.
    let idle = time::timeout(Duration::from_secs(1), transitions.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(idle.directive, PlaybackDirective::IdleDisconnect(None));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn playing_something_brings_a_parked_queue_back_instead_of_queueing_into_silence() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    let held = item(1);
    player.enqueue(held.clone(), 10).await.unwrap();
    transitions.recv().await.unwrap();

    let parked = player.park().await.unwrap();
    assert_eq!(parked.directive, PlaybackDirective::Disconnect);
    assert_eq!(transitions.recv().await.unwrap(), parked);

    // A parked session still holds the track it was on, so asking whether
    // one exists answers that something is already playing when nothing is.
    // /play then queued behind a track nobody could hear, on a connection
    // nobody held, and reported a position in a queue that would never
    // advance — no directive reached the worker, so Auxide simply never
    // came back and never said why.
    let added = item(2);
    let resumed = player.enqueue(added.clone(), 10).await.unwrap();
    assert_eq!(
        resumed.directive,
        PlaybackDirective::Play(held.clone()),
        "/play left the session parked"
    );
    assert_eq!(transitions.recv().await.unwrap(), resumed);
    // /leave promised to keep the queue, so what was held resumes and the
    // track just asked for waits its turn rather than displacing it.
    assert_eq!(resumed.snapshot.current, Some(held));
    assert_eq!(resumed.snapshot.len(), 2);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_external_move_changes_the_room_for_queue_operations() {
    let (player, mut transitions, _task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_secs(60), 50);
    player.enqueue(item(1), 10).await.unwrap();
    transitions.recv().await.unwrap();
    let first_attempt = playing(&player);
    player.voice_moved(10, Some(20)).await.unwrap();
    assert_eq!(playing(&player), first_attempt);
    player.voice_moved(10, None).await.unwrap();
    assert!(matches!(
        player.enqueue(item(2), 10).await,
        Err(PlayerError::VoiceChannelConflict { channel_id: 20 })
    ));
    player.enqueue(item(2), 20).await.unwrap();
    player.voice_moved(20, None).await.unwrap();
    let parked = player.snapshot().await.unwrap();
    assert_eq!(parked.voice_channel_id, None);
    assert_eq!(parked.len(), 2);

    let restarted = player.join(20).await.unwrap();
    assert_ne!(restarted.playback_id, first_attempt);
    let late = player
        .preparation_failed(first_attempt, true)
        .await
        .unwrap();
    assert_eq!(late.directive, PlaybackDirective::None);
    assert_eq!(late.snapshot, restarted.snapshot);
    let next = player.track_finished(restarted.playback_id).await.unwrap();
    assert_eq!(next.snapshot.current, Some(item(2)));
    assert_eq!(player.history().await.unwrap(), [item(1)]);
}

#[tokio::test]
async fn a_parked_queue_expiring_never_claims_to_have_left_a_channel() {
    let idle_timeout = Duration::from_millis(200);
    let (player, mut transitions, task) = spawn_guild_player(7, 5, 8, 1, idle_timeout, 50);
    player.enqueue(item(1), 10).await.unwrap();
    transitions.recv().await.unwrap();
    player.park().await.unwrap();
    transitions.recv().await.unwrap();

    // The countdown /leave arms is the same one an idle channel runs, and
    // the two used to end identically — so a quarter of an hour after
    // somebody dismissed Auxide, the room was told it had just left a voice
    // channel it had not been in since. Letting go of a kept queue is what
    // actually happened, and it is what gets said.
    let expired = time::timeout(Duration::from_secs(1), transitions.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expired.directive, PlaybackDirective::IdleExpired);
    assert_eq!(expired.snapshot.text_channel_id, Some(99));
    assert_eq!(player.snapshot().await.unwrap().text_channel_id, None);
    assert_eq!(expired.snapshot.len(), 0);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_parked_session_that_kept_nothing_has_nothing_to_report() {
    let idle_timeout = Duration::from_millis(200);
    let (player, mut transitions, task) = spawn_guild_player(7, 5, 8, 1, idle_timeout, 50);
    player.join(10).await.unwrap();
    transitions.recv().await.unwrap();
    player.park().await.unwrap();
    transitions.recv().await.unwrap();

    // Dismissed with an empty queue, so nothing was promised and nothing
    // was lost. Announcing an expiry here would be the same mistake as
    // announcing a departure — inventing an event, only in the other
    // direction.
    assert!(
        time::timeout(idle_timeout * 4, transitions.recv())
            .await
            .is_err(),
        "an empty parked session announced something expiring"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn joining_a_channel_auxide_is_already_in_leaves_the_track_alone() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    let playing = item(1);
    player.enqueue(playing.clone(), 10).await.unwrap();
    transitions.recv().await.unwrap();

    // Coming back restarts the current track, which is right when the
    // connection it was playing through is gone and wrong when everybody is
    // still listening to it. Typed by somebody already in the channel, this
    // used to cut the song off and start it again for the whole room.
    assert!(matches!(
        player.join(10).await,
        Err(PlayerError::AlreadyConnected)
    ));
    assert!(
        time::timeout(Duration::from_millis(100), transitions.recv())
            .await
            .is_err(),
        "/join into the channel it already holds disturbed playback"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn votes_against_a_track_do_not_survive_it_starting_over() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    transitions.recv().await.unwrap();
    assert_eq!(
        player.vote_skip(1, 3).await.unwrap(),
        SkipVerdict::Pending { have: 1, needed: 3 }
    );

    player.park().await.unwrap();
    transitions.recv().await.unwrap();
    player.join(11).await.unwrap();
    transitions.recv().await.unwrap();

    // Parking and coming back is the one way what is playing changes
    // without going through advance or clear, and it restarts the track
    // from zero. A vote banked against the performance that is now over
    // would count towards cutting short the one that just began.
    assert_eq!(
        player.vote_skip(2, 3).await.unwrap(),
        SkipVerdict::Pending { have: 1, needed: 3 },
        "a vote survived the track it was cast against"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_batch_says_how_much_of_it_did_not_fit() {
    // Three slots, five offered. The two that did not fit have to be
    // counted, because the caller reports them and cannot work them out:
    // the queue was already partly full, so `offered - accepted` is the
    // only place that number exists.
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    let bulk = player
        .enqueue_all((1..=5).map(item).collect(), 10)
        .await
        .unwrap();
    assert_eq!(bulk.accepted, 3);
    assert_eq!(
        bulk.refused, 2,
        "the tracks that did not fit went uncounted"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn what_the_room_has_heard_outlives_the_queue_that_played_it() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    let heard = item(1);
    player.enqueue(heard.clone(), 10).await.unwrap();
    player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(player.history().await.unwrap().len(), 1);

    // `/stop` ends the session and clears the queue. It does not erase what
    // the room already heard: ending playback is one of the two moments
    // somebody reaches for the track from earlier, and a record wiped by
    // the thing that ended the session would never be there for it. Pinned
    // because `clear` drops everything else, so this reads as an oversight
    // until something says it is not.
    player.stop().await.unwrap();
    let history = player.history().await.unwrap();
    assert_eq!(history.len(), 1, "stopping erased what had played");
    assert_eq!(history[0].queue_id, heard.queue_id);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn only_a_start_nobody_asked_for_is_left_to_the_announcement() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);

    // Queueing into a silent session starts the track at once, and the
    // reply to that command names it. Announcing it as well put the same
    // card in the same channel twice, seconds apart, every single time
    // somebody started playing something.
    let first = item(1);
    let started = player.enqueue(first.clone(), 10).await.unwrap();
    assert!(matches!(started.directive, PlaybackDirective::Play(_)));
    assert!(
        started.start_is_answered,
        "the reply already named this one"
    );

    // A track queued behind it is added, not started, so nothing has named
    // it yet — and when the queue reaches it, the announcement is the only
    // thing that will.
    let queued = player.enqueue(item(2), 10).await.unwrap();
    assert_eq!(queued.directive, PlaybackDirective::None);
    let advanced = player.track_finished(playing(&player)).await.unwrap();
    assert!(matches!(advanced.directive, PlaybackDirective::Play(_)));
    assert!(
        !advanced.start_is_answered,
        "the queue moving on was left unannounced"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn coming_back_to_a_parked_queue_is_answered_by_the_command() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.park().await.unwrap();

    // Both ways back in reply by naming the track they are starting again,
    // so the announcement would be the second time the room was told.
    let rejoined = player.join(10).await.unwrap();
    assert!(matches!(rejoined.directive, PlaybackDirective::Play(_)));
    assert!(rejoined.start_is_answered);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_track_coming_round_again_is_announced_like_any_other() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    let only = item(1);
    let started = player.enqueue(only.clone(), 10).await.unwrap();
    assert!(started.start_is_answered);
    player.set_repeat(RepeatMode::Single).await.unwrap();

    // The same track, but a different occasion of it starting, and this
    // time nobody ran a command and is waiting to be told. Had this been
    // recorded against the track rather than against the transition, a
    // repeating queue would have gone silent after its first play.
    let again = player.track_finished(started.playback_id).await.unwrap();
    assert_ne!(again.playback_id, started.playback_id);
    let stale = player.track_failed(started.playback_id).await.unwrap();
    assert_eq!(stale.directive, PlaybackDirective::None);
    assert_eq!(stale.playback_id, again.playback_id);
    assert!(matches!(again.directive, PlaybackDirective::Play(_)));
    assert!(
        !again.start_is_answered,
        "a repeat kept the first play's answer"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn somebody_returning_lifts_only_the_hold_the_empty_room_put_there() {
    let (player, _transitions, task) = spawn_guild_player(7, 5, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();

    // The room emptied, so anybody walking back in continues it.
    player.hold(Hold::Abandoned).await.unwrap();
    let returned = player.release(Release::OnlyAbandoned).await.unwrap();
    assert_eq!(returned.directive, PlaybackDirective::Resume);
    assert!(!returned.snapshot.paused());

    // A pause somebody asked for survives being alone and coming back: it
    // is theirs to undo, not the room's.
    player.hold(Hold::Requested).await.unwrap();
    let ignored = player.release(Release::OnlyAbandoned).await.unwrap();
    assert_eq!(ignored.directive, PlaybackDirective::None);
    assert!(
        ignored.snapshot.paused(),
        "somebody walking in undid a pause"
    );
    assert_eq!(
        player.release(Release::Anything).await.unwrap().directive,
        PlaybackDirective::Resume
    );

    // And walking into a room nobody had left changes nothing at all.
    assert_eq!(
        player
            .release(Release::OnlyAbandoned)
            .await
            .unwrap()
            .directive,
        PlaybackDirective::None
    );
    assert_eq!(
        player.release(Release::Anything).await,
        Err(PlayerError::NotPaused)
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn rejects_tracks_at_the_total_queue_bound() {
    let (player, _transitions, task) = spawn_guild_player(7, 2, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();
    assert_eq!(
        player.enqueue(item(3), 10).await,
        Err(PlayerError::QueueFull { max_tracks: 2 })
    );
    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn ignores_stale_track_completion_after_skip() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    let first = item(1);
    let second = item(2);
    player.enqueue(first.clone(), 10).await.unwrap();
    player.enqueue(second.clone(), 10).await.unwrap();

    let previous = playing(&player);
    let skipped = player.skip().await.unwrap();
    assert_eq!(skipped.skipped, Some(first.clone()));
    assert_eq!(
        skipped.transition.directive,
        PlaybackDirective::Replace(second.clone())
    );
    let stale = player.track_finished(previous).await.unwrap();
    assert_eq!(stale.directive, PlaybackDirective::None);
    assert_eq!(stale.snapshot.current, Some(second));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn shuffle_never_moves_the_current_track() {
    let (player, _transitions, task) = spawn_guild_player(7, 6, 8, 9, Duration::from_secs(30), 50);
    let current = item(1);
    player.enqueue(current.clone(), 10).await.unwrap();
    for id in 2..=6 {
        player.enqueue(item(id), 10).await.unwrap();
    }

    let shuffled = player
        .shuffle(ShuffleChange::Reorder)
        .await
        .unwrap()
        .snapshot;
    assert_eq!(shuffled.current, Some(current));
    assert_eq!(shuffled.pending.len(), 5);
    let mut ids = shuffled
        .pending
        .iter()
        .map(|queued| queued.queue_id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(ids, (2..=6).map(Uuid::from_u128).collect::<Vec<_>>());

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn repeating_one_track_replays_it_but_never_blocks_a_skip() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();
    player.set_repeat(RepeatMode::Single).await.unwrap();

    let replayed = player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(replayed.directive, PlaybackDirective::Play(item(1)));
    assert_eq!(replayed.snapshot.pending.len(), 1);

    // Asking to move on has to move on, or the command would do nothing at
    // all for as long as the mode is set.
    let skipped = player.skip().await.unwrap();
    assert_eq!(
        skipped.transition.directive,
        PlaybackDirective::Replace(item(2))
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn repeating_everything_cycles_and_never_runs_dry() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 3, 8, 1, Duration::from_millis(50), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();
    transitions.recv().await.unwrap();
    player.set_repeat(RepeatMode::All).await.unwrap();

    let second = player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(second.directive, PlaybackDirective::Play(item(2)));
    let first_again = player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(first_again.directive, PlaybackDirective::Play(item(1)));
    assert_eq!(first_again.snapshot.len(), 2);

    // A cycling queue never empties, so the idle countdown that an emptied
    // one arms is never reached.
    assert!(
        time::timeout(Duration::from_millis(200), transitions.recv())
            .await
            .unwrap()
            .is_some_and(|transition| !matches!(
                transition.directive,
                PlaybackDirective::IdleDisconnect(_)
            ))
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn shuffle_mode_outlives_the_tracks_it_reorders() {
    let (player, _transitions, task) = spawn_guild_player(7, 6, 8, 9, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    let enabled = player.shuffle(ShuffleChange::Enable).await.unwrap();
    assert!(enabled.snapshot.shuffle);

    for id in 2..=5 {
        player.enqueue(item(id), 10).await.unwrap();
    }
    // The one-shot reorder rearranges what is waiting; the mode decides how
    // the next track is picked, so anything queued later is still shuffled.
    let mut seen = Vec::new();
    for _ in 0..4 {
        let ending = playing(&player);
        let next = player.track_finished(ending).await.unwrap();
        seen.push(next.snapshot.current.unwrap().queue_id);
    }
    seen.sort_unstable();
    assert_eq!(seen, (2..=5).map(Uuid::from_u128).collect::<Vec<_>>());

    assert!(
        !player
            .shuffle(ShuffleChange::Toggle)
            .await
            .unwrap()
            .snapshot
            .shuffle
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn ending_a_session_forgets_how_that_queue_was_being_played() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.set_repeat(RepeatMode::All).await.unwrap();
    player.shuffle(ShuffleChange::Enable).await.unwrap();
    player.set_volume(30).await.unwrap();

    let stopped = player.stop().await.unwrap();
    assert_eq!(stopped.snapshot.repeat, RepeatMode::Off);
    assert!(!stopped.snapshot.shuffle);
    // Volume is about the room's ears rather than about this queue, so it
    // is the one setting that survives.
    assert_eq!(stopped.snapshot.volume_percent, 30);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_fresh_join_owns_its_announcement_channel_until_the_final_notice() {
    let (player, mut effects, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_millis(50), 50);
    player.enqueue(item(1), 10).await.unwrap();
    effects.recv().await.unwrap();
    let stopped = player.stop().await.unwrap();
    effects.recv().await.unwrap();
    assert_eq!(stopped.snapshot.text_channel_id, None);
    let joined = player.join_from(11, Some(77)).await.unwrap();
    assert_eq!(joined.snapshot.text_channel_id, Some(77));
    effects.recv().await.unwrap();
    let idle = time::timeout(Duration::from_secs(1), effects.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(idle.directive, PlaybackDirective::IdleDisconnect(None));
    assert_eq!(idle.snapshot.text_channel_id, Some(77));
    assert_eq!(player.snapshot().await.unwrap().text_channel_id, None);
    assert_eq!(
        player.join(12).await.unwrap().snapshot.text_channel_id,
        None
    );
    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn stop_clears_everything_atomically() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();
    let transition = player.stop().await.unwrap();
    assert_eq!(transition.directive, PlaybackDirective::StopAndDisconnect);
    assert!(transition.snapshot.is_empty());

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_exhausted_queue_holds_the_channel_until_the_idle_deadline() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 2, 8, 1, Duration::from_millis(20), 50);
    let first = item(1);
    player.enqueue(first.clone(), 10).await.unwrap();
    assert!(matches!(
        transitions.recv().await.unwrap().directive,
        PlaybackDirective::Play(_)
    ));

    let completed = player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(completed.directive, PlaybackDirective::Stop);
    assert_eq!(completed.snapshot.voice_channel_id, Some(10));
    assert_eq!(transitions.recv().await.unwrap(), completed);

    let idle = time::timeout(Duration::from_secs(1), transitions.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(idle.directive, PlaybackDirective::IdleDisconnect(None));
    assert_eq!(idle.snapshot.voice_channel_id, None);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn every_played_track_restarts_the_idle_countdown() {
    let idle_timeout = Duration::from_millis(200);
    let (player, mut transitions, task) = spawn_guild_player(7, 3, 8, 1, idle_timeout, 50);
    let first = item(1);
    player.enqueue(first.clone(), 10).await.unwrap();
    transitions.recv().await.unwrap();
    player.track_finished(playing(&player)).await.unwrap();
    transitions.recv().await.unwrap();

    // Queueing inside the idle window has to cancel the pending disconnect
    // rather than leave it armed, or the channel would drop mid-track.
    let second = item(2);
    player.enqueue(second.clone(), 10).await.unwrap();
    assert!(matches!(
        transitions.recv().await.unwrap().directive,
        PlaybackDirective::Play(_)
    ));
    assert!(
        time::timeout(idle_timeout * 2, transitions.recv())
            .await
            .is_err(),
        "the disconnect armed by the first track survived the second"
    );

    player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(
        transitions.recv().await.unwrap().directive,
        PlaybackDirective::Stop
    );
    let idle = time::timeout(Duration::from_secs(1), transitions.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(idle.directive, PlaybackDirective::IdleDisconnect(None));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_stop_invalidates_the_held_room_before_voice_finishes_leaving() {
    let (player, _effects, _task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    player.join(10).await.unwrap();
    player.set_connection(Some(10));
    player.stop().await.unwrap();
    player.enqueue(item(1), 10).await.unwrap();
    let skipped = player.skip().await.unwrap();
    assert_eq!(skipped.transition.snapshot.voice_channel_id, None);
    player.join(10).await.unwrap();
}

#[tokio::test]
async fn skipping_the_last_track_holds_the_channel() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    let current = item(1);
    player.enqueue(current.clone(), 10).await.unwrap();
    assert!(matches!(
        transitions.recv().await.unwrap().directive,
        PlaybackDirective::Play(_)
    ));

    player.set_connection(Some(10));
    let outcome = player.skip().await.unwrap();
    assert_eq!(outcome.skipped, Some(current));
    assert_eq!(outcome.transition.directive, PlaybackDirective::Stop);
    assert_eq!(outcome.transition.snapshot.voice_channel_id, Some(10));
    assert_eq!(transitions.recv().await.unwrap(), outcome.transition);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_held_track_counts_down_and_a_resumed_one_stops_counting() {
    let idle_timeout = Duration::from_millis(200);
    let (player, mut transitions, task) = spawn_guild_player(7, 3, 8, 1, idle_timeout, 50);
    let current = item(1);
    player.enqueue(current.clone(), 10).await.unwrap();
    transitions.recv().await.unwrap();

    // Holding a track leaves nothing playing to a channel people may have
    // walked out of, so it has to be counted down like an empty queue.
    let paused = player.hold(Hold::Requested).await.unwrap();
    assert_eq!(paused.directive, PlaybackDirective::Pause);
    assert!(paused.snapshot.paused());
    assert_eq!(transitions.recv().await.unwrap(), paused);

    let resumed = player.release(Release::Anything).await.unwrap();
    assert_eq!(resumed.directive, PlaybackDirective::Resume);
    assert!(!resumed.snapshot.paused());
    assert_eq!(transitions.recv().await.unwrap(), resumed);
    assert!(
        time::timeout(idle_timeout * 2, transitions.recv())
            .await
            .is_err(),
        "the countdown armed by the pause outlived the resume"
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_forgotten_pause_ends_the_session() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 3, 8, 1, Duration::from_millis(50), 50);
    let current = item(1);
    player.enqueue(current.clone(), 10).await.unwrap();
    transitions.recv().await.unwrap();
    player.hold(Hold::Requested).await.unwrap();
    transitions.recv().await.unwrap();

    let idle = time::timeout(Duration::from_secs(1), transitions.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        idle.directive,
        PlaybackDirective::IdleDisconnect(Some(Hold::Requested))
    );
    // Leaving with a track still held would keep a current track and a
    // paused flag for a session with no voice channel to play them in.
    assert!(idle.snapshot.is_empty());
    assert!(!idle.snapshot.paused());
    assert_eq!(idle.snapshot.voice_channel_id, None);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn queueing_beside_a_held_track_leaves_it_held() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.hold(Hold::Requested).await.unwrap();

    let queued = player.enqueue(item(2), 10).await.unwrap();
    assert!(queued.snapshot.paused(), "adding to a queue resumed it");
    assert_eq!(queued.snapshot.pending.len(), 1);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn a_preparation_failure_cannot_resume_an_empty_room() {
    let (player, _effects, _actor) = spawn_guild_player(7, 8, 16, 1, Duration::from_secs(30), 50);
    player.join(10).await.unwrap();
    player
        .enqueue_all(vec![item(1), item(2)], 10)
        .await
        .unwrap();
    player.hold(Hold::Abandoned).await.unwrap();
    let next = player
        .preparation_failed(playing(&player), false)
        .await
        .unwrap();
    assert_eq!(next.snapshot.current, Some(item(2)));
    assert_eq!(next.snapshot.hold, Some(Hold::Abandoned));
    let back = player.release(Release::OnlyAbandoned).await.unwrap();
    assert_eq!(back.directive, PlaybackDirective::Resume);
}

#[tokio::test]
async fn a_hold_belongs_to_the_track_it_was_placed_on() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    player.enqueue(item(2), 10).await.unwrap();
    player.hold(Hold::Requested).await.unwrap();

    let skipped = player.skip().await.unwrap();
    assert!(!skipped.transition.snapshot.paused());
    assert_eq!(skipped.transition.snapshot.current, Some(item(2)));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn pausing_refuses_the_states_it_is_already_in() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    assert_eq!(
        player.hold(Hold::Requested).await,
        Err(PlayerError::NothingPlaying)
    );
    player.enqueue(item(1), 10).await.unwrap();
    assert_eq!(
        player.release(Release::Anything).await,
        Err(PlayerError::NotPaused)
    );
    player.hold(Hold::Requested).await.unwrap();
    assert_eq!(
        player.hold(Hold::Requested).await,
        Err(PlayerError::AlreadyPaused)
    );

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn volume_is_bounded_and_outlives_the_session_that_set_it() {
    let (player, _transitions, task) = spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    assert_eq!(player.snapshot().await.unwrap().volume_percent, 50);
    for level in [0, MAX_VOLUME_PERCENT + 1] {
        assert_eq!(
            player.set_volume(level).await,
            Err(PlayerError::VolumeOutOfRange {
                max_percent: MAX_VOLUME_PERCENT
            })
        );
    }

    let set = player.set_volume(30).await.unwrap();
    assert_eq!(set.directive, PlaybackDirective::SetVolume);
    assert_eq!(set.snapshot.volume_percent, 30);
    // A level is set once and meant for the evening, so ending a session
    // does not take it back to the configured default.
    player.stop().await.unwrap();
    assert_eq!(player.snapshot().await.unwrap().volume_percent, 30);

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn skipping_an_idle_session_changes_nothing() {
    let (player, mut transitions, task) =
        spawn_guild_player(7, 3, 8, 1, Duration::from_secs(30), 50);
    let current = item(1);
    player.enqueue(current.clone(), 10).await.unwrap();
    transitions.recv().await.unwrap();
    player.track_finished(playing(&player)).await.unwrap();
    transitions.recv().await.unwrap();

    let outcome = player.skip().await.unwrap();
    assert_eq!(outcome.skipped, None);
    assert_eq!(outcome.transition.directive, PlaybackDirective::None);
    assert_eq!(outcome.transition.snapshot.voice_channel_id, Some(10));

    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn an_outage_preserves_requests_accepted_during_recovery() {
    let (player, _effects, task) = spawn_guild_player(7, 2, 8, 1, Duration::from_secs(30), 50);
    player
        .enqueue_all(vec![item(1), item(2)], 10)
        .await
        .unwrap();
    player
        .preparation_failed(playing(&player), false)
        .await
        .unwrap();
    player.enqueue(item(3), 10).await.unwrap();
    let parked = player
        .preparation_failed(playing(&player), false)
        .await
        .unwrap();
    assert_eq!(parked.directive, PlaybackDirective::Disconnect);
    assert_eq!(parked.snapshot.current, Some(item(2)));
    assert_eq!(parked.snapshot.pending, [item(3)]);
    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn unavailable_resolver_parks_even_a_single_track() {
    let (player, _transitions, task) = spawn_guild_player(7, 2, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    let parked = player
        .preparation_failed(playing(&player), true)
        .await
        .unwrap();
    assert_eq!(parked.directive, PlaybackDirective::Disconnect);
    assert_eq!(parked.snapshot.current, Some(item(1)));
    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn rejects_cross_channel_enqueue_while_active() {
    let (player, _transitions, task) = spawn_guild_player(7, 2, 8, 1, Duration::from_secs(30), 50);
    player.enqueue(item(1), 10).await.unwrap();
    assert_eq!(
        player.enqueue(item(2), 11).await,
        Err(PlayerError::VoiceChannelConflict { channel_id: 10 })
    );
    player.shutdown().await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn late_join_errors_cannot_park_a_retry_in_the_same_room() {
    for with_track in [false, true] {
        let (player, _effects, _actor) =
            spawn_guild_player(7, 8, 16, 1, Duration::from_secs(30), 50);
        let first = player.join(10).await.unwrap();
        player.stop().await.unwrap();
        let next = if with_track {
            player.enqueue(item(2), 10).await.unwrap()
        } else {
            player.join(10).await.unwrap()
        };
        assert!(player.park_in(10, first.playback_id).await.is_err());
        assert_eq!(player.snapshot().await.unwrap(), next.snapshot);
        assert!(player.park_in(10, next.playback_id).await.is_ok());
    }
}

#[tokio::test]
async fn a_move_authorized_before_a_voice_transfer_does_not_change_the_new_queue() {
    let (player, _effects, _task) = spawn_guild_player(1, 8, 8, 1, Duration::from_secs(60), 50);
    player
        .enqueue_all((1..=3).map(item).collect(), 10)
        .await
        .unwrap();
    player.voice_moved(10, Some(11)).await.unwrap();
    assert_eq!(
        player.move_track(1, 2, 10).await,
        Err(PlayerError::NotConnected)
    );
    player.park().await.unwrap();
    assert_eq!(
        player.move_track(1, 2, 11).await,
        Err(PlayerError::NotConnected)
    );
    assert_eq!(player.snapshot().await.unwrap().pending, [item(2), item(3)]);
}

#[tokio::test]
async fn moves_use_final_positions_and_leave_the_playing_track_and_votes_alone() {
    let (player, _effects, _task) = spawn_guild_player(1, 30, 8, 1, Duration::from_secs(60), 50);
    player
        .enqueue_all((1..=24).map(item).collect(), 10)
        .await
        .unwrap();
    let before = player.snapshot().await.unwrap();
    let _ = player.vote_skip(81, 2).await.unwrap();
    let moved = player.move_track(22, 1, 10).await.unwrap();
    assert_eq!(moved.pending[0], item(23));
    assert_eq!(moved.pending[1..22], before.pending[..21]);
    assert_eq!(player.move_track(1, 22, 10).await.unwrap(), before);
    for (from, to) in [(1, 1), (0, 1), (1, 0), (24, 1), (1, 24)] {
        assert!(player.move_track(from, to, 10).await.is_err());
        assert_eq!(player.snapshot().await.unwrap(), before);
    }
    assert!(matches!(
        player.vote_skip(82, 2).await.unwrap(),
        SkipVerdict::Skipped(_)
    ));
}

#[tokio::test]
async fn even_empty_queues_have_a_distinct_identity_after_guild_reinstallation() {
    let start = || spawn_guild_player(1, 8, 16, 1, Duration::from_secs(60), 50);
    let (original, _effects, _task) = start();
    let before = original.snapshot().await.unwrap();
    original.shutdown().await.unwrap();
    let (replacement, _effects, _task) = start();
    let after = replacement.snapshot().await.unwrap();
    assert!(before.is_empty() && after.is_empty());
    assert_ne!(before.playback_id, after.playback_id);
}

#[tokio::test]
async fn next_choices_cannot_restart_a_session_after_leave_or_stop() {
    let (player, _effects, _task) = spawn_guild_player(1, 8, 16, 1, Duration::from_secs(60), 50);
    let empty = Placement::Next(player.snapshot().await.unwrap().playback_id, None);
    player.enqueue(item(1), 10).await.unwrap();
    let active = Placement::Next(playing(&player), Some(10));
    player.park().await.unwrap();
    assert_eq!(
        player
            .enqueue_checked(item(2), 10, active, Duplicates::Warn)
            .await,
        Err(PlayerError::TrackChanged)
    );
    let parked = Placement::Next(playing(&player), None);
    let resumed = player
        .enqueue_checked(item(3), 10, parked, Duplicates::Warn)
        .await
        .unwrap();
    assert_eq!(resumed.snapshot.current, Some(item(1)));
    assert_eq!(resumed.snapshot.pending, [item(3)]);
    player.stop().await.unwrap();
    assert_eq!(
        player
            .enqueue_checked(item(4), 10, empty, Duplicates::Warn)
            .await,
        Err(PlayerError::TrackChanged)
    );
    assert!(player.snapshot().await.unwrap().is_empty());
}

#[tokio::test]
async fn next_requests_are_atomic_and_bound_to_the_original_playback() {
    let (player, _effects, _task) = spawn_guild_player(1, 4, 16, 1, Duration::from_secs(60), 50);
    player
        .enqueue_checked(
            item(1),
            10,
            Placement::Next(player.snapshot().await.unwrap().playback_id, None),
            Duplicates::Warn,
        )
        .await
        .unwrap();
    let next = Placement::Next(playing(&player), Some(10));
    player.enqueue(item(2), 10).await.unwrap();
    player.hold(Hold::Requested).await.unwrap();
    for id in [3, 4] {
        player
            .enqueue_checked(item(id), 10, next, Duplicates::Warn)
            .await
            .unwrap();
    }
    let snapshot = player.snapshot().await.unwrap();
    assert_eq!(snapshot.pending, [item(4), item(3), item(2)]);
    assert!(snapshot.paused());
    assert!(matches!(
        player
            .enqueue_checked(item(5), 10, next, Duplicates::Warn)
            .await,
        Err(PlayerError::QueueFull { .. })
    ));
    player.skip().await.unwrap();
    assert_eq!(player.snapshot().await.unwrap().current, Some(item(4)));
    assert_eq!(
        player
            .enqueue_checked(item(6), 10, next, Duplicates::Warn)
            .await,
        Err(PlayerError::TrackChanged)
    );
    let next = Placement::Next(playing(&player), Some(10));
    player.shuffle(ShuffleChange::Enable).await.unwrap();
    assert_eq!(
        player
            .enqueue_checked(item(7), 10, next, Duplicates::Warn)
            .await,
        Err(PlayerError::OrderConflict)
    );
    player.shuffle(ShuffleChange::Disable).await.unwrap();
    player.set_repeat(RepeatMode::Single).await.unwrap();
    assert_eq!(
        player
            .enqueue_checked(item(8), 10, next, Duplicates::Warn)
            .await,
        Err(PlayerError::OrderConflict)
    );
    assert_eq!(player.snapshot().await.unwrap().pending, [item(3), item(2)]);
}

#[tokio::test]
async fn appends_survive_track_changes_but_not_a_stop_and_refill() {
    let (player, _effects, _task) = spawn_guild_player(1, 8, 16, 1, Duration::from_secs(60), 50);
    let session = player.queue_session();
    let append = Placement::Back(session);
    player
        .enqueue_all(vec![item(1), item(2)], 10)
        .await
        .unwrap();
    player.skip().await.unwrap();
    player
        .enqueue_checked(item(3), 10, append, Duplicates::Warn)
        .await
        .unwrap();
    player.stop().await.unwrap();
    player.enqueue(item(4), 10).await.unwrap();
    assert_eq!(
        player
            .enqueue_checked(item(5), 10, append, Duplicates::Warn)
            .await,
        Err(PlayerError::SessionChanged)
    );
    assert_eq!(
        player
            .enqueue_batch(vec![item(6)], 10, false, session)
            .await,
        Err(PlayerError::SessionChanged)
    );
    let snapshot = player.snapshot().await.unwrap();
    assert_eq!(snapshot.current, Some(item(4)));
    assert_eq!(snapshot.pending, []);
}

#[tokio::test]
async fn duplicate_checks_are_atomic_and_confirmations_expire_on_replacement() {
    let (player, _effects, _task) = spawn_guild_player(1, 5, 16, 1, Duration::from_secs(60), 50);
    let append = Placement::Back(player.queue_session());
    let submit = || player.enqueue_checked(item(1), 10, append, Duplicates::Warn);
    let (first, second) = tokio::join!(submit(), submit());
    let rejected = match (first, second) {
        (Ok(_), Err(error)) | (Err(error), Ok(_)) => error,
        other => panic!("unexpected results {other:?}"),
    };
    let PlayerError::Duplicate {
        position: 0,
        requester: 42,
        playback,
        channel,
    } = rejected
    else {
        panic!("wrong duplicate")
    };
    let confirmed = Duplicates::Confirm(playback, channel);
    player
        .enqueue_checked(item(1), 10, append, confirmed)
        .await
        .unwrap();
    player.skip().await.unwrap();
    assert_eq!(
        player.enqueue_checked(item(1), 10, append, confirmed).await,
        Err(PlayerError::TrackChanged)
    );
    let mut other = item(2);
    other.track.title.clone_from(&item(1).track.title);
    player
        .enqueue_checked(other, 10, append, Duplicates::Warn)
        .await
        .unwrap();
    assert!(matches!(
        player
            .enqueue_checked(item(2), 10, append, Duplicates::Warn)
            .await,
        Err(PlayerError::Duplicate { position: 1, .. })
    ));
}

#[tokio::test]
async fn batch_duplicates_are_optional_and_filtered_before_truncation() {
    let (player, _effects, _task) = spawn_guild_player(1, 5, 16, 1, Duration::from_secs(60), 50);
    let kept = player
        .enqueue_all(vec![item(1), item(1)], 10)
        .await
        .unwrap();
    assert_eq!(
        (kept.accepted, kept.duplicates, kept.skipped_duplicates),
        (2, 1, 0)
    );
    let skipped = player
        .enqueue_batch(
            vec![item(1), item(2), item(2), item(3), item(4), item(5)],
            10,
            true,
            player.queue_session(),
        )
        .await
        .unwrap();
    assert_eq!(
        (
            skipped.accepted,
            skipped.skipped_duplicates,
            skipped.refused
        ),
        (3, 2, 1)
    );
    assert_eq!(
        skipped.transition.snapshot.pending,
        [item(1), item(2), item(3), item(4)]
    );
}

#[tokio::test]
async fn scheduled_end_precedes_repeat_skip_and_failure_recovery() {
    for event in ["end", "skip", "failure"] {
        let (player, _effects, _actor) =
            spawn_guild_player(7, 8, 8, 8, Duration::from_secs(30), 50);
        player
            .enqueue_all(vec![item(1), item(2)], 10)
            .await
            .unwrap();
        let stale = playing(&player);
        player.set_repeat(RepeatMode::Single).await.unwrap();
        player.track_finished(stale).await.unwrap();
        let now = playing(&player);
        assert!(
            !player
                .schedule_stop(10, 88, Some(StopWhen::AfterCurrent))
                .await
                .unwrap()
        );
        assert_eq!(
            player.track_finished(stale).await.unwrap().directive,
            PlaybackDirective::None
        );
        let end = match event {
            "end" => player.track_finished(now).await.unwrap(),
            "skip" => player.skip().await.unwrap().transition,
            _ => player.preparation_failed(now, true).await.unwrap(),
        };
        assert_eq!(end.directive, PlaybackDirective::ScheduledStop);
        assert_eq!(end.snapshot.text_channel_id, Some(88));
        assert!(end.snapshot.is_empty());
        assert_eq!(player.playback_target(), (None, None));
    }
}

#[tokio::test]
async fn a_sleep_timer_can_be_replaced_cancelled_or_expire_during_a_pause() {
    let (player, mut effects, _actor) = spawn_guild_player(7, 8, 8, 8, Duration::from_secs(30), 50);
    player
        .enqueue_all(vec![item(1), item(2)], 10)
        .await
        .unwrap();
    player
        .schedule_stop(10, 88, Some(StopWhen::AfterCurrent))
        .await
        .unwrap();
    let later = StopWhen::At(Instant::now() + Duration::from_secs(60));
    assert!(player.schedule_stop(10, 91, Some(later)).await.unwrap());
    player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(player.snapshot().await.unwrap().current, Some(item(2)));
    assert!(player.schedule_stop(10, 88, None).await.unwrap());
    assert_eq!(
        player.schedule_stop(10, 88, None).await,
        Err(PlayerError::NoScheduledStop)
    );
    player.hold(Hold::Requested).await.unwrap();
    player
        .schedule_stop(10, 92, Some(StopWhen::At(Instant::now())))
        .await
        .unwrap();
    let end = time::timeout(Duration::from_secs(2), async {
        loop {
            let effect = effects.recv().await.unwrap();
            if effect.directive == PlaybackDirective::ScheduledStop {
                break effect;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(end.snapshot.text_channel_id, Some(92));
    assert!(end.snapshot.is_empty());
    assert_eq!(player.playback_target(), (None, None));
}

#[tokio::test]
async fn an_idle_refill_keeps_the_sleep_timer_only_in_its_original_room() {
    for (join_first, channel) in [(true, 11), (false, 11), (false, 10)] {
        let (player, _effects, _actor) =
            spawn_guild_player(7, 8, 8, 1, Duration::from_secs(30), 50);
        player.enqueue(item(1), 10).await.unwrap();
        let timer = StopWhen::At(Instant::now() + Duration::from_secs(60));
        player.schedule_stop(10, 90, Some(timer)).await.unwrap();
        player.track_finished(playing(&player)).await.unwrap();
        if join_first {
            player.join(channel).await.unwrap();
        }
        player
            .enqueue_all(vec![item(2), item(3)], channel)
            .await
            .unwrap();
        player.voice_moved(10, Some(channel)).await.unwrap();
        assert_eq!(
            player
                .schedule_stop(channel, 91, Some(StopWhen::AfterCurrent))
                .await
                .unwrap(),
            channel == 10
        );
        let place = Placement::Next(playing(&player), Some(channel));
        assert_eq!(
            player
                .enqueue_checked(item(4), channel, place, Duplicates::Warn)
                .await,
            Err(PlayerError::StoppingAfterCurrent)
        );
    }
}

#[tokio::test]
async fn schedules_never_follow_a_move_leave_or_new_session() {
    let (player, _effects, _actor) = spawn_guild_player(7, 8, 8, 16, Duration::from_secs(30), 50);
    player
        .enqueue_all(vec![item(1), item(2)], 10)
        .await
        .unwrap();
    let after = Some(StopWhen::AfterCurrent);
    player.schedule_stop(10, 90, after).await.unwrap();
    player.voice_moved(10, Some(11)).await.unwrap();
    assert_eq!(
        player.schedule_stop(10, 90, after).await,
        Err(PlayerError::NotConnected)
    );
    assert!(!player.schedule_stop(11, 90, after).await.unwrap());
    player.park().await.unwrap();
    player.join(11).await.unwrap();
    assert!(!player.schedule_stop(11, 90, after).await.unwrap());
    player.stop().await.unwrap();
    player
        .enqueue_all(vec![item(3), item(4)], 11)
        .await
        .unwrap();
    player.track_finished(playing(&player)).await.unwrap();
    assert_eq!(player.snapshot().await.unwrap().current, Some(item(4)));
}

fn request(id: u128, requested_by: u64) -> QueueItem {
    QueueItem {
        requested_by,
        ..item(id)
    }
}

#[tokio::test]
async fn fair_queue_gives_late_arrivals_a_turn_and_keeps_numbered_removals_consistent() {
    let (player, _effects, _actor) = spawn_guild_player(7, 20, 16, 1, Duration::from_secs(30), 50);
    player
        .enqueue_all(vec![item(1), item(2), item(3)], 10)
        .await
        .unwrap();
    player
        .enqueue_all(vec![request(4, 7), request(5, 7)], 10)
        .await
        .unwrap();
    let fifo = player.snapshot().await.unwrap();
    assert!(!fifo.fair);
    assert_eq!(
        fifo.pending,
        [item(2), item(3), request(4, 7), request(5, 7)]
    );
    player.set_fair(true, 10).await.unwrap();
    let queued = player.enqueue(request(6, 8), 10).await.unwrap().snapshot;
    assert_eq!(queued.current, Some(item(1)));
    assert_eq!(
        queued.pending,
        [
            request(4, 7),
            request(6, 8),
            item(2),
            request(5, 7),
            item(3)
        ]
    );
    let next = player
        .track_finished(playing(&player))
        .await
        .unwrap()
        .snapshot;
    assert_eq!(next.current, Some(request(4, 7)));
    assert_eq!(
        next.pending,
        [request(6, 8), item(2), request(5, 7), item(3)]
    );
    assert_eq!(player.remove(2).await.unwrap().removed, item(2));
    assert_eq!(
        player.remove_requester(8).await.unwrap().removed,
        [request(6, 8)]
    );
    let remaining = player.snapshot().await.unwrap();
    assert_eq!(remaining.pending, [item(3), request(5, 7)]);
    player.set_fair(false, 10).await.unwrap();
    let fifo = player.enqueue(request(9, 9), 10).await.unwrap().snapshot;
    assert_eq!(fifo.pending, [item(3), request(5, 7), request(9, 9)]);
}

#[tokio::test]
async fn multi_track_requests_in_fair_mode_leave_room_for_a_single_pick() {
    let (player, _effects, _actor) = spawn_guild_player(7, 4, 8, 1, Duration::from_secs(30), 50);
    player.join(10).await.unwrap();
    player.set_fair(true, 10).await.unwrap();
    let batch = player
        .enqueue_batch(
            vec![item(1), item(1), item(2), item(3), item(4)],
            10,
            true,
            player.queue_session(),
        )
        .await
        .unwrap();
    assert_eq!(
        (batch.accepted, batch.skipped_duplicates, batch.refused),
        (3, 1, 1)
    );
    assert_eq!(batch.transition.snapshot.pending, [item(2), item(3)]);
    let extra = player
        .enqueue_all(vec![item(5), item(6)], 10)
        .await
        .unwrap();
    assert_eq!((extra.accepted, extra.refused), (0, 2));
    let full = player.enqueue(request(7, 7), 10).await.unwrap().snapshot;
    assert_eq!(full.pending, [request(7, 7), item(2), item(3)]);
    player.set_fair(false, 10).await.unwrap();
    player.set_fair(true, 10).await.unwrap();
    assert_eq!(
        player.enqueue(item(8), 10).await,
        Err(PlayerError::QueueFull { max_tracks: 4 })
    );
    assert_eq!(player.snapshot().await.unwrap(), full);
}

#[tokio::test]
async fn fair_mode_enforces_one_order_and_resets_at_the_end_of_the_session() {
    let (player, _effects, _actor) = spawn_guild_player(7, 12, 16, 1, Duration::from_secs(30), 50);
    player
        .enqueue_all(vec![item(1), item(2), request(3, 7), request(4, 7)], 10)
        .await
        .unwrap();
    player.shuffle(ShuffleChange::Enable).await.unwrap();
    assert_eq!(
        player.set_fair(true, 10).await,
        Err(PlayerError::ShuffleActive)
    );
    player.shuffle(ShuffleChange::Disable).await.unwrap();
    assert_eq!(
        player.set_fair(true, 11).await,
        Err(PlayerError::NotConnected)
    );
    player.set_fair(true, 10).await.unwrap();
    for change in [
        ShuffleChange::Reorder,
        ShuffleChange::Toggle,
        ShuffleChange::Enable,
    ] {
        assert_eq!(player.shuffle(change).await, Err(PlayerError::FairOrder));
    }
    assert_eq!(
        player.move_track(1, 2, 10).await,
        Err(PlayerError::FairOrder)
    );
    let placement = Placement::Next(playing(&player), Some(10));
    assert_eq!(
        player
            .enqueue_checked(item(5), 10, placement, Duplicates::Warn)
            .await,
        Err(PlayerError::FairOrder)
    );
    player.set_repeat(RepeatMode::Single).await.unwrap();
    let repeated = player
        .track_finished(playing(&player))
        .await
        .unwrap()
        .snapshot;
    assert_eq!(repeated.current, Some(item(1)));
    player.set_repeat(RepeatMode::All).await.unwrap();
    let next = player.skip().await.unwrap().transition.snapshot;
    assert_eq!(next.current, Some(request(3, 7)));
    assert_eq!(next.pending, [item(2), request(4, 7), item(1)]);
    assert!(!player.stop().await.unwrap().snapshot.fair);
    assert!(!player.enqueue(item(10), 10).await.unwrap().snapshot.fair);
}
