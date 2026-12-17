//! Exercise a whole listening session through the Discord gateway and the
//! voice worker. Checking the queue alone would miss a silent or wrong handoff.

use serde_json::{Value, json};
use tokio_util::sync::DropGuard;

use super::{
    Arc, Duration, FakeDiscord, FakeVoice, REQUESTER_ID, VoiceAction, start, string_option, time,
};
use crate::fake_discord::VOICE_CHANNEL_ID;

const ALICE: u64 = REQUESTER_ID;
const BOB: u64 = 444;
const CAROL: u64 = 555;

struct Session {
    discord: Arc<FakeDiscord>,
    voice: FakeVoice,
    heard: usize,
    _stop: DropGuard,
    _token: tempfile::NamedTempFile,
}

impl Session {
    async fn start() -> Self {
        let voice = FakeVoice::new();
        let (discord, stop, token) = start(voice.clone()).await;
        Self {
            discord,
            voice,
            heard: 0,
            _stop: stop.drop_guard(),
            _token: token,
        }
    }

    async fn command(&self, who: u64, name: &str, options: Vec<Value>) -> Value {
        super::command_reply_as(&self.discord, who, name, options).await
    }

    async fn play(&self, who: u64, id: &str) {
        let reply = self.command(who, "play", video(id)).await;
        assert_eq!(reply["embeds"][0]["title"], format!("Track {id}"));
    }

    async fn expect(&mut self, actions: &[VoiceAction]) {
        let end = self.heard + actions.len();
        time::timeout(Duration::from_secs(5), self.voice.settle(end))
            .await
            .unwrap_or_else(|_| panic!("waiting for {actions:?}, saw {:?}", self.voice.actions()));
        assert_eq!(&self.voice.actions()[self.heard..end], actions);
        self.heard = end;
    }

    async fn playing(&mut self, id: &str) {
        self.expect(&[
            VoiceAction::Stopped,
            VoiceAction::Played {
                channel_id: VOICE_CHANNEL_ID,
                source_id: id.to_owned(),
                volume_percent: 50,
            },
        ])
        .await;
    }

    async fn listing(&self, command: &str) -> String {
        let reply = self.command(ALICE, command, vec![]).await;
        reply["embeds"][0]["description"]
            .as_str()
            .expect("a track list")
            .to_owned()
    }
}

fn video(id: &str) -> Vec<Value> {
    vec![string_option("query", &format!("https://youtu.be/{id}"))]
}

fn integer(name: &str, value: usize) -> Value {
    json!({"name":name, "type":4, "value":value})
}

fn choice(reply: &Value, index: usize) -> &str {
    reply["components"][0]["components"][index]["custom_id"]
        .as_str()
        .unwrap()
}

// Freeze only for the explicit jump. With time paused across network IO,
// Tokio could advance straight to the timeout before a socket becomes ready.
async fn elapse(seconds: u64) {
    time::pause();
    time::advance(Duration::from_secs(seconds)).await;
    time::resume();
}

#[tokio::test]
async fn three_listeners_take_turns_and_only_distinct_votes_skip_a_song() {
    let mut room = Session::start().await;
    room.discord.voice_state(BOB, Some(VOICE_CHANNEL_ID));
    room.discord.voice_state(CAROL, Some(VOICE_CHANNEL_ID));
    room.play(ALICE, "a1").await;
    room.playing("a1").await;
    room.play(ALICE, "a2").await;
    room.play(BOB, "b1").await;
    room.play(BOB, "b2").await;
    room.command(ALICE, "fairqueue", vec![string_option("mode", "on")])
        .await;
    room.play(CAROL, "c1").await;
    let queue = room.listing("queue").await;
    for (index, id) in ["b1", "c1", "a2", "b2"].iter().enumerate() {
        assert!(
            queue.contains(&format!("{}. Track {id} ", index + 1)),
            "{queue}"
        );
    }
    for _ in 0..2 {
        let vote = room.command(BOB, "skip", vec![]).await;
        assert!(
            vote["content"].as_str().unwrap().contains("1 of 2"),
            "{vote}"
        );
    }
    room.command(CAROL, "skip", vec![]).await;
    room.playing("b1").await;
    room.command(BOB, "skip", vec![]).await; // The requester needs no vote.
    room.playing("c1").await;
    for id in ["a2", "b2"] {
        room.voice.finish_track().await;
        room.playing(id).await;
    }
}

