//! The real runtime, against a Discord that does not exist.
//!
//! Individual interactions check who sees each reply. The sessions module
//! follows multiple listeners and tracks through the same running bot.

mod sessions;

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use async_trait::async_trait;
use tokio::time;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    config::Config,
    discord::{Overrides, run_with},
    fake_discord::{FakeDiscord, REQUESTER_ID, string_option},
    source::{Playlist, ResolvedAudio, SourceError, SourceResolver, TrackMetadata},
    voice::fake::{FakeVoice, VoiceAction},
};

/// A source that answers from memory, so no test reaches yt-dlp.
#[derive(Default)]
struct StubSource {
    lookup: Option<Arc<tokio::sync::Barrier>>,
}

impl StubSource {
    fn track(id: &str, title: &str) -> TrackMetadata {
        TrackMetadata {
            source_id: id.to_owned(),
            canonical_url: Url::parse(&format!("https://www.youtube.com/watch?v={id}")).unwrap(),
            title: title.to_owned(),
            channel: Some("Example Channel".to_owned()),
            duration: Duration::from_secs(210),
            thumbnail_url: None,
        }
    }
}

#[async_trait]
impl SourceResolver for StubSource {
    async fn search(&self, query: &str) -> Result<Vec<TrackMetadata>, SourceError> {
        Ok(vec![
            Self::track("aaa", &format!("{query} (first)")),
            Self::track("bbb", &format!("{query} (second)")),
        ])
    }

    async fn inspect(&self, url: &Url) -> Result<TrackMetadata, SourceError> {
        if let Some(gate) = &self.lookup {
            gate.wait().await;
            gate.wait().await;
        }
        if url.as_str().contains("broken") {
            return Err(SourceError::LiveStream);
        }
        let id = url.query_pairs().find(|(key, _)| key == "v").map_or_else(
            || url.path().trim_start_matches('/').to_owned(),
            |(_, id)| id.into_owned(),
        );
        Ok(Self::track(&id, &format!("Track {id}")))
    }

    async fn resolve(&self, _track: &TrackMetadata) -> Result<ResolvedAudio, SourceError> {
        Err(SourceError::Disabled)
    }

    fn accepts(&self, _url: &Url) -> Result<(), SourceError> {
        Ok(())
    }

    async fn playlist(&self, url: &Url) -> Result<Option<Playlist>, SourceError> {
        if url.path() == "/playlist" {
            return Ok(Some(Playlist {
                title: None,
                tracks: vec![self.inspect(url).await?, Self::track("bbb", "Second")],
                total: 2,
            }));
        }
        Ok(None)
    }
}

/// A configuration with a token file that exists and says nothing real.
///
/// The token is never checked by anything: the fake answers every request
/// regardless of what is presented.
fn config(token: &std::path::Path) -> Config {
    toml::from_str(&format!(
        r#"
[discord]
token_file = "{}"

[observability]
listen_address = "127.0.0.1:0"
"#,
        token.display()
    ))
    .expect("the test configuration parses")
}

/// Starts the real runtime against the fake, and hands back both.
async fn start(voice: FakeVoice) -> (Arc<FakeDiscord>, CancellationToken, tempfile::NamedTempFile) {
    start_with_source(voice, StubSource::default()).await
}

async fn start_with_source(
    voice: FakeVoice,
    source: StubSource,
) -> (Arc<FakeDiscord>, CancellationToken, tempfile::NamedTempFile) {
    let mut token = tempfile::NamedTempFile::new().expect("a token file");
    std::io::Write::write_all(&mut token, b"not-a-real-token").expect("the token is written");
    let fake = FakeDiscord::start().await.expect("the fake Discord starts");
    let cancellation = CancellationToken::new();
    let overrides = Overrides {
        source: Some(Arc::new(source)),
        voice: Some(Arc::new(voice)),
        api_base: Some(fake.api_base.clone()),
    };

    let running = cancellation.clone();
    let config = config(token.path());
    tokio::spawn(async move {
        tokio::select! {
            result = run_with(config, overrides) => {
                if let Err(error) = result {
                    eprintln!("the runtime stopped: {error:?}");
                }
            }
            () = running.cancelled() => {}
        }
    });
    fake.wait_until_ready()
        .await
        .expect("the runtime identified against the fake gateway");
    (fake, cancellation, token)
}

