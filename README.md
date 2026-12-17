# Auxide

Auxide is a self-hosted Discord music bot for private servers. Join a voice channel and use
`/play` to search YouTube or queue a public video or playlist. Use `/help` to see the controls.

## Get started

Choose one installation method on an x86-64 Linux host. Both include the YouTube token
provider, use the same configuration, and need only outbound connections.

| Install | What you need |
| --- | --- |
| [Docker Compose](docs/docker-compose.md) | Docker with Compose and two files from a [release](https://github.com/joshcazalas/auxide/releases/latest). No Nix or source checkout needed. |
| [NixOS module](docs/operator-guide.md) | A NixOS flake. The module manages both systemd services and supports encrypted Discord credentials. |

Use a dedicated Discord application with **Public Bot** disabled. By default, Auxide
serves every server you install it in. You can restrict servers, channels, roles, or users
in [config.toml](config.example.toml).

## Features

- a `/help` built from the same list Discord is given, so it can never describe a command
  that is not there;
- private playback progress on `/now-playing` when the player can report it;
- `/play-next` for one track and `/move` for changing waiting positions;
- optional turns by requester with `/fairqueue`, with first-in, first-out ordering by default;
- private confirmation for repeats requested through `/play` and `/play-next`, with direct replays
  through `/history` and optional duplicate filtering on playlists and imports;
- scheduled stops with `/stop after:current` or `/stop minutes:30`, cancelled with `/stop cancel:true`;
- vote-to-skip for the current track, and bulk removal of waiting ones by position or requester;
- a bounded history of what already played, with `/export` and `/import` to save and restore a queue;
- search suggestions while typing `/play`, answered from memory so a keystroke never waits;
- channel-visible results for what was queued, skipped, or stopped, with private search
  pickers and private refusals;
- track cards carrying artwork, uploader, duration, and who asked for it;
- playlist links expanded into the queue in one step, bounded by its track limit;
- unprompted notices for the events nobody asked for — a track that could not be played, and
  why Auxide left a voice channel — plus optional per-track announcements;
- one bounded actor/state machine per guild with stale-completion protection;
- per-command restriction through Discord's own permission editor, over a host-owned allowlist
  for which servers and people may drive the bot at all;
- bounded yt-dlp/Deno subprocesses and fresh audio URL resolution before playback;
- sequential audio streaming with container and decoder validation before playback;
- Songbird voice joining, playback, reconnect/session handling, and DAVE support;
- a fifteen-minute hold on an emptied queue, a pause when the room empties that lifts when
  somebody comes back, and coordinated SIGINT/SIGTERM shutdown;
- structured logs and loopback-only liveness, readiness, and Prometheus endpoints;
- a pinned `x86_64-linux` Nix build, hardened NixOS service, and unprivileged OCI image.

Auxide is written in Rust with Serenity for Discord interactions and Songbird for encrypted
voice. [ADR 0001](docs/adr/0001-rust-serenity-songbird.md) explains the choice of stack.

## Source policy

YouTube support is limited to public, unauthenticated, non-live videos with direct HTTPS audio.
HLS-only videos are skipped so downloads stay bounded and can be cancelled. Auxide does not accept
cookies, log into Google accounts, bypass DRM or access controls, or keep complete media files.
The adapter can be disabled independently with `youtube.enabled = false`. You are responsible for
using sources and content you are permitted to play; this repository does not claim that technical
extractability grants permission.

## Releases

Every Monday at 9:17 a.m. Central time, the [Release workflow](https://github.com/joshcazalas/auxide/actions/workflows/release.yml)
publishes one release containing everything merged into `main` since the last published
release. To ship sooner, select **Run workflow** on `main`. Both paths skip commits that
have already shipped. A manual release resets the starting point for the next Monday.

When there are changes to ship, both paths run the full pull request CI suite on the
exact release commit. Before staging the draft, the workflow runs the offline container
checks on the versioned archive and verifies the binary version and both image references
in the generated Compose file. A failed or cancelled check blocks publication. The live YouTube
probe runs separately, so a temporary source outage cannot block a release.

The first version is `v0.1.0`. After that, apply labels to the original PRs before release.
The largest version increase in the batch wins.

| Change | PR label | Example from `v0.1.2` |
| --- | --- | --- |
| Incompatible change to commands, configuration, CLI, or NixOS options | `breaking-change` | `v1.0.0` |
| Backward-compatible feature | `enhancement` | `v0.2.0` |
| Fix, dependency update, or routine maintenance | `bug`, `dependencies`, or no label | `v0.1.3` |

Release Drafter reads the labels and groups the notes. The workflow tags the exact commit
it built and publishes the [release bundle](https://github.com/joshcazalas/auxide/releases)
and matching `ghcr.io/joshcazalas/auxide:vX.Y.Z` image. The release's `compose.yaml` pins
both services to that image. No version edit or release PR is needed. If publication fails
after staging, retry the original run so the draft and image stay tied to the same commit.

Cargo and ordinary flake builds report `0.0.0-dev`. To reproduce a versioned package
from its checked-out tag, set the version for the Nix evaluation, for example
`AUXIDE_RELEASE_VERSION=0.1.0 nix build --impure .#auxide`. Publishing leaves deployments
and their flake locks untouched.

## Development

Enter the pinned environment and run all local gates:

```console
nix develop
./scripts/check.sh
./scripts/secret-scan.sh
nix flake check --print-build-logs
```

### Cargo updates

Dependabot checks direct and transitive Cargo dependencies weekly. It groups minor
and patch version updates into one PR. Reqwest, Serenity, Songbird, and Symphonia
get separate PRs because their public types must work together. Major upgrades and
security updates stay outside the routine group.

If an upgrade fails CI, keep the PR open. Push the compatibility fix to its branch
and rerun the checks. Closing a Dependabot PR can suppress another proposal for the
same version. If the fix needs a separate PR, keep the upgrade open until the fix
lands and the upgrade passes. Dependabot can have ten Cargo version PRs open at once.

### Nix updates and YouTube checks

Dependabot checks the inputs in `flake.lock` on Wednesdays at 9 a.m. Central.
Merging a `nixpkgs` update refreshes the package set that supplies yt-dlp, Deno,
FFmpeg, and both halves of the YouTube token provider. The yt-dlp plugin and
native server come from the same nixpkgs package and update together in a
single nixpkgs PR. See the [NixOS migration notes](docs/operator-guide.md#the-proof-of-origin-token-provider)
if you previously configured a provider image.

[Source drift](https://github.com/joshcazalas/auxide/actions/workflows/source-drift.yml)
runs `./scripts/source-check.sh` on `main` every Friday at 8:17 a.m. Central.
It checks YouTube search, track metadata, playlists and audio delivery. Search and
autocomplete read the video listings. YouTube can still refuse a listed track when
Auxide requests its audio. The probe inspects candidates until it finds an available
2–5 minute video, checks delivery and decodes it to the end.
Hitting the 30,000-packet cap before the end or ending more than two seconds early
fails the check.
The workflow uses the bot's default 20-second resolver deadline. If a lookup
times out, it retries that probe once with a 60-second deadline so the remaining
checks can still run. A successful retry identifies a slow lookup and the
original timeout still fails the run.
Failures open one `source-drift` issue per incident. This live check runs independently
of merge and release checks.

To run the live checks locally, start the provider in one terminal with
`nix run .#pot-provider -- --host 127.0.0.1 >/dev/null`. In another terminal,
run `nix develop --command ./scripts/source-check.sh` with a local `config.toml`.
The redirect keeps generated tokens out of the terminal. Stop the provider
with Ctrl+C when you finish.

If YouTube changes before the next dependency PR, run `nix flake update nixpkgs`
on a branch and review the lock diff. Use **Run workflow** on that branch to
test the fix. Close the issue once the check passes on `main`.

`config.example.toml` documents every MVP setting. A local `config.toml`, tokens, build outputs,
and release bundles are ignored by Git. These checks do not need a Discord token; only command
registration, the long-running bot, and the explicit voice spike contact Discord.

Check the locked dependencies against the current RustSec advisory database with
the audit tool from the project's pinned Nix input:

```console
nix shell --inputs-from . nixpkgs#cargo-audit --command cargo-audit audit
```

These commands run without Discord. The YouTube commands need network access.

```console
cargo run -- --config config.toml check-config
cargo run -- --config config.toml youtube-search "artist and track"
cargo run -- --config config.toml youtube-inspect \
  'https://www.youtube.com/watch?v=VIDEO_ID'
cargo run -- --config config.toml youtube-playlist \
  'https://www.youtube.com/playlist?list=PLAYLIST_ID'
cargo run -- --config config.toml youtube-probe \
  'https://www.youtube.com/watch?v=VIDEO_ID'
```

`youtube-probe` resolves, parses, and decodes up to 250 audio packets without loading a Discord
token or connecting to Discord. `--packets N` changes the sample size. Seeking is not supported.

## Runtime model

The queue is intentionally ephemeral. Each configured guild has an independent serialized actor,
so concurrent interactions cannot mutate a queue out of order. The actor emits playback directives
to a supervised voice worker; source resolution lives behind an interface and never owns Discord
state. There is no database and no durable YouTube cache in the MVP.

Compose mounts `config.toml` and `secrets/discord.token` read-only into the bot.
The NixOS service reads two server-local systemd credentials:

- `/var/lib/auxide/config.toml`, a root-owned non-secret configuration that releases never
  overwrite; and
- `/var/lib/auxide/discord-token`, a host-encrypted credential created or rotated only by the
  `auxide-credential` administrator command.

The bot makes outbound Discord, YouTube, and media-CDN connections. It requires no public inbound
port. Observability defaults to `127.0.0.1:9090`.

## Current validation boundary

The Rust suite runs the bot against a local Discord gateway and HTTP API. It sends slash
commands, button clicks and voice events from multiple listeners, then checks both the replies
and the tracks handed to the simulated voice channel. To run just these listening sessions,
use `nix develop --command cargo test --locked --lib gateway_tests::sessions`.

These tests need no Discord token. The separate [YouTube checks](#nix-updates-and-youtube-checks)
exercise the live source. To verify Discord voice connections and what listeners actually hear,
use the [private server checks](docs/operator-guide.md#5-private-guild-acceptance-gate).

## License

MIT. See [LICENSE](LICENSE).