#[tokio::test]
async fn edits_while_paused_survive_leaving_and_rejoining_voice() {
    let mut room = Session::start().await;
    room.play(ALICE, "one").await;
    room.playing("one").await;
    let old = room.voice.completion().unwrap();
    room.play(ALICE, "two").await;
    room.play(ALICE, "three").await;
    room.command(ALICE, "pause", vec![]).await;
    room.expect(&[VoiceAction::Paused]).await;
    room.command(ALICE, "move", vec![integer("from", 2), integer("to", 1)])
        .await;
    room.command(ALICE, "play-next", video("four")).await;
    assert!(room.listing("queue").await.contains("Paused"));
    room.command(ALICE, "resume", vec![]).await;
    room.command(ALICE, "leave", vec![]).await;
    room.expect(&[VoiceAction::Resumed, VoiceAction::Left])
        .await;
    room.command(ALICE, "join", vec![]).await;
    room.playing("one").await;
    old.ended(Ok(())).await;
    let current = room.command(ALICE, "now-playing", vec![]).await;
    assert_eq!(current["embeds"][0]["title"], "Track one");
    for id in ["four", "three", "two"] {
        room.voice.finish_track().await;
        room.playing(id).await;
    }
}

#[tokio::test]
async fn a_mid_song_failure_advances_once_and_stays_out_of_rotation_and_history() {
    let mut room = Session::start().await;
    room.play(ALICE, "first").await;
    room.playing("first").await;
    room.play(ALICE, "bad").await;
    room.play(ALICE, "last").await;
    room.command(ALICE, "repeat", vec![string_option("mode", "all")])
        .await;
    room.voice.finish_track().await;
    room.playing("bad").await;
    room.voice.set_position(Duration::from_secs(105));
    let failed = room.voice.completion().unwrap();
    room.voice.fail_track("download interrupted").await;
    room.playing("last").await;
    failed.ended(Ok(())).await;
    let history = room.listing("history").await;
    assert!(
        history.contains("Track first") && !history.contains("Track bad"),
        "{history}"
    );
    assert!(!room.listing("queue").await.contains("Track bad"));
    let messages = room.discord.requests();
    assert_eq!(
        messages
            .iter()
            .filter(|r| r.body["content"]
                .as_str()
                .is_some_and(|text| text.contains("Skipping **Track bad**")))
            .count(),
        1
    );
    room.voice.finish_track().await;
    room.playing("first").await;
}

#[tokio::test]
async fn a_search_can_queue_a_track_but_an_expired_duplicate_cannot() {
    let mut room = Session::start().await;
    room.play(ALICE, "aaa").await;
    room.playing("aaa").await;
    let search = || vec![string_option("query", "song")];
    let picker = room.command(ALICE, "play-next", search()).await;
    let click = |id: &str| room.discord.interact_as(ALICE, room.discord.button(id));
    let prompt = click(choice(&picker, 0)).await;
    assert_eq!(prompt.callback_type(), Some(7));
    let confirm = choice(&prompt.body["data"], 0);
    elapse(121).await;
    let expired = click(confirm).await;
    assert!(expired.is_ephemeral());
    assert!(
        expired.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("expired")
    );
    let picker = room.command(ALICE, "play-next", search()).await;
    let chosen = click(choice(&picker, 1)).await;
    assert_eq!(chosen.callback_type(), Some(7));
    room.voice.finish_track().await;
    room.playing("bbb").await;
    assert!(
        room.listing("queue")
            .await
            .contains("No tracks are waiting")
    );
}