#[tokio::test]
async fn normal_startup_identifies_the_application_without_registering_commands() {
    let (fake, cancellation, _token) = start(FakeVoice::new()).await;
    // Wait for a handled interaction so startup includes the Ready handler.
    command_reply(&fake, "queue", vec![]).await;
    cancellation.cancel();
    let requests = fake.requests();
    assert!(
        requests
            .iter()
            .any(|request| request.path.ends_with("/oauth2/applications/@me"))
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.path.ends_with("/commands"))
    );
}

/// Runs one command and returns how it was acknowledged.
///
/// A fresh runtime per command, because two interactions sharing one keeps the
/// assertions racing each other's follow-up traffic.
async fn deferral_for(
    name: &str,
    options: Vec<serde_json::Value>,
) -> crate::fake_discord::Recorded {
    let (fake, cancellation, _token) = start(FakeVoice::new()).await;
    let started = fake.requests().len();
    fake.dispatch("INTERACTION_CREATE", fake.command(name, options));
    fake.settle(started + 1)
        .await
        .expect("the command was acknowledged");
    let deferral = fake
        .requests_since(started)
        .into_iter()
        .find(|request| request.callback_type() == Some(5))
        .unwrap_or_else(|| panic!("no deferral among {:#?}", fake.requests_since(started)));
    cancellation.cancel();
    time::sleep(Duration::from_millis(50)).await;
    deferral
}

/// Run successive interactions without sharing a token or racing their edits.
async fn command_reply(
    fake: &FakeDiscord,
    name: &str,
    options: Vec<serde_json::Value>,
) -> serde_json::Value {
    command_reply_as(fake, REQUESTER_ID, name, options).await
}

async fn command_reply_as(
    fake: &FakeDiscord,
    who: u64,
    name: &str,
    options: Vec<serde_json::Value>,
) -> serde_json::Value {
    let reply = fake.interact_as(who, fake.command(name, options)).await;
    assert_eq!(reply.method, "PATCH", "/{name}: {:?}", reply.body);
    reply.body
}

#[tokio::test]
async fn now_playing_reads_the_active_attempt_even_when_paused() {
    let voice = FakeVoice::new();
    let (fake, cancellation, _token) = start(voice.clone()).await;
    command_reply(
        &fake,
        "play",
        vec![string_option("query", "https://youtu.be/aaa")],
    )
    .await;
    time::timeout(Duration::from_secs(5), voice.settle(2))
        .await
        .unwrap();
    voice.set_position(Duration::from_secs(92));
    for heading in ["Now playing", "Paused"] {
        if heading == "Paused" {
            command_reply(&fake, "pause", vec![]).await;
        }
        let reply = command_reply(&fake, "now-playing", vec![]).await;
        let embed = &reply["embeds"][0];
        assert_eq!(embed["author"]["name"], heading);
        assert_eq!(embed["fields"][0]["value"], "1:32 / 3:30");
    }
    command_reply(&fake, "leave", vec![]).await;
    let parked = command_reply(&fake, "now-playing", vec![]).await;
    assert_eq!(parked["embeds"][0]["author"]["name"], "Queue parked");
    assert_eq!(parked["embeds"][0]["fields"][0]["name"], "Duration");
    command_reply(&fake, "join", vec![]).await;
    time::timeout(Duration::from_secs(5), voice.settle(6))
        .await
        .unwrap();
    let restarted = command_reply(&fake, "now-playing", vec![]).await;
    assert_eq!(restarted["embeds"][0]["fields"][0]["value"], "0:00 / 3:30");
    cancellation.cancel();
}

