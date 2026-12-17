//! Ranged HTTP transport, including retries and signed media URL refresh.

use std::{
    collections::BTreeMap,
    io::{Error as IoError, ErrorKind as IoErrorKind, Result as IoResult, SeekFrom},
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt as _, stream};
use reqwest::{
    Client as HttpClient, StatusCode,
    header::{CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE},
};
use songbird::input::{
    AsyncAdapterStream, AsyncMediaSource, AudioStream, AudioStreamError, Compose,
    core::io::MediaSource,
};
use tokio::{
    io::{AsyncRead, AsyncSeek, ReadBuf},
    time,
};
use tokio_util::{io::StreamReader, sync::CancellationToken};

use crate::source::{ResolvedAudio, SourceResolver, TrackMetadata};

use super::{AudioPipeline, MediaReach};

/// Span a single ranged request asks for.
///
/// What `YouTube` insists on is that a `Range` header be present at all, not
/// that it be narrow. Measured against one freshly resolved URL, spans of
/// 1 MiB, 2 MiB, an open-ended `bytes=N-`, and the whole 4 MiB file were each
/// served in under a fifth of a second; the same URL with no `Range` header was
/// answered 200 and then paced at about 30 KiB/s, near the track's own bitrate
/// and far too slow to stay ahead of playback.
///
/// So this span is a memory budget, not a limit the origin imposes. A mebibyte
/// is roughly a minute of Opus, which puts an ordinary song at four requests.
const CHUNK_SPAN: u64 = 1024 * 1024;

/// Deadline for one chunk: connection, headers, and body together.
///
/// A single deadline can cover the body now that a chunk is drained as fast as
/// the network delivers it rather than as fast as the song is listened to. A
/// mebibyte inside thirty seconds needs 280 kbit/s, well under what the voice
/// connection this feeds already requires.
pub(super) const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

/// Attempts one URL gets at a chunk that never arrived, before it is stale.
///
/// Only for a chunk that failed on the way — a refused one is not retried at
/// all, because a status is the origin's answer and it will give the same one.
const CHUNK_ATTEMPTS: u32 = 3;

/// Pause before retrying a chunk, multiplied by the attempt that just failed.
///
/// This covers a dropped connection, a reset, a request that ran out of time —
/// the failures where nothing was said and trying again is the whole remedy. It
/// once covered refusals too, on the belief that a 403 meant `YouTube` was
/// rate-limiting and waiting would clear it. Measurement said otherwise: the
/// identical range requested twice in a row was answered 206 both times while a
/// chunk past a ceiling was refused every time, however long the wait.
const RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// Audio buffered between the network and the decoder.
///
/// Songbird's adapter pulls from this stream only while its ring buffer has
/// room, so this figure is the entire read-ahead. The 64 KiB used before left
/// about four seconds of slack, which a single retry outlasts; a mebibyte is
/// roughly a minute of Opus.
const READ_AHEAD: usize = 1024 * 1024;

/// How many times one stream may resolve a fresh media URL before giving up.
///
/// A signed URL can be refused from the moment it is issued, and asking the
/// source again reliably produces one that is not, so a refusal is treated as a
/// stale URL rather than as an unplayable track.
const MAX_URL_REFRESHES: u32 = 3;

/// Pause before resolving a fresh URL, multiplied by the refresh being made.
const REFRESH_BACKOFF: Duration = Duration::from_secs(2);

/// Bytes a stream must deliver before a later failure stops counting against
/// [`MAX_URL_REFRESHES`].
///
/// Roughly half a minute of audio, which is enough to distinguish a URL that
/// never worked from one that carried the track for a while.
const PROGRESS_RESETS_REFRESHES: u64 = 512 * 1024;