#[tokio::test]
async fn a_sleep_timer_keeps_its_original_deadline_across_tracks_and_a_pause() {
    let mut room = Session::start().await;
    room.play(ALICE, "one").await;
    room.playing("one").await;
    room.command(ALICE, "stop", vec![integer("minutes", 1)])
        .await;
    elapse(20).await;
    for id in ["two", "three"] {
        room.play(ALICE, id).await;
        room.voice.finish_track().await;
        room.playing(id).await;
    }
    room.command(ALICE, "pause", vec![]).await;
    room.expect(&[VoiceAction::Paused]).await;
    elapse(30).await;
    assert!(room.listing("queue").await.contains("Track three"));
    elapse(11).await;
    room.expect(&[VoiceAction::Left]).await;
    let queue = room.command(ALICE, "queue", vec![]).await;
    assert_eq!(queue["content"], "The queue is empty.");
    room.play(ALICE, "fresh").await;
    room.playing("fresh").await;
}

#[tokio::test]
async fn simultaneous_requests_for_the_same_video_only_start_one_copy() {
    let mut room = Session::start().await;
    let discord = &room.discord;
    discord.voice_state(BOB, Some(VOICE_CHANNEL_ID));
    let short = discord.command("play", video("abcdefghijk"));
    let long = discord.command(
        "play",
        vec![string_option(
            "query",
            "https://www.youtube.com/watch?v=abcdefghijk",
        )],
    );
    let (alice, bob) = tokio::join!(
        discord.interact_as(ALICE, short),
        discord.interact_as(BOB, long)
    );
    let (added, duplicate, who) = if alice.method == "PATCH" {
        (alice, bob, BOB)
    } else {
        (bob, alice, ALICE)
    };
    assert_eq!(added.body["embeds"][0]["title"], "Track abcdefghijk");
    assert!(duplicate.is_ephemeral());
    let cancel = discord.button(choice(&duplicate.body, 1));
    let reply = discord.interact_as(who, cancel).await;
    assert_eq!(reply.callback_type(), Some(7));
    room.playing("abcdefghijk").await;
    room.voice.finish_track().await;
    room.expect(&[VoiceAction::Stopped]).await;
    let queue = room.command(ALICE, "queue", vec![]).await;
    assert_eq!(queue["content"], "The queue is empty.");
}

#[tokio::test]
async fn an_empty_channel_pauses_and_the_next_listener_resumes_the_same_track() {
    let mut room = Session::start().await;
    room.play(ALICE, "radio").await;
    room.playing("radio").await;
    room.voice.set_position(Duration::from_secs(42));
    room.discord
        .voice_state(room.discord.bot_user_id, Some(VOICE_CHANNEL_ID));
    room.discord.voice_state(ALICE, None);
    room.expect(&[VoiceAction::Paused]).await;
    room.discord.voice_state(BOB, Some(VOICE_CHANNEL_ID));
    room.expect(&[VoiceAction::Resumed]).await;
    let current = room.command(BOB, "now-playing", vec![]).await;
    assert_eq!(current["embeds"][0]["fields"][0]["value"], "0:42 / 3:30");
}

#[tokio::test]
async fn a_long_session_plays_the_order_shown_across_queue_pages() {
    let mut room = Session::start().await;
    for i in 1..=30 {
        room.play(ALICE, &format!("song-{i}")).await;
    }
    room.playing("song-1").await;
    let page = room.command(ALICE, "queue", vec![integer("page", 2)]).await;
    assert!(
        page["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("21. Track song-22 ")
    );
    room.command(ALICE, "move", vec![integer("from", 21), integer("to", 1)])
        .await;
    for i in [22].into_iter().chain(2..22).chain(23..=30) {
        room.voice.finish_track().await;
        room.playing(&format!("song-{i}")).await;
    }
    room.voice.finish_track().await;
    room.expect(&[VoiceAction::Stopped]).await;
    let queue = room.command(ALICE, "queue", vec![]).await;
    assert_eq!(queue["content"], "The queue is empty.");
    room.play(ALICE, "encore").await;
    room.playing("encore").await;
    room.command(ALICE, "stop", vec![]).await;
    room.expect(&[VoiceAction::Left]).await;
}