#[tokio::test]
async fn a_url_answers_the_room() {
    let voice = FakeVoice::new();
    let (fake, cancellation, _token) = start(voice.clone()).await;
    let started = fake.requests().len();
    fake.dispatch(
        "INTERACTION_CREATE",
        fake.command(
            "play",
            vec![string_option(
                "query",
                "https://www.youtube.com/watch?v=abcdefghijk",
            )],
        ),
    );
    fake.settle(started + 2).await.unwrap();
    let requests = fake.requests_since(started);
    assert!(
        requests
            .iter()
            .any(|r| r.callback_type() == Some(5) && !r.is_ephemeral())
    );
    assert!(
        requests
            .iter()
            .any(|r| r.method == "PATCH" && r.body["embeds"][0]["title"] == "Track abcdefghijk"),
        "{requests:?}"
    );

    // The worker stops any previous track before starting the resolved one.
    time::timeout(Duration::from_secs(5), voice.settle(2))
        .await
        .unwrap();
    assert!(voice.actions().contains(&VoiceAction::Played {
        channel_id: crate::fake_discord::VOICE_CHANNEL_ID,
        source_id: "abcdefghijk".to_owned(),
        volume_percent: 50,
    }));
    cancellation.cancel();
}

#[tokio::test]
async fn a_search_answers_only_the_requester() {
    // A search answers with candidates nobody has chosen between yet, so
    // publishing it would paste five of them into the channel to play one.
    let deferral = deferral_for("play", vec![string_option("query", "some song")]).await;
    assert!(
        deferral.is_ephemeral(),
        "a search was published to the room"
    );
}

