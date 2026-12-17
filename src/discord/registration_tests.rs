use serde_json::json;

use super::{Config, build_http, command_definitions, register_with_http};
use crate::fake_discord::FakeDiscord;

fn config() -> Config {
    toml::from_str(
        r#"
[discord]
token_file = "/dev/null"
[[discord.guilds]]
guild_id = 42
[[discord.guilds]]
guild_id = 17
"#,
    )
    .unwrap()
}

#[tokio::test]
async fn registration_replaces_global_commands_then_clears_each_known_guild_once() {
    for (extra, guilds) in [
        (None, vec![17, 42]),
        (Some(42), vec![17, 42]),
        (Some(99), vec![17, 42, 99]),
    ] {
        let fake = FakeDiscord::start().await.unwrap();
        let http = build_http("fake-token", Some(&fake.api_base));
        register_with_http(&config(), extra, &http).await.unwrap();
        let requests = fake.requests();
        assert_eq!(requests.len(), 2 + guilds.len());
        assert_eq!(requests[0].method, "GET");
        assert!(requests[0].path.ends_with("/oauth2/applications/@me"));
        let application = format!("/applications/{}", fake.application_id);
        assert_eq!(requests[1].method, "PUT");
        assert!(
            requests[1]
                .path
                .ends_with(&format!("{application}/commands"))
        );
        assert_eq!(requests[1].body, json!(command_definitions()));
        for (request, guild) in requests[2..].iter().zip(guilds) {
            assert_eq!(request.method, "PUT");
            assert!(
                request
                    .path
                    .ends_with(&format!("{application}/guilds/{guild}/commands"))
            );
            assert_eq!(request.body, json!([]));
        }
    }
}

#[tokio::test]
async fn zero_guild_ids_are_rejected_before_any_discord_request() {
    let fake = FakeDiscord::start().await.unwrap();
    let http = build_http("fake-token", Some(&fake.api_base));
    let mut config = config();
    let error = register_with_http(&config, Some(0), &http)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("guild ID"));
    config.discord.guilds[0].guild_id = 0;
    assert!(register_with_http(&config, None, &http).await.is_err());
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn a_public_application_cannot_register_for_unrestricted_use() {
    let fake = FakeDiscord::start_with_application(true, None)
        .await
        .unwrap();
    let http = build_http("fake-token", Some(&fake.api_base));
    let error = register_with_http(&config(), None, &http)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("publicly installable"));
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
}

#[tokio::test]
async fn registration_stops_at_the_first_refused_request() {
    for (path, count, expected) in [
        (
            "/oauth2/applications/@me",
            1,
            "failed to identify the Discord application",
        ),
        (
            "/applications/1000/commands",
            2,
            "failed to register global commands",
        ),
        (
            "/guilds/17/commands",
            3,
            "failed to clear guild commands in 17",
        ),
    ] {
        let fake = FakeDiscord::start_with_application(false, Some(path))
            .await
            .unwrap();
        let http = build_http("fake-token", Some(&fake.api_base));
        let error = register_with_http(&config(), None, &http)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error:#}");
        let requests = fake.requests();
        assert_eq!(requests.len(), count);
        assert!(requests.last().unwrap().path.ends_with(path));
    }
}
