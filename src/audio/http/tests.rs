use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::TcpListener,
};
use url::Url;

use super::*;
use crate::source::SourceError;

/// How a fake origin should answer one request.
#[derive(Clone, Copy)]
enum Reply {
    /// Serve the requested range in full.
    Full,
    /// Serve only this many of the requested bytes, and say so honestly.
    Short(usize),
    /// Ignore the range and serve this many bytes from the beginning.
    Whole { size: usize, declare_length: bool },
    /// Refuse, with a status. An answer, however unwelcome.
    Refuse(u16),
    /// Redirect to another path on the loopback server, outside the media CDN.
    Redirect,
    /// Answer nothing at all and hang up, the way a dropped connection does.
    Drop,
}

struct Origin {
    url: String,
    /// Every range asked for, in order.
    ranges: Arc<Mutex<Vec<(u64, u64)>>>,
    headers: Arc<Mutex<Vec<String>>>,
}

/// Serves ranges of `body` over HTTP/1.1, one `replies` entry per request.
async fn origin(body: Arc<Vec<u8>>, replies: Vec<Reply>) -> Origin {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/media", listener.local_addr().unwrap());
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&ranges);
    let headers = Arc::new(Mutex::new(Vec::new()));
    let request_heads = Arc::clone(&headers);

    tokio::spawn(async move {
        let total = body.len();
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).await.is_err() {
                    return;
                }
                head.push(byte[0]);
            }

            let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let range = head
                .split("range: bytes=")
                .nth(1)
                .and_then(|rest| rest.split("\r\n").next())
                .expect("every media request must carry a bounded range");
            let (start, end) = range.split_once('-').unwrap();
            let (start, end): (u64, u64) = (start.parse().unwrap(), end.parse().unwrap());
            recorded.lock().unwrap().push((start, end));
            request_heads.lock().unwrap().push(head);

            let start = usize::try_from(start).unwrap();
            let asked = usize::try_from(end).unwrap().min(total - 1) - start + 1;
            let served = match reply {
                Reply::Whole {
                    size,
                    declare_length,
                } => {
                    let length = if declare_length {
                        format!("Content-Length: {size}\r\n")
                    } else {
                        String::new()
                    };
                    let head = format!("HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n");
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body[..size]).await;
                    let _ = socket.shutdown().await;
                    continue;
                }
                Reply::Redirect => {
                    socket
                        .write_all(b"HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                    continue;
                }
                Reply::Refuse(status) => {
                    let refusal = format!(
                        "HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(refusal.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    continue;
                }
                Reply::Drop => {
                    let _ = socket.shutdown().await;
                    continue;
                }
                Reply::Full => asked,
                Reply::Short(bytes) => bytes.min(asked),
            };

            let last = start + served - 1;
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\n\
                 Content-Range: bytes {start}-{last}/{total}\r\n\
                 Content-Length: {served}\r\n\
                 Connection: close\r\n\r\n"
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body[start..=last]).await;
            let _ = socket.shutdown().await;
        }
    });

    Origin {
        url,
        ranges,
        headers,
    }
}

/// Stands in for the source, and fails the test if a stream reaches for it.
struct UnusedResolver;

struct TestResolver {
    url: Url,
    refreshed: Option<Url>,
    lookups: AtomicUsize,
}