#[tokio::test]
async fn a_refused_public_command_withdraws_its_placeholder_and_answers_privately() {
    let (fake, cancellation, _token) = start(FakeVoice::new()).await;

    // `/skip` answers the room, so its placeholder is already public by the
    // time it fails — and it fails, because nothing is playing.
    let started = fake.requests().len();
    fake.dispatch("INTERACTION_CREATE", fake.command("skip", Vec::new()));
    fake.settle(started + 3)
        .await
        .expect("the refusal was reported");

    let requests = fake.requests_since(started);
    assert!(
        requests.iter().any(|request| request.method == "DELETE"),
        "the public placeholder was left in the channel: {requests:?}"
    );
    let followup = requests
        .iter()
        .rfind(|request| request.method == "POST" && !request.path.ends_with("/callback"))
        .expect("a follow-up was sent");
    assert!(
        followup.is_ephemeral(),
        "the reason a command was refused was published to the room"
    );
    assert!(
        followup.body["content"]
            .as_str()
            .unwrap_or_default()
            .contains("Unable to complete"),
        "unexpected refusal: {followup:?}"
    );

    cancellation.cancel();
    time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn a_lookup_never_answers_the_room() {
    let (fake, cancellation, _token) = start(FakeVoice::new()).await;

    let started = fake.requests().len();
    fake.dispatch("INTERACTION_CREATE", fake.command("queue", Vec::new()));
    fake.settle(started + 1)
        .await
        .expect("the deferral arrived");
    let deferral = fake
        .requests_since(started)
        .into_iter()
        .find(|request| request.callback_type() == Some(5))
        .unwrap_or_else(|| panic!("no deferral among {:#?}", fake.requests_since(started)));
    assert!(
        deferral.is_ephemeral(),
        "a queue listing was published to the room"
    );

    cancellation.cancel();
    time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn a_pending_play_cannot_undo_a_stop_or_departure() {
    for (control, url) in [
        ("stop", "https://youtu.be/late"),
        ("leave", "https://www.youtube.com/playlist?list=late"),
    ] {
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let voice = FakeVoice::new();
        let (fake, cancel, _token) = start_with_source(
            voice.clone(),
            StubSource {
                lookup: Some(gate.clone()),
            },
        )
        .await;
        command_reply(&fake, "join", vec![]).await;
        let request = fake.command("play", vec![string_option("query", url)]);
        let interrupt = async {
            time::timeout(Duration::from_secs(5), gate.wait())
                .await
                .unwrap();
            command_reply(&fake, control, vec![]).await;
            time::timeout(Duration::from_secs(5), voice.settle(2))
                .await
                .unwrap();
            assert_eq!(voice.actions().last(), Some(&VoiceAction::Left));
            gate.wait().await;
        };
        let (reply, ()) = tokio::join!(fake.interact_as(REQUESTER_ID, request), interrupt);
        assert!(reply.is_ephemeral());
        assert!(
            reply.body["content"]
                .as_str()
                .unwrap()
                .contains("session ended")
        );
        assert_eq!(
            command_reply(&fake, "queue", vec![]).await["content"],
            "The queue is empty."
        );
        assert_eq!(voice.actions().len(), 2);
        cancel.cancel();
    }
}

#[tokio::test]
async fn an_old_search_cannot_refill_a_stopped_queue() {
    let (fake, cancel, _token) = start(FakeVoice::new()).await;
    command_reply(&fake, "join", vec![]).await;
    let search = command_reply(&fake, "play", vec![string_option("query", "song")]).await;
    let old = search["components"][0]["components"][0]["custom_id"]
        .as_str()
        .unwrap();
    command_reply(&fake, "stop", vec![]).await;
    let reply = fake.interact_as(REQUESTER_ID, fake.button(old)).await;
    assert!(reply.is_ephemeral());
    assert!(
        reply.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("session ended")
    );
    assert_eq!(
        command_reply(&fake, "queue", vec![]).await["content"],
        "The queue is empty."
    );
    cancel.cancel();
}

#[tokio::test]
async fn leaving_during_a_lookup_does_not_start_playback_in_the_old_room() {
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let voice = FakeVoice::new();
    let (fake, cancel, _token) = start_with_source(
        voice.clone(),
        StubSource {
            lookup: Some(gate.clone()),
        },
    )
    .await;
    let started = fake.requests().len();
    fake.dispatch(
        "INTERACTION_CREATE",
        fake.command(
            "play",
            vec![string_option(
                "query",
                "https://www.youtube.com/watch?v=abcdefghijk",
            )],
        ),
    );
    time::timeout(Duration::from_secs(5), gate.wait())
        .await
        .unwrap();
    fake.voice_state(REQUESTER_ID, None);
    // A subsequent lookup confirms the gateway processed the departure.
    let mut lookup = fake.command("queue", vec![]);
    lookup["id"] = "501".into();
    lookup["token"] = "lookup-token".into();
    fake.dispatch("INTERACTION_CREATE", lookup);
    fake.settle(started + 3).await.unwrap();
    time::timeout(Duration::from_secs(5), gate.wait())
        .await
        .unwrap();
    fake.settle(started + 5).await.unwrap();
    assert!(fake.requests_since(started).iter().any(|r| {
        r.is_ephemeral()
            && r.body["content"]
                .as_str()
                .is_some_and(|text| text.contains("voice channel changed"))
    }));
    assert_eq!(voice.actions(), Vec::<VoiceAction>::new());
    cancel.cancel();
}

#[tokio::test]
async fn retrying_a_spent_picker_keeps_its_new_duplicate_prompt_intact() {
    let (fake, cancel, _token) = start(FakeVoice::new()).await;
    command_reply(
        &fake,
        "play",
        vec![string_option("query", "https://youtu.be/aaa")],
    )
    .await;
    let picker = command_reply(&fake, "play", vec![string_option("query", "song")]).await;
    let old = picker["components"][0]["components"][0]["custom_id"]
        .as_str()
        .unwrap();
    let click = async |id: &str| fake.interact_as(REQUESTER_ID, fake.button(id)).await;
    let prompt = click(old).await;
    assert_eq!(prompt.callback_type(), Some(7));
    let cancel_id = prompt.body["data"]["components"][0]["components"][1]["custom_id"]
        .as_str()
        .unwrap();
    let retry = click(old).await;
    assert_eq!(retry.callback_type(), Some(4));
    assert!(retry.is_ephemeral());
    let cancelled = click(cancel_id).await;
    assert_eq!(cancelled.callback_type(), Some(7));
    assert!(
        cancelled.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Cancelled")
    );
    cancel.cancel();
}

#[tokio::test]
async fn duplicate_requests_get_a_private_single_use_confirmation() {
    let (fake, cancel, _token) = start(FakeVoice::new()).await;
    let query = || vec![string_option("query", "https://youtu.be/aaa")];
    command_reply(&fake, "play", query()).await;
    let start = fake.requests().len();
    fake.dispatch("INTERACTION_CREATE", fake.command("play-next", query()));
    fake.settle(start + 3).await.unwrap();
    let responses = fake.requests_since(start);
    assert!(responses.iter().any(|request| request.method == "DELETE"));
    let prompt = &responses
        .iter()
        .find(|request| request.is_ephemeral())
        .unwrap()
        .body;
    assert!(
        prompt["content"]
            .as_str()
            .unwrap()
            .contains("current track")
    );
    let buttons = &prompt["components"][0]["components"];
    assert_eq!(buttons[1]["label"], "Cancel");
    let id = buttons[0]["custom_id"].as_str().unwrap();
    let start = fake.requests().len();
    fake.dispatch("INTERACTION_CREATE", fake.button(id));
    fake.settle(start + 2).await.unwrap();
    let feedback = fake.requests_since(start);
    assert_eq!(feedback[0].callback_type(), Some(7));
    assert_eq!(feedback[1].body["embeds"][0]["title"], "Track aaa");
    let start = fake.requests().len();
    let mut repeat = fake.button(id);
    repeat["id"] = "912".into();
    repeat["token"] = "repeat".into();
    fake.dispatch("INTERACTION_CREATE", repeat);
    fake.settle(start + 1).await.unwrap();
    assert!(
        fake.requests_since(start)[0].body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("already used")
    );
    let queue = command_reply(&fake, "queue", vec![]).await;
    let text = queue["embeds"][0]["description"].as_str().unwrap();
    assert_eq!(text.matches("Track aaa").count(), 2);
    cancel.cancel();
}

#[tokio::test]
async fn stop_scheduling_replies_are_visible_and_plain_stop_still_disconnects() {
    let (fake, cancellation, _token) = start(FakeVoice::new()).await;
    command_reply(
        &fake,
        "play",
        vec![string_option("query", "https://youtu.be/aaa")],
    )
    .await;
    for (option, expected) in [
        (
            serde_json::json!({"name":"minutes","type":4,"value":30}),
            "in 30 min",
        ),
        (string_option("after", "current"), "replaced"),
        (
            serde_json::json!({"name":"cancel","type":5,"value":true}),
            "cancelled",
        ),
    ] {
        let reply = command_reply(&fake, "stop", vec![option]).await;
        assert!(
            reply["content"].as_str().unwrap().contains(expected),
            "{reply}"
        );
    }
    let stopped = command_reply(&fake, "stop", vec![]).await;
    assert!(
        stopped["content"]
            .as_str()
            .unwrap()
            .contains("disconnected")
    );
    cancellation.cancel();
}

#[tokio::test]
async fn fair_queue_is_visible_on_the_queue_card() {
    let (fake, cancellation, _token) = start(FakeVoice::new()).await;
    command_reply(
        &fake,
        "play",
        vec![string_option("query", "https://youtu.be/aaa")],
    )
    .await;
    let reply = command_reply(&fake, "fairqueue", vec![string_option("mode", "on")]).await;
    assert!(
        reply["content"]
            .as_str()
            .unwrap()
            .contains("fair queueing on")
    );
    let queue = command_reply(&fake, "queue", vec![]).await;
    assert_eq!(queue["embeds"][0]["footer"]["text"], "Fair queue: on");
    cancellation.cancel();
}