/// A media stream fetched as a sequence of bounded ranged requests.
///
/// Songbird's own [`songbird::input::HttpRequest`] issues one unranged request
/// for the whole resource and then reads it as the song is listened to, which
/// is the pair of things `YouTube` will not tolerate: it paces an unranged
/// response to about the track's bitrate, and it closes any response the client
/// falls behind on. Each chunk here is asked for by range and read to the end
/// before the next is asked for, so the network is never waiting on playback.
///
/// It cannot be made to chunk either: its adapter only retries after a read
/// *error*, so a deliberately short response would read as a clean end of track
/// and truncate playback rather than continue.
#[derive(Clone)]
pub(super) struct ChunkedHttpRequest {
    client: HttpClient,
    resolver: Arc<dyn SourceResolver>,
    track: TrackMetadata,
    format_id: Option<String>,
    url: String,
    headers: HeaderMap,
    cancellation: CancellationToken,
}

impl std::fmt::Debug for ChunkedHttpRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The media URL is a signed, short-lived credential of sorts and has no
        // place in a log line or a panic message.
        formatter
            .debug_struct("ChunkedHttpRequest")
            .field("source_id", &self.track.source_id)
            .finish_non_exhaustive()
    }
}

/// What one ranged request came back with.
enum Chunk {
    /// Bytes covering the requested range, and the resource length when the
    /// origin stated one.
    Range { bytes: Bytes, total: Option<u64> },
    /// The origin ignored the range and answered with the whole resource, so
    /// there is nothing left to ask for.
    Whole(reqwest::Response),
    /// HTTP 416, optionally with the resource length from `bytes */N`.
    Unsatisfied(Option<u64>),
}

enum BodyState {
    Range {
        position: u64,
        total: Option<u64>,
    },
    Whole {
        response: reqwest::Response,
        skip: u64,
        received: u64,
    },
}

fn remember_length(length: &OnceLock<u64>, size: u64) -> IoResult<()> {
    match size.cmp(length.get_or_init(|| size)) {
        std::cmp::Ordering::Equal => Ok(()),
        std::cmp::Ordering::Less => Err(IoError::new(
            IoErrorKind::UnexpectedEof,
            "media response shorter than the original length",
        )),
        std::cmp::Ordering::Greater => Err(IoError::new(
            IoErrorKind::InvalidData,
            "media length changed during playback",
        )),
    }
}

impl AudioPipeline {
    pub(super) fn chunked_request(
        &self,
        track: &TrackMetadata,
        audio: &ResolvedAudio,
        cancellation: CancellationToken,
    ) -> Result<ChunkedHttpRequest> {
        // Segment playlists would bypass the cancellation, host and buffering
        // limits enforced by this reader. Reject them before any network I/O.
        if audio.protocol.as_deref() != Some("https") {
            anyhow::bail!("the source did not provide a direct HTTPS audio stream");
        }
        Ok(ChunkedHttpRequest {
            client: self.http.clone(),
            resolver: Arc::clone(&self.resolver),
            track: track.clone(),
            format_id: audio.byte_format().map(str::to_owned),
            url: audio.stream_url.to_string(),
            headers: convert_headers(&audio.headers)?,
            cancellation,
        })
    }
}

impl ChunkedHttpRequest {
    pub(super) async fn reach(&self, wanted: u64) -> Result<MediaReach> {
        let total = self.probe_length().await;
        let mut stream = tokio::io::AsyncReadExt::take(self.open(0), wanted);
        let mut fetched = 0;
        let mut buffer = vec![0_u8; 64 * 1024];
        while fetched < wanted {
            let read = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await?;
            if read == 0 {
                break;
            }
            fetched += read as u64;
        }
        Ok(MediaReach { fetched, total })
    }