impl TestResolver {
    fn new(url: &str) -> Self {
        Self {
            url: Url::parse(url).unwrap(),
            refreshed: None,
            lookups: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl SourceResolver for TestResolver {
    async fn search(&self, _query: &str) -> Result<Vec<TrackMetadata>, SourceError> {
        Err(SourceError::Disabled)
    }
    async fn inspect(&self, _url: &Url) -> Result<TrackMetadata, SourceError> {
        Err(SourceError::Disabled)
    }
    async fn resolve(&self, track: &TrackMetadata) -> Result<ResolvedAudio, SourceError> {
        let lookup = self.lookups.fetch_add(1, Ordering::Relaxed);
        let (url, headers) = match (&self.refreshed, lookup) {
            (None, _) => (&self.url, BTreeMap::new()),
            (Some(_), 0) => (
                &self.url,
                BTreeMap::from([("X-Media".into(), "original".into())]),
            ),
            (Some(url), _) => (url, BTreeMap::from([("X-Media".into(), "renewed".into())])),
        };
        Ok(ResolvedAudio {
            metadata: track.clone(),
            stream_url: url.clone(),
            headers,
            protocol: Some("https".to_owned()),
            format_id: Some("251".to_owned()),
        })
    }
    fn accepts(&self, _url: &Url) -> Result<(), SourceError> {
        Ok(())
    }
    async fn playlist(&self, _url: &Url) -> Result<Option<crate::source::Playlist>, SourceError> {
        Err(SourceError::Disabled)
    }
}

fn pipeline(url: &str) -> AudioPipeline {
    AudioPipeline::new(Arc::new(TestResolver::new(url)), 0.5).unwrap()
}

#[async_trait]
impl SourceResolver for UnusedResolver {
    async fn search(&self, _query: &str) -> Result<Vec<TrackMetadata>, SourceError> {
        unreachable!()
    }
    async fn inspect(&self, _url: &Url) -> Result<TrackMetadata, SourceError> {
        unreachable!()
    }
    async fn resolve(&self, _track: &TrackMetadata) -> Result<ResolvedAudio, SourceError> {
        panic!("a chunk the origin went on to serve must not cost a fresh media URL")
    }
    fn accepts(&self, _url: &Url) -> Result<(), SourceError> {
        unreachable!()
    }
    async fn playlist(&self, _url: &Url) -> Result<Option<crate::source::Playlist>, SourceError> {
        unreachable!()
    }
}

fn request(url: &str) -> ChunkedHttpRequest {
    ChunkedHttpRequest {
        client: HttpClient::new(),
        resolver: Arc::new(UnusedResolver),
        track: TrackMetadata {
            source_id: "source-id".to_owned(),
            canonical_url: Url::parse("https://www.youtube.com/watch?v=source-id").unwrap(),
            title: "Example".to_owned(),
            channel: None,
            duration: Duration::from_millis(250),
            thumbnail_url: None,
        },
        url: url.to_owned(),
        format_id: Some("251".to_owned()),
        headers: HeaderMap::new(),
        cancellation: CancellationToken::new(),
    }
}

#[tokio::test]
async fn playback_and_probes_reject_playlists_before_downloading() {
    let url = "https://example.test/audio";
    let pipeline = pipeline(url);
    let track = request(url).track;
    let mut audio = pipeline.resolver.resolve(&track).await.unwrap();
    for protocol in [Some("m3u8"), Some("m3u8_native"), None] {
        audio.protocol = protocol.map(str::to_owned);
        assert!(
            pipeline
                .chunked_request(&track, &audio, CancellationToken::new())
                .is_err()
        );
    }
}

#[tokio::test]
async fn an_exhausted_refresh_budget_stops_before_another_lookup() {
    // UnusedResolver panics if we reach the network recovery path again.
    let mut stream = request("https://expired.example.test/media").open(1024);
    stream.refreshes = MAX_URL_REFRESHES;
    let result = time::timeout(Duration::from_secs(1), stream.try_resume(1024))
        .await
        .unwrap();
    assert!(matches!(result, Err(AudioStreamError::Unsupported)));
}

#[tokio::test]
async fn refreshed_urls_only_resume_a_matching_format() {
    let body = media(4096);
    let origin = origin(Arc::clone(&body), vec![Reply::Full]).await;
    let mut same = request("https://expired.example.test/media");
    same.resolver = Arc::new(TestResolver::new(&origin.url));
    let mut changed = same.clone();
    changed.format_id = Some("140".into());
    let mut unknown = same.clone();
    unknown.format_id = None;
    let mut same = same.open(0);
    let mut changed = changed.open(0);
    let mut unknown = unknown.open(0);
    let (resumed, changed, unknown) = tokio::join!(
        same.try_resume(1024),
        changed.try_resume(1024),
        unknown.try_resume(1024)
    );
    assert!(matches!(changed, Err(AudioStreamError::Fail(_))));
    assert!(matches!(unknown, Err(AudioStreamError::Fail(_))));
    let mut bytes = Vec::new();
    resumed.unwrap().read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, body[1024..]);
    assert_eq!(origin.ranges.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn refresh_preserves_the_known_end_on_a_lengthless_refusal() {
    let server = origin(
        media(4096),
        vec![Reply::Short(1024), Reply::Refuse(403), Reply::Refuse(416)],
    )
    .await;
    let mut original = request(&server.url);
    original.resolver = Arc::new(TestResolver::new(&server.url));
    let mut before = original.open(0);
    let mut bytes = Vec::new();
    assert!(before.read_to_end(&mut bytes).await.is_err());
    assert_eq!(bytes.len(), 1024);
    let mut resumed = before.try_resume(1024).await.unwrap();
    assert_eq!(
        resumed.read_to_end(&mut bytes).await.unwrap_err().kind(),
        IoErrorKind::UnexpectedEof
    );
    assert_eq!(server.ranges.lock().unwrap().last(), Some(&(1024, 4095)));
}

/// Bytes a repeat or a misordered chunk cannot hide in.
fn media(len: usize) -> Arc<Vec<u8>> {
    let mut value = 1u32;
    Arc::new(
        (0..len)
            .map(|_| {
                value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                u8::try_from(value >> 24).unwrap()
            })
            .collect(),
    )
}

/// An origin that answers `200` and sends the whole file, range or not.
async fn origin_ignoring_ranges(body: Arc<Vec<u8>>) -> Origin {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/media", listener.local_addr().unwrap());
    let ranges = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Origin {
        url,
        ranges,
        headers: Arc::default(),
    }
}

async fn play(request: &ChunkedHttpRequest) -> Vec<u8> {
    let mut played = Vec::new();
    request
        .open(0)
        .read_to_end(&mut played)
        .await
        .expect("the stream must reach the end of the resource");
    played
}

#[tokio::test]
async fn the_media_client_rejects_redirects_outside_the_cdn() {
    let origin = origin(media(128), vec![Reply::Redirect, Reply::Full]).await;
    let error = pipeline(&origin.url)
        .http
        .get(&origin.url)
        .header(RANGE, "bytes=0-127")
        .send()
        .await
        .unwrap_err();
    assert!(error.is_redirect());
    assert_eq!(*origin.ranges.lock().unwrap(), [(0, 127)]);
}

#[tokio::test]
async fn fetch_respects_small_and_unaligned_byte_limits() {
    for wanted in [1, 65_537] {
        let origin = origin(media(100_000), vec![Reply::Full; 2]).await;
        let sample = request(&origin.url).reach(wanted).await.unwrap();
        assert_eq!(sample.fetched, wanted);
        assert_eq!(sample.total, Some(100_000));
    }
}

#[tokio::test]
async fn a_known_length_never_enables_seeking() {
    let body = media(8192);
    let origin = origin(Arc::clone(&body), vec![Reply::Full; 2]).await;
    let request = request(&origin.url);
    assert_eq!(request.probe_length().await, Some(8192));
    let mut stream = request.open(0);
    assert!(!stream.is_seekable());
    for position in [SeekFrom::Start(0), SeekFrom::Current(0), SeekFrom::End(-1)] {
        assert_eq!(
            stream.seek(position).await.unwrap_err().kind(),
            IoErrorKind::Unsupported
        );
    }
    let mut actual = Vec::new();
    stream.read_to_end(&mut actual).await.unwrap();
    assert_eq!(actual, *body, "refusing a seek must not disturb the stream");
    assert_eq!(
        *origin.ranges.lock().unwrap(),
        [(0, 0), (0, CHUNK_SPAN - 1)]
    );
}

#[tokio::test]
async fn the_songbird_adapter_preserves_bytes_across_multiple_chunks() {
    let body = media(2 * READ_AHEAD + 4096);
    let origin = origin(Arc::clone(&body), vec![Reply::Full; 3]).await;
    let mut input = request(&origin.url).create_async().await.unwrap().input;
    assert!(!input.is_seekable());
    let actual = tokio::task::spawn_blocking(move || {
        assert_eq!(
            input.seek(SeekFrom::Start(0)).unwrap_err().kind(),
            IoErrorKind::Unsupported
        );
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes).unwrap();
        bytes
    })
    .await
    .unwrap();
    assert_eq!(actual, *body);
}

#[tokio::test]
async fn network_audio_opens_and_decodes_without_seeking() {
    let fixtures: [&[u8]; 3] = [
        include_bytes!("../../../tests/fixtures/tone.webm"),
        include_bytes!("../../../tests/fixtures/tone.m4a"),
        include_bytes!("../../../tests/fixtures/tone-fragmented.m4a"),
    ];
    for fixture in fixtures {
        let origin = origin(Arc::new(fixture.to_vec()), vec![Reply::Full; 2]).await;
        let probe = pipeline(&origin.url)
            .probe(&request(&origin.url).track, 250)
            .await
            .unwrap();
        assert!(probe.packets > 0);
        assert!(
            probe.frames >= 10_000,
            "a quarter-second tone must actually decode"
        );
        assert!(probe.reached_end);
        assert_eq!(
            *origin.ranges.lock().unwrap(),
            [(0, CHUNK_SPAN - 1)],
            "no length probe or container seeks"
        );
    }
}

#[tokio::test]
async fn the_probe_distinguishes_a_packet_limit_from_a_premature_clean_end() {
    let tone = include_bytes!("../../../tests/fixtures/tone.webm");
    let server = origin(Arc::new(tone.to_vec()), vec![Reply::Full; 3]).await;
    let pipeline = pipeline(&server.url);
    let mut track = request(&server.url).track;
    track.duration = Duration::from_secs(210);
    let sample = pipeline.probe(&track, 3).await.unwrap();
    assert_eq!(sample.packets, 3);
    assert!(!sample.reached_end);
    let error = pipeline.probe(&track, 30_000).await.unwrap_err();
    assert!(error.to_string().contains("audio ended early"), "{error}");
    // 250 ms of real audio plus a small metadata discrepancy is acceptable.
    track.duration = Duration::from_millis(2_200);
    assert!(pipeline.probe(&track, 30_000).await.unwrap().reached_end);
}

#[tokio::test]
async fn a_full_response_delivers_the_first_bytes_before_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/media", listener.local_addr().unwrap());
    let (release, finish) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = [0; 1024];
        assert!(socket.read(&mut head).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc")
            .await
            .unwrap();
        finish.await.unwrap();
        socket.write_all(b"def").await.unwrap();
    });
    let mut stream = request(&url).open(0);
    let mut first = [0; 3];
    time::timeout(Duration::from_secs(3), stream.read_exact(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&first, b"abc");
    release.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn an_origin_ignoring_ranges_still_plays_sequentially() {
    let body = Arc::new(include_bytes!("../../../tests/fixtures/tone.webm").to_vec());
    let origin = origin_ignoring_ranges(body).await;
    let probe = pipeline(&origin.url)
        .probe(&request(&origin.url).track, 250)
        .await
        .unwrap();
    assert!(probe.frames >= 10_000);
    assert!(probe.reached_end);
}

#[tokio::test]
async fn malformed_audio_is_rejected_during_preparation() {
    let origin = origin(
        Arc::new(b"not an audio container".to_vec()),
        vec![Reply::Full; 2],
    )
    .await;
    let error = pipeline(&origin.url)
        .prepare(&request(&origin.url).track)
        .await
        .err()
        .expect("malformed audio was accepted");
    assert!(format!("{error:#}").contains("failed to open audio stream"));
}

#[tokio::test]
async fn discarding_prepared_audio_cancels_read_ahead() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/media", listener.local_addr().unwrap());
    let (started, pending) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut byte = [0; 1];
        let mut started = Some(started);
        for index in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
            }
            if index == 1 {
                started.take().unwrap().send(()).unwrap();
                return socket.read(&mut byte).await.unwrap();
            }
            let tone = include_bytes!("../../../tests/fixtures/tone.webm");
            let mut body = vec![0; 128 * 1024];
            body[..tone.len()].copy_from_slice(tone);
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/262144\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() - 1,
                body.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
        }
        unreachable!()
    });
    let input = pipeline(&url).prepare(&request(&url).track).await.unwrap();
    time::timeout(Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap();
    drop(input);
    assert_eq!(
        time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn cancelling_preparation_closes_its_pending_network_read() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/media", listener.local_addr().unwrap());
    let (requested, request_seen) = tokio::sync::oneshot::channel();
    let origin = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0; 1];
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        requested.send(()).unwrap();
        // Withhold the response. Cancellation must close this connection
        // instead of leaving the blocking parser waiting for a chunk timeout.
        socket.read(&mut byte).await.unwrap()
    });
    let prepare = tokio::spawn(async move { pipeline(&url).prepare(&request(&url).track).await });
    time::timeout(Duration::from_secs(2), request_seen)
        .await
        .unwrap()
        .unwrap();
    prepare.abort();
    assert!(
        prepare
            .await
            .err()
            .expect("preparation was not cancelled")
            .is_cancelled()
    );
    let read = time::timeout(Duration::from_secs(2), origin)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, 0);
}

