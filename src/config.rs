use std::{
    collections::BTreeSet,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use secrecy::SecretString;
use serde::Deserialize;
use thiserror::Error;

const MAX_SECRET_BYTES: u64 = 4 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where this was read from.
    ///
    /// Under systemd that is the credential directory rather than the file an
    /// operator edits, and saying so is the whole point: a refusal that looks
    /// wrong against the file on disk is usually right against the copy the
    /// service started with.
    #[serde(skip)]
    pub loaded_from: PathBuf,

    pub discord: DiscordConfig,
    #[serde(default)]
    pub playback: PlaybackConfig,
    #[serde(default)]
    pub youtube: YouTubeConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
    pub token_file: PathBuf,

    /// Serve every server this application is installed in.
    ///
    /// Installation is then the authorization boundary: with **Public Bot**
    /// disabled in the Discord Developer Portal, only the application's owner
    /// can add it anywhere, so the question of which servers are permitted is
    /// already answered before Auxide connects. That pairing is enforced rather
    /// than assumed — Auxide refuses to start while this is enabled and the
    /// application is still publicly installable.
    ///
    /// Set it to `false` to return to an explicit `guilds` allowlist.
    #[serde(default = "default_allow_all_guilds")]
    pub allow_all_guilds: bool,

    /// Per-server overrides, and the complete allowlist when
    /// [`DiscordConfig::allow_all_guilds`] is `false`.
    ///
    /// A server listed here is narrowed by its entry whether or not every
    /// server is otherwise permitted, so restricting one server does not mean
    /// enumerating the rest.
    #[serde(default)]
    pub guilds: Vec<GuildConfig>,

    /// Upper bound on servers held in memory at once.
    ///
    /// Each one owns a player actor, a playback worker, and a queue, so this
    /// bounds the process instead of leaving it to the systemd memory limit.
    /// Reaching it refuses the request that would have exceeded it and leaves
    /// every existing server working.
    #[serde(default = "default_max_guilds")]
    pub max_guilds: usize,
}

fn default_allow_all_guilds() -> bool {
    true
}