    /// Streams the resource from `offset`, one [`CHUNK_SPAN`] request at a time.
    ///
    /// Remember the first stated length across retries of the same stream.
    fn body(
        &self,
        start: u64,
        length: Arc<OnceLock<u64>>,
    ) -> impl Stream<Item = IoResult<Bytes>> + Send + Sync + use<> {
        let request = self.clone();

        stream::try_unfold(
            BodyState::Range {
                position: start,
                total: length.get().copied(),
            },
            move |mut state| {
                let request = request.clone();
                let length = Arc::clone(&length);
                async move {
                    loop {
                        match &mut state {
                            BodyState::Whole { response, skip, received } => {
                                let Some(bytes) = response
                                    .chunk()
                                    .await
                                    .map_err(|e| IoError::other(e.without_url()))?
                                else {
                                    if *skip != 0 || length.get().is_some_and(|end| *received < *end) {
                                        return Err(IoError::new(IoErrorKind::UnexpectedEof, "whole media response ended early"));
                                    }
                                    return Ok(None);
                                };
                                // Count from byte zero, including the prefix we
                                // already delivered before the range was ignored.
                                *received += bytes.len() as u64;
                                if length.get().is_some_and(|end| *received > *end) {
                                    return Err(IoError::new(IoErrorKind::InvalidData, "whole media response exceeded the original length"));
                                }
                                let dropped = usize::try_from(*skip)
                                    .unwrap_or(usize::MAX)
                                    .min(bytes.len());
                                *skip -= dropped as u64;
                                if dropped < bytes.len() {
                                    return Ok(Some((bytes.slice(dropped..), state)));
                                }
                            }
                            BodyState::Range { position, total } => {
                                if total.is_some_and(|end| *position >= end) {
                                    return Ok(None);
                                }
                                match request.chunk(*position, *total).await? {
                                    Chunk::Unsatisfied(stated) => {
                                        // A clean end bypasses Songbird's bounded URL refresh.
                                        // Trust an earlier length even if this response omits it.
                                        if total.or(stated).map_or(*position == 0, |end| *position < end) {
                                            return Err(IoError::new(
                                                IoErrorKind::UnexpectedEof,
                                                format!("media range refused at byte {position} before the end"),
                                            ));
                                        }
                                        return Ok(None);
                                    }
                                    Chunk::Whole(response) => {
                                        if let Some(size) = response.content_length() {
                                            remember_length(&length, size)?;
                                        }
                                        state = BodyState::Whole {
                                            response,
                                            skip: *position,
                                            received: 0,
                                        }
                                    }
                                    Chunk::Range {
                                        bytes,
                                        total: stated,
                                    } => {
                                        *position += bytes.len() as u64;
                                        if let Some(size) = stated {
                                            remember_length(&length, size)?;
                                            *total = Some(size);
                                        }
                                        return Ok(Some((bytes, state)));
                                    }
                                }
                            }
                        }
                    }
                }
            },
        )
        .take_until(self.cancellation.clone().cancelled_owned())
    }

    /// Fetches one chunk, giving the URL in hand a few spaced attempts first.
    ///
    /// A refusal is more often `YouTube` rate-limiting this host than a URL
    /// that has gone bad, and the caller's remedy for a bad URL — resolving a
    /// fresh one — spends another request against that same limit. Waiting is
    /// what clears it, so the URL is only declared stale once pausing has not
    /// helped.
    async fn chunk(&self, position: u64, total: Option<u64>) -> IoResult<Chunk> {
        let last = range_end(position, total);
        let mut attempt = 1;
        loop {
            let error = match self.fetch(position, last).await {
                Ok(chunk) => return Ok(chunk),
                Err(error) => error,
            };
            // A status is an answer, not a hiccup. The origin has said what it
            // will do with this request, and asking again in a second gets the
            // same sentence — only a different URL can be answered differently,
            // and that is the caller's move rather than this loop's.
            //
            // Against the megabyte ceiling YouTube spent a while enforcing,
            // waiting it out cost twelve requests and three quarters of a
            // minute per track to arrive at the refusal the first one gave, and
            // made a wall look like rate limiting for a day.
            if error.kind() == IoErrorKind::PermissionDenied {
                tracing::warn!(%error, position, last, "media chunk was refused; the same URL will not answer differently");
                return Err(error);
            }
            if attempt >= CHUNK_ATTEMPTS {
                tracing::warn!(%error, position, last, attempts = attempt, "media chunk failed on every attempt");
                return Err(error);
            }
            let pause = RETRY_BACKOFF * attempt;
            tracing::warn!(%error, position, last, attempt, "media chunk failed; retrying the same URL");
            time::sleep(pause).await;
            attempt += 1;
        }
    }