/// The point of chunking at all: a resource larger than one request comes
/// back exactly, in order, with no gap and no repeat.
#[tokio::test]
async fn reassembles_a_resource_from_bounded_ranges() {
    let span = usize::try_from(CHUNK_SPAN).unwrap();
    let body = media(2 * span + 4096);
    let origin = origin(Arc::clone(&body), vec![Reply::Full; 4]).await;

    assert_eq!(play(&request(&origin.url)).await, *body);
    assert_eq!(
        *origin.ranges.lock().unwrap(),
        [
            (0, CHUNK_SPAN - 1),
            (CHUNK_SPAN, 2 * CHUNK_SPAN - 1),
            // Clamped: the last request must not reach past the resource.
            (2 * CHUNK_SPAN, 2 * CHUNK_SPAN + 4095),
        ]
    );
}

/// A response carrying fewer bytes than were asked for is resumed from
/// where it actually stopped. Trusting the span that was requested instead
/// leaves a hole in the container, which reaches a listener as a track that
/// stops partway through.
#[tokio::test]
async fn resumes_from_the_bytes_that_arrived() {
    let span = usize::try_from(CHUNK_SPAN).unwrap();
    let body = media(span + 4096);
    let origin = origin(
        Arc::clone(&body),
        vec![Reply::Short(1024), Reply::Full, Reply::Full],
    )
    .await;

    assert_eq!(play(&request(&origin.url)).await, *body);
    let ranges = origin.ranges.lock().unwrap().clone();
    assert_eq!(ranges[0], (0, CHUNK_SPAN - 1));
    assert_eq!(
        ranges[1].0, 1024,
        "the next request must pick up where the last response stopped"
    );
}

