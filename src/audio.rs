mod http;

use std::{
    io::{ErrorKind as IoErrorKind, Read, Result as IoResult, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use reqwest::Client as HttpClient;
use songbird::input::{
    AudioStream, HlsRequest, Input, LiveInput,
    codecs::{get_codec_registry, get_probe},
    core::io::MediaSource,
};
use tokio::time;
use tokio_util::sync::CancellationToken;

use self::http::{CHUNK_TIMEOUT, convert_headers};
use crate::source::{SourceResolver, TrackMetadata};

/// Includes resolution, fetching the headers, and opening the decoder.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);

/// A diagnostic reads at network speed, with no Discord connection or clocked playback.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Converts stable source metadata into a fresh, streaming Songbird input.
///
/// The resolver is called immediately before playback so temporary media URLs are never queued or
/// persisted. The HTTP client accepts only credential-free HTTPS redirects.
#[derive(Clone)]
pub struct AudioPipeline {
    resolver: Arc<dyn SourceResolver>,
    http: HttpClient,
    output_volume: f32,
}

impl std::fmt::Debug for AudioPipeline {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioPipeline")
            .finish_non_exhaustive()
    }
}

impl AudioPipeline {
    /// Builds a bounded HTTP pipeline for resolved media streams.
    ///
    /// # Errors
    ///
    /// Returns an error when the HTTP client cannot be configured.
    pub fn new(resolver: Arc<dyn SourceResolver>, output_volume: f32) -> Result<Self> {
        let http = HttpClient::builder()
            .connect_timeout(Duration::from_secs(10))
            // Also bounds reads made by Songbird's HLS input. Ranged requests
            // have an additional deadline covering the entire chunk.
            .read_timeout(CHUNK_TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let target = attempt.url();
                if attempt.previous().len() >= 5 {
                    attempt.error("media redirect limit exceeded")
                } else if !crate::source::media_url_allowed(target) {
                    attempt.error("media redirect left the YouTube CDN")
                } else {
                    attempt.follow()
                }
            }))
            .user_agent(format!("auxide/{}", crate::VERSION))
            .build()
            .context("failed to build the media HTTP client")?;
        Ok(Self {
            resolver,
            http,
            output_volume,
        })
    }

    /// Level every track starts at, from `playback.output_volume`.
    #[must_use]
    pub const fn output_volume(&self) -> f32 {
        self.output_volume
    }

    /// Resolves a queued track and opens its container and decoder before playback.
    ///
    /// # Errors
    ///
    /// Returns an error when the source cannot be refreshed, supplies invalid headers, or selects
    /// a protocol outside Auxide's allowlist, or the audio cannot be parsed in time.
    pub async fn prepare(&self, track: &TrackMetadata) -> Result<Input> {
        Ok(self.prepare_tracked(track).await?.0)
    }

    pub(crate) async fn prepare_tracked(
        &self,
        track: &TrackMetadata,
    ) -> Result<(Input, StreamHealth)> {
        let cancellation = CancellationToken::new();
        let guard = cancellation.clone().drop_guard();
        let prepared = self.prepare_bounded(track, cancellation).await?;
        guard.disarm();
        Ok(prepared)
    }

    async fn prepare_bounded(
        &self,
        track: &TrackMetadata,
        cancellation: CancellationToken,
    ) -> Result<(Input, StreamHealth)> {
        let health = StreamHealth {
            cancellation: cancellation.clone(),
            ..StreamHealth::default()
        };
        let input = time::timeout(
            PREPARE_TIMEOUT,
            self.prepare_input(track, cancellation, health.clone()),
        )
        .await
        .context("audio preparation timed out")??;
        Ok((input, health))
    }

    async fn prepare_input(
        &self,
        track: &TrackMetadata,
        cancellation: CancellationToken,
        health: StreamHealth,
    ) -> Result<Input> {
        let audio = self.resolver.resolve(track).await?;
        let input = match audio.protocol.as_deref() {
            None | Some("https") => Input::Lazy(Box::new(self.chunked_request(
                track,
                &audio,
                cancellation.clone(),
            )?)),
            Some("m3u8" | "m3u8_native") => HlsRequest::new_with_headers(
                self.http.clone(),
                audio.stream_url.to_string(),
                convert_headers(&audio.headers)?,
            )
            .into(),
            Some(protocol) => bail!("source selected unsupported media protocol {protocol:?}"),
        };
        let Input::Live(LiveInput::Raw(stream), recipe) = input.make_live_async().await? else {
            bail!("audio source did not provide a raw stream");
        };
        let input = Input::Live(
            LiveInput::Raw(AudioStream {
                input: Box::new(SequentialInput {
                    inner: stream.input,
                    health,
                    cancellation,
                }),
            }),
            recipe,
        );
        input
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .context("failed to open audio stream")
    }

    /// Fetches, parses, and decodes a bounded sample through the playback pipeline.
    ///
    /// No Discord token, gateway, voice connection, or audio output is used.
    ///
    /// # Errors
    ///
    /// Returns an error for a zero packet limit, unplayable audio, or a timeout.
    pub async fn probe(&self, track: &TrackMetadata, packets: u32) -> Result<AudioProbe> {
        if packets == 0 {
            bail!("the audio probe needs at least one packet");
        }
        let cancellation = CancellationToken::new();
        let _guard = cancellation.clone().drop_guard();
        let (input, health) = self.prepare_bounded(track, cancellation.clone()).await?;
        let decoding = tokio::task::spawn_blocking(move || {
            decode_sample(input, packets, &cancellation, &health)
        });
        time::timeout(PROBE_TIMEOUT, decoding)
            .await
            .context("audio probe timed out")?
            .context("audio probe task failed")?
    }

    /// Reads the first `wanted` bytes of a track, through the real media path.
    ///
    /// The source probe checks that `YouTube` still answers questions about a
    /// track — its title, its length, what a playlist holds. Answering those is
    /// not the same as handing the track over, and the difference is not
    /// academic: through the whole outage that stopped every song a minute in,
    /// every one of those questions was answered correctly. Resolution had
    /// never broken. Only fetching had, and nothing looked at fetching.
    ///
    /// So this asks for bytes, over the same chunked ranged reader playback
    /// uses, and reports how many arrived. Asking for more than the ceiling
    /// that outage imposed is what makes it a check rather than a formality:
    /// the first megabyte came back fine throughout.
    ///
    /// # Errors
    ///
    /// Returns an error when the track cannot be resolved, the source supplies
    /// headers that are not headers, or the media is served over a protocol
    /// this does not read.
    pub async fn reach(&self, track: &TrackMetadata, wanted: u64) -> Result<MediaReach> {
        let audio = self.resolver.resolve(track).await?;
        match audio.protocol.as_deref() {
            None | Some("https") => {}
            Some(protocol) => bail!("media is served over {protocol:?}, which this cannot read"),
        }
        let request = self.chunked_request(track, &audio, CancellationToken::new())?;
        request.reach(wanted).await
    }
}