    /// Issues one ranged request and drains its body at network speed.
    ///
    /// Draining promptly is the point of the whole arrangement. `YouTube` cuts
    /// off a response the client is not keeping up with: reading a mebibyte
    /// chunk at the ~16 KiB/s a song is listened to got 800 KiB of it before
    /// the connection was closed, reproducibly and at around fifty seconds
    /// every time. That reached the decoder as a truncated container and ended
    /// the track two thirds of the way through.
    async fn fetch(&self, position: u64, last: u64) -> IoResult<Chunk> {
        let sent = self
            .client
            .get(&self.url)
            .headers(self.headers.clone())
            .header(RANGE, format!("bytes={position}-{last}"))
            .send();

        let chunk = async {
            let mut response = sent
                .await
                .map_err(|error| IoError::other(error.without_url()))?;
            let status = response.status();
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                let length = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.strip_prefix("bytes */"))
                    .and_then(|length| length.parse().ok());
                return Ok(Chunk::Unsatisfied(length));
            }
            if !status.is_success() {
                // `PermissionDenied` marks this as the origin's answer rather
                // than something that went wrong on the way, which is what
                // stops the caller asking again. Songbird's call to try_resume
                // still gets its turn, and a fresh URL is the one thing that
                // could be answered differently.
                return Err(IoError::new(
                    IoErrorKind::PermissionDenied,
                    format!(
                        "media request for bytes {position}-{last} was refused with status {status}"
                    ),
                ));
            }
            if status == StatusCode::OK {
                return Ok(Chunk::Whole(response));
            }
            if status != StatusCode::PARTIAL_CONTENT {
                return Err(IoError::new(
                    IoErrorKind::InvalidData,
                    "unexpected media response status",
                ));
            }
            let (first, end, total) = content_range(response.headers())
                .filter(|(first, end, _)| *first == position && *end <= last)
                .ok_or_else(|| {
                    IoError::new(IoErrorKind::InvalidData, "unexpected media byte range")
                })?;
            let expected = usize::try_from(end - first + 1).map_err(IoError::other)?;
            let mut bytes = BytesMut::new();
            while let Some(part) = response
                .chunk()
                .await
                .map_err(|e| IoError::other(e.without_url()))?
            {
                if part.len() > expected - bytes.len() {
                    return Err(IoError::new(
                        IoErrorKind::InvalidData,
                        "media body exceeds its byte range",
                    ));
                }
                bytes.extend_from_slice(&part);
            }
            if bytes.len() != expected {
                return Err(IoError::new(
                    IoErrorKind::UnexpectedEof,
                    "incomplete media byte range",
                ));
            }
            Ok(Chunk::Range {
                bytes: bytes.freeze(),
                total,
            })
        };

        match time::timeout(CHUNK_TIMEOUT, chunk).await {
            Ok(chunk) => chunk,
            Err(_) => Err(IoError::new(
                IoErrorKind::TimedOut,
                format!("media request for bytes {position}-{last} timed out"),
            )),
        }
    }

    /// Builds the stream without first probing the URL.
    ///
    /// An earlier version asked for a single byte here to fail fast. That was
    /// worse than useless: a one-byte range is accepted even by a URL that
    /// refuses every real chunk, so it reported success and left the failure to
    /// surface later as a container that would not parse.
    fn open(&self, offset: u64) -> ChunkedHttpStream {
        self.open_with_length(offset, Arc::default())
    }

    fn open_with_length(&self, offset: u64, length: Arc<OnceLock<u64>>) -> ChunkedHttpStream {
        ChunkedHttpStream {
            stream: Box::pin(StreamReader::new(self.body(offset, Arc::clone(&length)))),
            length,
            request: self.clone(),
            start: offset,
            refreshes: 0,
        }
    }

    /// Asks the origin for the resource length for the byte-fetch diagnostic.
    /// Playback learns this from its first chunk and does not make a length probe.
    async fn probe_length(&self) -> Option<u64> {
        let response = self
            .client
            .get(&self.url)
            .headers(self.headers.clone())
            .header(RANGE, "bytes=0-0")
            .timeout(CHUNK_TIMEOUT)
            .send()
            .await
            .ok()?;
        if response.status() != StatusCode::PARTIAL_CONTENT {
            tracing::debug!(status = %response.status(), "origin ignored the length probe");
            return None;
        }
        let total = content_range_total(response.headers());
        if total.is_none() {
            tracing::debug!("origin stated no length");
        }
        total
    }
}