fn default_max_guilds() -> usize {
    50
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuildConfig {
    pub guild_id: u64,
    #[serde(default)]
    pub command_channel_ids: BTreeSet<u64>,
    #[serde(default)]
    pub authorized_role_ids: BTreeSet<u64>,
    #[serde(default)]
    pub authorized_user_ids: BTreeSet<u64>,

    /// Where Auxide posts the things nobody asked it for.
    ///
    /// A failed track and an abandoned channel are events, not answers, so
    /// there is no interaction to reply to and no channel implied by one.
    /// Leaving this unset falls back to whichever channel the request that
    /// started the session came from, which is right often enough that most
    /// servers never need to set it.
    #[serde(default)]
    pub announce_channel_id: Option<u64>,

    /// Announce each track as it starts playing.
    ///
    /// Off by default. Queueing a track already tells the channel what is
    /// coming, so on a queue people are filling live this says everything
    /// twice; on a long queue playing through unattended it is the only signal
    /// there is. Which of those a server is decides this.
    #[serde(default)]
    pub announce_tracks: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlaybackConfig {
    /// How long Auxide holds a voice channel after its queue runs dry.
    ///
    /// An empty queue is a pause, not a departure: people talk between songs
    /// and queue the next one a minute later, and rejoining costs another voice
    /// handshake and another few seconds of silence. Every track that starts
    /// playing cancels the countdown, so this is only ever reached by a channel
    /// nobody has queued anything in.
    pub idle_timeout_seconds: u64,
    pub max_track_duration_seconds: u64,
    pub max_queue_length: usize,
    pub actor_mailbox_capacity: usize,
    pub max_concurrent_resolutions: usize,

    /// Level a session starts at, where `1.0` is the source's own level.
    ///
    /// Discord applies no normalisation, and `YouTube` audio is mastered loud, so
    /// joining at full scale is startling for everyone already in the channel.
    ///
    /// Anything other than `1.0` costs Songbird's Opus passthrough: a track
    /// whose volume is untouched can be forwarded to Discord without being
    /// decoded and re-encoded, and adjusting the level means it can no longer
    /// be. That trade is worth it for one track at a time, and it is a trade
    /// this default already makes, so changing the level while a session runs
    /// costs nothing further.
    pub output_volume: f32,
}

/// The loudest a session may be set to, as a percentage of the source's level.
///
/// Amplifying past the source multiplies samples that are already near full
/// scale, so it buys distortion rather than volume. The configured
/// [`PlaybackConfig::output_volume`] is capped at `1.0` for the same reason, and
/// a command that could exceed what the file is allowed to say would be an odd
/// thing to offer.
pub const MAX_VOLUME_PERCENT: u16 = 100;

impl PlaybackConfig {
    /// The starting level as whole percent, which is how a session carries it.
    ///
    /// Percent is the unit `/volume` speaks in, and it keeps the player's state
    /// comparable — a float in there would make every transition in the actor
    /// impossible to assert on exactly.
    #[must_use]
    pub fn starting_volume_percent(&self) -> u16 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let percent = (self.output_volume * 100.0).round() as u16;
        percent.clamp(1, MAX_VOLUME_PERCENT)
    }
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            idle_timeout_seconds: 15 * 60,
            max_track_duration_seconds: 4 * 60 * 60,
            max_queue_length: 100,
            actor_mailbox_capacity: 128,
            max_concurrent_resolutions: 2,
            output_volume: 0.5,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct YouTubeConfig {
    pub enabled: bool,
    pub yt_dlp_path: PathBuf,
    pub deno_path: PathBuf,
    pub search_results: usize,
    pub resolution_timeout_seconds: u64,
    pub max_output_bytes: usize,

    /// Which `YouTube` player clients yt-dlp may extract as, best first.
    ///
    /// Configurable rather than fixed because this is the setting `YouTube`
    /// breaks. Each client is a different pretend application, and `YouTube`
    /// decides per client what it will serve and what it demands first. When it
    /// tightens one, the repair is to name a different client here — which a
    /// server operator can do the same hour, rather than waiting for a release.
    ///
    /// `default` is yt-dlp's own choice and belongs last, as the fallback for a
    /// video the named clients cannot see.
    pub player_clients: Vec<String>,

    /// Where to reach a GVS proof-of-origin token provider, if one is running.
    ///
    /// `YouTube` serves roughly the first megabyte of a track to a client that
    /// cannot present one of these, and refuses the rest — which arrives as a
    /// song that stops a minute in. The token is what a real player attaches to
    /// say it is a real player; yt-dlp asks a provider for one, and this is
    /// where that provider listens.
    ///
    /// Left unset, nothing is asked for and nothing is passed, which is the
    /// right behaviour for an installation that has no provider: the failure is
    /// then `YouTube`'s answer rather than a connection refused.
    pub po_token_base_url: Option<String>,
}

impl Default for YouTubeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            yt_dlp_path: PathBuf::from("yt-dlp"),
            deno_path: PathBuf::from("deno"),
            search_results: 5,
            resolution_timeout_seconds: 20,
            max_output_bytes: 1024 * 1024,
            // `tv_simply` first because it is the client that asks for a token
            // at all. yt-dlp's own default pair does not: `web_safari` is
            // refused outright and everything falls through to `android_vr`,
            // which yt-dlp still believes needs no token, so it never requests
            // one and never says so. Naming a client that does is half the fix;
            // `po_token_base_url` is the other half, and neither works alone.
            player_clients: vec!["tv_simply".to_owned(), "default".to_owned()],
            po_token_base_url: Some("http://127.0.0.1:4416".to_owned()),
        }
    }
}

impl YouTubeConfig {
    #[must_use]
    pub const fn resolution_timeout(&self) -> Duration {
        Duration::from_secs(self.resolution_timeout_seconds)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObservabilityConfig {
    pub listen_address: SocketAddr,
    pub json_logs: bool,
    pub log_filter: String,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            listen_address: "127.0.0.1:9090".parse().expect("valid default address"),
            json_logs: true,
            log_filter: "auxide=info,serenity=info,songbird=info".to_owned(),
        }
    }
}