#[tokio::test]
async fn a_whole_response_must_match_the_original_range_total() {
    let body = media(4096);
    for declare_length in [true, false] {
        for size in [512, 2048, body.len()] {
            let server = origin(
                Arc::clone(&body),
                vec![
                    Reply::Short(1024),
                    Reply::Whole {
                        size,
                        declare_length,
                    },
                ],
            )
            .await;
            let mut played = Vec::new();
            let result = request(&server.url).open(0).read_to_end(&mut played).await;
            if size == body.len() {
                result.unwrap();
                assert_eq!(played, *body);
            } else {
                assert_eq!(result.unwrap_err().kind(), IoErrorKind::UnexpectedEof);
                assert!(played.len() >= 1024 && body.starts_with(&played));
            }
            assert_eq!(server.ranges.lock().unwrap().last(), Some(&(1024, 4095)));
        }
    }
}

#[tokio::test]
async fn premature_range_refusal_interrupts_the_stream() {
    let body = media(4096);
    let origin = origin(
        Arc::clone(&body),
        vec![Reply::Short(1024), Reply::Refuse(416)],
    )
    .await;
    let mut played = Vec::new();
    let error = request(&origin.url)
        .open(0)
        .read_to_end(&mut played)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), IoErrorKind::UnexpectedEof);
    assert_eq!(played, body[..1024]);
    assert_eq!(origin.ranges.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_range_refusal_without_a_length_can_end_a_nonzero_offset() {
    let origin = origin(media(4096), vec![Reply::Refuse(416), Reply::Refuse(416)]).await;
    let request = request(&origin.url);
    let mut byte = [0];
    assert_eq!(
        request.open(0).read(&mut byte).await.unwrap_err().kind(),
        IoErrorKind::UnexpectedEof
    );
    assert_eq!(request.open(1024).read(&mut byte).await.unwrap(), 0);
}

/// A refusal spends the URL in hand before it spends a resolution.
/// `YouTube` refuses while it is rate-limiting this host, and asking the
/// source for another URL is one more request against that same limit.
#[tokio::test]
async fn a_refused_chunk_is_never_asked_for_twice() {
    let body = media(4096);
    // The origin would serve it on a second ask, and is never given one.
    let origin = origin(Arc::clone(&body), vec![Reply::Refuse(403), Reply::Full]).await;

    let mut played = Vec::new();
    let refused = request(&origin.url)
        .open(0)
        .read_to_end(&mut played)
        .await
        .expect_err("a refused chunk must reach the reader as an error");
    assert_eq!(refused.kind(), IoErrorKind::PermissionDenied);

    // A status is the origin's answer. Repeating the identical request only
    // spends time arriving at it again — against the ceiling YouTube
    // enforced for a day, three attempts and three fresh URLs came to
    // twelve requests and forty-five seconds of silence per track, and made
    // a wall look like rate limiting.
    let ranges = origin.ranges.lock().unwrap().clone();
    assert_eq!(ranges.len(), 1, "the refused range was asked for again");
}

/// A chunk that never arrived said nothing, so trying again is the remedy.
#[tokio::test]
async fn a_chunk_that_never_arrived_is_asked_for_again() {
    let body = media(4096);
    let origin = origin(Arc::clone(&body), vec![Reply::Drop, Reply::Full]).await;

    assert_eq!(play(&request(&origin.url)).await, *body);
    let ranges = origin.ranges.lock().unwrap().clone();
    assert_eq!(ranges.len(), 2, "a dropped connection ended the track");
    assert_eq!(ranges[0], ranges[1]);
}

/// A range reaching past the end of a track is a range an origin may refuse
/// outright rather than clamp, which would end the track one chunk early.
#[test]
fn clamps_the_last_range_to_the_resource_length() {
    assert_eq!(range_end(0, None), CHUNK_SPAN - 1);
    assert_eq!(range_end(0, Some(4_164_515)), CHUNK_SPAN - 1);
    assert_eq!(range_end(4_000_000, Some(4_164_515)), 4_164_514);
    assert_eq!(range_end(0, Some(0)), 0);
}

#[test]
fn converts_valid_resolver_headers() {
    let headers = BTreeMap::from([
        ("User-Agent".to_owned(), "test-agent".to_owned()),
        ("Referer".to_owned(), "https://www.youtube.com/".to_owned()),
    ]);
    let converted = convert_headers(&headers).unwrap();
    assert_eq!(converted["user-agent"], "test-agent");
}

/// The total length decides when chunking stops, so a misread header would
/// either truncate a track or loop asking for bytes past its end.
#[test]
fn reads_the_total_length_from_a_content_range_header() {
    let total = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, HeaderValue::from_str(value).unwrap());
        content_range_total(&headers)
    };

    assert_eq!(total("bytes 0-1048575/4092844"), Some(4_092_844));
    assert_eq!(total("bytes 1048576-2097151/4092844"), Some(4_092_844));
    // An origin that will not state the total leaves chunking to stop on a
    // short response instead of on a byte count.
    assert_eq!(total("bytes 0-1023/*"), None);
    assert_eq!(total("nonsense"), None);
}