/// Last byte a chunk starting at `position` should ask for.
///
/// Clamping to a known total keeps the final chunk of a track from reaching
/// past the end of the resource, which an origin is free to answer with a
/// refusal rather than with the bytes that do exist.
fn range_end(position: u64, total: Option<u64>) -> u64 {
    let span = position.saturating_add(CHUNK_SPAN - 1);
    match total {
        Some(total) => span.min(total.saturating_sub(1)),
        None => span,
    }
}

/// Reads the total resource length out of a `Content-Range: bytes A-B/TOTAL` header.
fn content_range_total(headers: &HeaderMap) -> Option<u64> {
    content_range(headers)?.2
}

fn content_range(headers: &HeaderMap) -> Option<(u64, u64, Option<u64>)> {
    let value = headers
        .get(CONTENT_RANGE)?
        .to_str()
        .ok()?
        .strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (first, end) = range.split_once('-')?;
    let (first, end) = (first.parse().ok()?, end.parse().ok()?);
    let total = if total == "*" {
        None
    } else {
        Some(total.parse().ok()?)
    };
    (first <= end && total.is_none_or(|length| end < length)).then_some((first, end, total))
}

struct ChunkedHttpStream {
    stream: Pin<Box<dyn AsyncRead + Send + Sync>>,
    length: Arc<OnceLock<u64>>,
    request: ChunkedHttpRequest,
    /// Offset in the resource this stream was opened at.
    start: u64,
    refreshes: u32,
}

impl AsyncRead for ChunkedHttpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        AsyncRead::poll_read(self.stream.as_mut(), context, buffer)
    }
}

impl AsyncSeek for ChunkedHttpStream {
    fn start_seek(self: Pin<&mut Self>, _position: SeekFrom) -> IoResult<()> {
        Err(IoErrorKind::Unsupported.into())
    }

    fn poll_complete(self: Pin<&mut Self>, _context: &mut TaskContext<'_>) -> Poll<IoResult<u64>> {
        Poll::Ready(Err(IoErrorKind::Unsupported.into()))
    }
}

#[async_trait]
impl AsyncMediaSource for ChunkedHttpStream {
    // Songbird 0.6 retains pending read-ahead bytes across a seek. Symphonia
    // can seek while opening a WebM, even without a user seek command, and then
    // parse bytes from the wrong position. Network inputs are sequential only.
    fn is_seekable(&self) -> bool {
        false
    }

    async fn byte_len(&self) -> Option<u64> {
        None
    }

    /// Continues the track after a read error, on a freshly resolved URL.
    ///
    /// A signed media URL can be refused from the moment it is issued, and
    /// asking the source again yields one that is not. Resolution is already
    /// just-in-time for exactly this reason, so a refusal is treated as a stale
    /// URL rather than as an unplayable track. Songbird calls this on any read
    /// error, which is what makes it the right place to do it.
    async fn try_resume(
        &mut self,
        offset: u64,
    ) -> Result<Box<dyn AsyncMediaSource>, AudioStreamError> {
        let cancellation = self.request.cancellation.clone();
        cancellation
            .run_until_cancelled(self.resume_at(offset))
            .await
            .unwrap_or(Err(AudioStreamError::Unsupported))
    }
}