impl Config {
    /// Loads and validates configuration from a TOML file.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read, TOML cannot be decoded, or a configured
    /// value violates a validation rule.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let source = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let mut config: Self = toml::from_str(&source).map_err(ConfigError::Parse)?;
        config.loaded_from = path.to_path_buf();
        config.validate()?;
        Ok(config)
    }

    /// Checks fail-closed allowlists and all configured resource bounds.
    ///
    /// # Errors
    ///
    /// Returns a validation error for duplicate or invalid Discord IDs and for zero or
    /// out-of-range resource limits.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.discord.allow_all_guilds && self.discord.guilds.is_empty() {
            return Err(ConfigError::Validation(
                "discord.guilds must list at least one server when discord.allow_all_guilds is false, \
                 or Auxide would refuse every request"
                    .to_owned(),
            ));
        }
        if self.discord.max_guilds == 0 || self.discord.max_guilds > 1_000 {
            return Err(ConfigError::Validation(
                "discord.max_guilds must be between 1 and 1000".to_owned(),
            ));
        }

        let mut guild_ids = BTreeSet::new();
        for guild in &self.discord.guilds {
            if guild.guild_id == 0 {
                return Err(ConfigError::Validation(
                    "guild IDs must be non-zero Discord snowflakes".to_owned(),
                ));
            }
            if !guild_ids.insert(guild.guild_id) {
                return Err(ConfigError::Validation(format!(
                    "guild {} is configured more than once",
                    guild.guild_id
                )));
            }
            if guild.command_channel_ids.contains(&0)
                || guild.authorized_role_ids.contains(&0)
                || guild.authorized_user_ids.contains(&0)
                || guild.announce_channel_id == Some(0)
            {
                return Err(ConfigError::Validation(format!(
                    "guild {} contains a zero-valued Discord ID",
                    guild.guild_id
                )));
            }
        }

        self.validate_playback()?;

        if self.youtube.enabled {
            if !(1..=10).contains(&self.youtube.search_results) {
                return Err(ConfigError::Validation(
                    "youtube.search_results must be between 1 and 10".to_owned(),
                ));
            }
            if self.youtube.resolution_timeout_seconds == 0 {
                return Err(ConfigError::Validation(
                    "youtube.resolution_timeout_seconds must be greater than zero".to_owned(),
                ));
            }
            if self.youtube.max_output_bytes < 16 * 1024 {
                return Err(ConfigError::Validation(
                    "youtube.max_output_bytes must be at least 16384".to_owned(),
                ));
            }
            if self.youtube.max_output_bytes > 16 * 1024 * 1024 {
                return Err(ConfigError::Validation(
                    "youtube.max_output_bytes must not exceed 16777216".to_owned(),
                ));
            }
            if self.youtube.player_clients.is_empty() {
                return Err(ConfigError::Validation(
                    "youtube.player_clients must name at least one client".to_owned(),
                ));
            }
            // These are joined with commas into one `--extractor-args` value,
            // so a name carrying a comma or a colon would not be a bad client
            // name — it would be additional arguments, chosen by whoever can
            // write this file rather than by the code that builds the command.
            // Nothing yt-dlp calls a client needs anything outside this set.
            for client in &self.youtube.player_clients {
                if client.is_empty()
                    || !client
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    return Err(ConfigError::Validation(format!(
                        "youtube.player_clients contains {client:?}; names may use only letters, \
                         digits, and underscores"
                    )));
                }
            }
            if let Some(base_url) = &self.youtube.po_token_base_url {
                let parsed = url::Url::parse(base_url).map_err(|error| {
                    ConfigError::Validation(format!(
                        "youtube.po_token_base_url is not a URL: {error}"
                    ))
                })?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(ConfigError::Validation(
                        "youtube.po_token_base_url must be http or https".to_owned(),
                    ));
                }
                // Same reason as the client names: this becomes part of an
                // `--extractor-args` value.
                if base_url.contains([',', ';']) {
                    return Err(ConfigError::Validation(
                        "youtube.po_token_base_url must not contain ',' or ';'".to_owned(),
                    ));
                }
            }
        }

        if self.observability.log_filter.trim().is_empty() {
            return Err(ConfigError::Validation(
                "observability.log_filter must not be empty".to_owned(),
            ));
        }

        Ok(())
    }

    /// Checks every playback bound, timeout, and output level.
    fn validate_playback(&self) -> Result<(), ConfigError> {
        if self.playback.max_queue_length == 0
            || self.playback.actor_mailbox_capacity == 0
            || self.playback.max_concurrent_resolutions == 0
            || self.playback.max_track_duration_seconds == 0
            || self.playback.idle_timeout_seconds == 0
        {
            return Err(ConfigError::Validation(
                "all playback bounds and timeouts must be greater than zero".to_owned(),
            ));
        }
        if !self.playback.output_volume.is_finite()
            || self.playback.output_volume <= 0.0
            || self.playback.output_volume > 1.0
        {
            return Err(ConfigError::Validation(
                "playback.output_volume must be greater than zero and at most 1.0".to_owned(),
            ));
        }
        if self.playback.max_queue_length > 1_000 {
            return Err(ConfigError::Validation(
                "playback.max_queue_length must not exceed 1000".to_owned(),
            ));
        }
        if self.playback.actor_mailbox_capacity > 4_096 {
            return Err(ConfigError::Validation(
                "playback.actor_mailbox_capacity must not exceed 4096".to_owned(),
            ));
        }
        if self.playback.max_concurrent_resolutions > 16 {
            return Err(ConfigError::Validation(
                "playback.max_concurrent_resolutions must not exceed 16".to_owned(),
            ));
        }
        if self.playback.max_track_duration_seconds > 24 * 60 * 60
            || self.playback.idle_timeout_seconds > 24 * 60 * 60
        {
            return Err(ConfigError::Validation(
                "playback durations and timeouts must not exceed 24 hours".to_owned(),
            ));
        }
        Ok(())
    }

    /// Loads the Discord token from the configured runtime secret file.
    ///
    /// # Errors
    ///
    /// Returns an error when the secret file cannot be read, is empty, or exceeds the size cap.
    pub fn load_discord_token(&self) -> Result<SecretString, ConfigError> {
        let directory = std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from);
        self.load_token_from(directory.as_deref())
    }

    fn load_token_from(&self, directory: Option<&Path>) -> Result<SecretString, ConfigError> {
        // Each systemd unit receives a separate copy, including auxide-admin.
        // An explicitly configured path still takes precedence.
        if self.discord.token_file == Path::new("/run/credentials/auxide.service/discord-token")
            && let Some(directory) = directory.filter(|path| path.is_absolute())
        {
            return read_secret(&directory.join("discord-token"));
        }
        read_secret(&self.discord.token_file)
    }

    /// Writes what was actually loaded to the log, once, at startup.
    ///
    /// Every value here is a setting or a snowflake, never a credential — the
    /// token is read separately and never reaches this.
    ///
    /// It lives beside the configuration rather than at either call site
    /// because `check-config` and `run` both need it, and an operator
    /// comparing the two is the point: they should be able to see the same
    /// description from the file and from the copy the service is running on.
    pub fn log_effective(&self) {
        tracing::info!(
            configuration = %self.loaded_from.display(),
            allow_all_guilds = self.discord.allow_all_guilds,
            configured_guilds = self.discord.guilds.len(),
            max_guilds = self.discord.max_guilds,
            idle_timeout_seconds = self.playback.idle_timeout_seconds,
            starting_volume_percent = self.starting_volume_percent(),
            max_queue_length = self.playback.max_queue_length,
            youtube_enabled = self.youtube.enabled,
            "loaded configuration"
        );
        for guild in &self.discord.guilds {
            tracing::info!(
                guild_id = guild.guild_id,
                command_channels = guild.command_channel_ids.len(),
                authorized_roles = guild.authorized_role_ids.len(),
                authorized_users = guild.authorized_user_ids.len(),
                announce_channel_id = ?guild.announce_channel_id,
                announce_tracks = guild.announce_tracks,
                "loaded settings for one server"
            );
        }
    }

    #[must_use]
    pub fn starting_volume_percent(&self) -> u16 {
        self.playback.starting_volume_percent()
    }

    #[must_use]
    pub fn guild(&self, guild_id: u64) -> Option<&GuildConfig> {
        self.discord
            .guilds
            .iter()
            .find(|guild| guild.guild_id == guild_id)
    }

    /// Reports whether Auxide answers requests from a server at all.
    ///
    /// A server with its own entry is always permitted. Otherwise this is the
    /// [`DiscordConfig::allow_all_guilds`] decision, which is what makes an
    /// unlisted server usable without editing configuration.
    #[must_use]
    pub fn allows_guild(&self, guild_id: u64) -> bool {
        self.discord.allow_all_guilds || self.guild(guild_id).is_some()
    }
}