/// How much audio a diagnostic actually decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioProbe {
    pub packets: u32,
    pub frames: u64,
    pub reached_end: bool,
}

/// A transport error may reach the parser as EOF and Songbird as a normal end.
/// Record it below the parser, where an ordinary end is still a zero-byte read.
#[derive(Clone, Debug, Default)]
pub(crate) struct StreamHealth {
    failed: Arc<AtomicBool>,
    cancellation: CancellationToken,
}

impl StreamHealth {
    pub(crate) fn cancel_on_drop(&self) -> tokio_util::sync::DropGuard {
        self.cancellation.clone().drop_guard()
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        if self.failed.load(Ordering::Acquire) {
            Err("the audio download was interrupted".to_owned())
        } else {
            Ok(())
        }
    }
}

/// Also checks cancellation during parsing HLS inputs, whose network reads are
/// owned by Songbird. The client's read timeout bounds an in-flight HLS read.
struct SequentialInput {
    health: StreamHealth,
    inner: Box<dyn MediaSource>,
    cancellation: CancellationToken,
}

impl Drop for SequentialInput {
    fn drop(&mut self) {
        // The adapter's async reader can outlive the decoder during a request.
        self.cancellation.cancel();
    }
}

impl Read for SequentialInput {
    fn read(&mut self, buffer: &mut [u8]) -> IoResult<usize> {
        if self.cancellation.is_cancelled() {
            return Err(IoErrorKind::ConnectionAborted.into());
        }
        self.inner.read(buffer).inspect_err(|error| {
            if error.kind() != IoErrorKind::Interrupted {
                self.health.failed.store(true, Ordering::Release);
            }
        })
    }
}

impl Seek for SequentialInput {
    fn seek(&mut self, _position: SeekFrom) -> IoResult<u64> {
        Err(IoErrorKind::Unsupported.into())
    }
}

impl MediaSource for SequentialInput {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

fn decode_sample(
    mut input: Input,
    wanted: u32,
    cancellation: &CancellationToken,
    health: &StreamHealth,
) -> Result<AudioProbe> {
    let parsed = input.parsed_mut().context("audio was not prepared")?;
    let mut probe = AudioProbe {
        packets: 0,
        frames: 0,
        reached_end: false,
    };
    while probe.packets < wanted {
        if cancellation.is_cancelled() {
            bail!("audio probe was cancelled");
        }
        let packet = match parsed.format.next_packet() {
            Ok(packet) => packet,
            Err(symphonia::core::errors::Error::IoError(error))
                if error.kind() == IoErrorKind::UnexpectedEof =>
            {
                health.check().map_err(anyhow::Error::msg)?;
                probe.reached_end = true;
                break;
            }
            Err(error) => return Err(error).context("failed to read an audio packet"),
        };
        if packet.track_id() != parsed.track_id {
            continue;
        }
        let decoded = parsed
            .decoder
            .decode(&packet)
            .context("failed to decode an audio packet")?;
        probe.frames += decoded.frames() as u64;
        probe.packets += 1;
    }
    if probe.frames == 0 {
        bail!("the stream produced no decoded audio");
    }
    Ok(probe)
}

/// What a media probe managed to get, and how much there was to get.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaReach {
    /// Bytes that actually arrived.
    pub fetched: u64,
    /// The whole resource's length, when the origin stated one.
    pub total: Option<u64>,
}

#[cfg(test)]
mod tests {
    /// Guards the dependency wiring that makes playback possible at all.
    ///
    /// Songbird registers only DCA and raw PCM itself and takes Symphonia with
    /// `default-features = false`, so without the direct Symphonia dependency
    /// in `Cargo.toml` these registries are empty, every track fails the
    /// instant it is probed, and nothing in the type system notices.
    #[test]
    fn the_codecs_youtube_audio_needs_are_registered() {
        use songbird::input::codecs::get_codec_registry;
        use symphonia::core::codecs::{CODEC_TYPE_AAC, CODEC_TYPE_OPUS};

        let registry = get_codec_registry();
        assert!(
            registry.get_codec(CODEC_TYPE_OPUS).is_some(),
            "Opus is what WebM and Ogg streams carry"
        );
        assert!(
            registry.get_codec(CODEC_TYPE_AAC).is_some(),
            "AAC is what YouTube's MP4 audio carries"
        );
    }
}