impl ChunkedHttpStream {
    async fn resume_at(
        &mut self,
        offset: u64,
    ) -> Result<Box<dyn AsyncMediaSource>, AudioStreamError> {
        // Songbird counts bytes from the start of the input, so `offset` is an
        // absolute position and the distance from where this stream opened is
        // what it managed to deliver.
        //
        // A stream that played for a while before faltering is not a bad URL,
        // so it does not spend the budget meant for one. Without this a long
        // track exhausts its refreshes on unrelated hiccups and stops early.
        let delivered = offset.saturating_sub(self.start);
        let progressed = delivered >= PROGRESS_RESETS_REFRESHES;
        if !progressed && self.refreshes >= MAX_URL_REFRESHES {
            tracing::warn!(
                offset,
                delivered,
                "giving up after refreshing the media URL repeatedly"
            );
            return Err(AudioStreamError::Unsupported);
        }
        let refreshes = if progressed { 1 } else { self.refreshes + 1 };
        tracing::warn!(offset, refreshes, "resolving a fresh media URL mid-track");
        // Resolving is itself a request against whatever limit just refused
        // this one, so the refreshes are spaced rather than fired back to back.
        // The read-ahead buffer covers about a minute, which is room enough.
        time::sleep(REFRESH_BACKOFF * refreshes).await;

        let audio = self
            .request
            .resolver
            .resolve(&self.request.track)
            .await
            .map_err(|error| AudioStreamError::Fail(Box::new(error)))?;
        if audio.metadata.source_id != self.request.track.source_id {
            let message: Box<dyn std::error::Error + Send + Sync + 'static> =
                "resolved media identity changed mid-track".into();
            return Err(AudioStreamError::Fail(message));
        }

        // Offsets belong to one encoding of the video. Even the same video
        // can resolve to a different container, bitrate, or HLS playlist.
        let format = audio.byte_format();
        if audio.protocol.as_deref() != Some("https")
            || (offset != 0 && (format.is_none() || format != self.request.format_id.as_deref()))
        {
            return Err(AudioStreamError::Fail(
                "cannot resume audio at a byte offset after a format change or missing format ID"
                    .into(),
            ));
        }

        let mut request = self.request.clone();
        request.format_id = format.map(str::to_owned);
        request.url = audio.stream_url.to_string();
        request.headers = convert_headers(&audio.headers)
            .map_err(|error| AudioStreamError::Fail(error.into()))?;
        // Resuming at byte zero can select another encoding. A nonzero
        // resume must still reach the end promised by the original URL.
        let mut resumed = if offset == 0 {
            request.open(0)
        } else {
            request.open_with_length(offset, Arc::clone(&self.length))
        };
        resumed.refreshes = refreshes;
        Ok(Box::new(resumed) as Box<dyn AsyncMediaSource>)
    }
}

#[async_trait]
impl Compose for ChunkedHttpRequest {
    fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        Err(AudioStreamError::Unsupported)
    }

    async fn create_async(
        &mut self,
    ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        let stream = self.open(0);
        Ok(AudioStream {
            input: Box::new(AsyncAdapterStream::new(Box::new(stream), READ_AHEAD))
                as Box<dyn MediaSource>,
        })
    }

    fn should_create_async(&self) -> bool {
        true
    }
}

fn convert_headers(headers: &BTreeMap<String, String>) -> Result<HeaderMap> {
    let mut converted = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("source returned an invalid HTTP header name: {name:?}"))?;
        let value = HeaderValue::from_str(value)
            .with_context(|| format!("source returned an invalid value for header {name}"))?;
        converted.insert(name, value);
    }
    Ok(converted)
}

#[cfg(test)]
mod tests;