fn read_secret(path: &Path) -> Result<SecretString, ConfigError> {
    let metadata = fs::metadata(path).map_err(|source| ConfigError::SecretRead {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.len() > MAX_SECRET_BYTES {
        return Err(ConfigError::Validation(format!(
            "secret file {} exceeds {MAX_SECRET_BYTES} bytes",
            path.display()
        )));
    }

    let value = fs::read_to_string(path).map_err(|source| ConfigError::SecretRead {
        path: path.to_path_buf(),
        source,
    })?;
    let value = value.trim().to_owned();
    if value.is_empty() {
        return Err(ConfigError::Validation(format!(
            "secret file {} is empty",
            path.display()
        )));
    }

    Ok(SecretString::from(value))
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read configuration {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid TOML configuration: {0}")]
    Parse(#[source] toml::de::Error),
    #[error("failed to read secret file {path}: {source}")]
    SecretRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid configuration: {0}")]
    Validation(String),
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use secrecy::ExposeSecret;
    use tempfile::NamedTempFile;

    use super::*;

    fn valid_config(token_path: &Path) -> String {
        format!(
            r#"
[discord]
token_file = "{}"

[[discord.guilds]]
guild_id = 123
command_channel_ids = [456]

[youtube]
enabled = true
"#,
            token_path.display()
        )
    }

    #[test]
    fn loads_valid_config_and_secret_without_exposing_it_in_config() {
        let mut token = NamedTempFile::new().unwrap();
        writeln!(token, "not-a-real-token").unwrap();
        let mut config = NamedTempFile::new().unwrap();
        write!(config, "{}", valid_config(token.path())).unwrap();

        let loaded = Config::load(config.path()).unwrap();
        assert_eq!(loaded.discord.guilds[0].guild_id, 123);
        assert_eq!(
            loaded.load_discord_token().unwrap().expose_secret(),
            "not-a-real-token"
        );
        assert!(!format!("{loaded:?}").contains("not-a-real-token"));
    }

    #[test]
    fn registration_uses_its_own_credentials_and_respects_custom_paths() {
        let admin = tempfile::tempdir().unwrap();
        fs::write(admin.path().join("discord-token"), "admin-fixture").unwrap();
        let mut config: Config = toml::from_str(&valid_config(Path::new(
            "/run/credentials/auxide.service/discord-token",
        )))
        .unwrap();
        assert_eq!(
            config
                .load_token_from(Some(admin.path()))
                .unwrap()
                .expose_secret(),
            "admin-fixture"
        );

        let custom = admin.path().join("custom");
        fs::write(&custom, "custom-fixture").unwrap();
        config.discord.token_file = custom;
        for directory in [Some(admin.path()), None] {
            assert_eq!(
                config.load_token_from(directory).unwrap().expose_secret(),
                "custom-fixture"
            );
        }
    }

    #[test]
    fn a_loaded_configuration_remembers_where_it_came_from() {
        let mut token = NamedTempFile::new().unwrap();
        writeln!(token, "not-a-real-token").unwrap();
        let mut config = NamedTempFile::new().unwrap();
        write!(config, "{}", valid_config(token.path())).unwrap();

        // Under systemd this is the credential copy rather than the file an
        // operator edits, which is exactly the distinction a refusal that looks
        // wrong against the file on disk turns on.
        let loaded = Config::load(config.path()).unwrap();
        assert_eq!(loaded.loaded_from, config.path());
    }

    #[test]
    fn rejects_duplicate_guilds() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"

[[discord.guilds]]
guild_id = 123

[[discord.guilds]]
guild_id = 123
"#;
        let config: Config = toml::from_str(source).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_unknown_fields() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"
surprise = true

[[discord.guilds]]
guild_id = 123
"#;
        assert!(toml::from_str::<Config>(source).is_err());
    }

    #[test]
    fn rejects_unbounded_resource_configuration() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"

[[discord.guilds]]
guild_id = 123

[playback]
max_queue_length = 1001
"#;
        let config: Config = toml::from_str(source).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn serves_every_guild_without_a_configured_list() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"
"#;
        let config: Config = toml::from_str(source).unwrap();
        config.validate().unwrap();
        assert!(config.discord.allow_all_guilds);
        assert!(config.discord.guilds.is_empty());
        assert!(config.allows_guild(730_675_093_197_422_623));
        assert!(config.guild(730_675_093_197_422_623).is_none());
    }

    #[test]
    fn an_explicit_allowlist_still_refuses_unlisted_guilds() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"
allow_all_guilds = false

[[discord.guilds]]
guild_id = 123
"#;
        let config: Config = toml::from_str(source).unwrap();
        config.validate().unwrap();
        assert!(config.allows_guild(123));
        assert!(!config.allows_guild(456));
    }

    #[test]
    fn an_empty_allowlist_that_permits_nothing_is_a_configuration_error() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"
allow_all_guilds = false
"#;
        let config: Config = toml::from_str(source).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn a_listed_guild_keeps_its_restrictions_while_serving_every_guild() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"

[[discord.guilds]]
guild_id = 123
authorized_user_ids = [7]
"#;
        let config: Config = toml::from_str(source).unwrap();
        config.validate().unwrap();
        assert!(config.allows_guild(456));
        let guild = config.guild(123).unwrap();
        assert!(guild.authorized_user_ids.contains(&7));
    }

    #[test]
    fn rejects_an_unusable_output_volume() {
        for volume in ["0.0", "-0.5", "1.5", "nan"] {
            let source = format!(
                r#"
[discord]
token_file = "/run/secrets/discord-token"

[playback]
output_volume = {volume}
"#
            );
            let config: Config = toml::from_str(&source).unwrap();
            assert!(
                config.validate().is_err(),
                "accepted output_volume = {volume}"
            );
        }
    }

    #[test]
    fn a_player_client_cannot_smuggle_further_arguments() {
        // The names are joined with commas into one --extractor-args value, so
        // a name carrying a separator would not be a bad client name — it would
        // be extra arguments to yt-dlp, chosen by whoever can write this file.
        for clients in [
            r#"["tv_simply,youtube:po_token=stolen"]"#,
            r#"["tv_simply;other"]"#,
            r#"["tv simply"]"#,
            r#"[""]"#,
            "[]",
        ] {
            let source = format!(
                r#"
[discord]
token_file = "/run/secrets/discord-token"

[youtube]
player_clients = {clients}
"#
            );
            let config: Config = toml::from_str(&source).unwrap();
            assert!(
                config.validate().is_err(),
                "accepted player_clients = {clients}"
            );
        }
    }

    #[test]
    fn a_token_provider_has_to_be_somewhere_reachable() {
        for base_url in [
            r#""not a url""#,
            r#""file:///etc/passwd""#,
            r#""http://host/,youtube:player_client=web""#,
        ] {
            let source = format!(
                r#"
[discord]
token_file = "/run/secrets/discord-token"

[youtube]
po_token_base_url = {base_url}
"#
            );
            let config: Config = toml::from_str(&source).unwrap();
            assert!(
                config.validate().is_err(),
                "accepted po_token_base_url = {base_url}"
            );
        }
    }

    #[test]
    fn a_configuration_written_before_tokens_existed_still_asks_for_one() {
        // Every server running today has a [youtube] section without these two
        // settings, and playback is broken until they are present. Defaulting
        // them rather than requiring them is what makes the fix arrive with the
        // binary instead of waiting on somebody editing a file on each host.
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"

[youtube]
enabled = true
search_results = 5
"#;
        let config: Config = toml::from_str(source).unwrap();
        config.validate().unwrap();
        assert_eq!(config.youtube.player_clients, ["tv_simply", "default"]);
        assert_eq!(
            config.youtube.po_token_base_url.as_deref(),
            Some("http://127.0.0.1:4416")
        );
    }

    #[test]
    fn defaults_to_half_scale_output() {
        let source = r#"
[discord]
token_file = "/run/secrets/discord-token"
"#;
        let config: Config = toml::from_str(source).unwrap();
        config.validate().unwrap();
        assert!((config.playback.output_volume - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn rejects_an_unusable_guild_ceiling() {
        for ceiling in ["0", "1001"] {
            let source = format!(
                r#"
[discord]
token_file = "/run/secrets/discord-token"
max_guilds = {ceiling}
"#
            );
            let config: Config = toml::from_str(&source).unwrap();
            assert!(
                config.validate().is_err(),
                "accepted max_guilds = {ceiling}"
            );
        }
    }
}