#[test]
fn rejects_header_injection() {
    let headers = BTreeMap::from([("X-Test".to_owned(), "ok\r\nevil: true".to_owned())]);
    assert!(convert_headers(&headers).is_err());
}

#[tokio::test]
async fn an_expired_url_resumes_decoding_at_the_first_missing_byte() {
    let body = Arc::new(include_bytes!("../../../tests/fixtures/tone.webm").to_vec());
    let last = body.len() as u64 - 1;
    let control = origin(Arc::clone(&body), vec![Reply::Full]).await;
    let track = request(&control.url).track;
    let expected = pipeline(&control.url).probe(&track, 250).await.unwrap();
    assert!(expected.reached_end && expected.frames >= 10_000);

    // Expire in the middle of the WebM payload. Only the new origin can
    // serve the tail. Let Songbird decide when and where to resume.
    let expired = origin(
        Arc::clone(&body),
        vec![Reply::Short(2400), Reply::Refuse(403)],
    )
    .await;
    let renewed = origin(body, vec![Reply::Full]).await;
    let resolver = Arc::new(TestResolver {
        refreshed: Some(Url::parse(&renewed.url).unwrap()),
        ..TestResolver::new(&expired.url)
    });
    let audio = AudioPipeline::new(resolver.clone(), 0.5).unwrap();
    assert_eq!(audio.probe(&track, 250).await.unwrap(), expected);
    assert_eq!(resolver.lookups.load(Ordering::Relaxed), 2);
    assert_eq!(
        *expired.ranges.lock().unwrap(),
        [(0, CHUNK_SPAN - 1), (2400, last)]
    );
    assert_eq!(*renewed.ranges.lock().unwrap(), [(2400, last)]);
    assert!(
        expired
            .headers
            .lock()
            .unwrap()
            .iter()
            .all(|head| head.contains("\r\nx-media: original\r\n"))
    );
    let headers = renewed.headers.lock().unwrap();
    assert!(headers[0].contains("\r\nx-media: renewed\r\n"));
    assert!(!headers[0].contains("x-media: original"));
}

#[tokio::test]
async fn a_permanent_read_failure_after_decoding_is_not_a_clean_end() {
    let fixture = include_bytes!("../../../tests/fixtures/tone.webm");
    let server = origin(
        Arc::new(fixture.to_vec()),
        vec![
            Reply::Short(2400),
            Reply::Refuse(403),
            Reply::Refuse(403),
            Reply::Refuse(403),
            Reply::Refuse(403),
        ],
    )
    .await;
    let result = pipeline(&server.url)
        .probe(&request(&server.url).track, 250)
        .await;
    assert!(result.unwrap_err().to_string().contains("interrupted"));
}
