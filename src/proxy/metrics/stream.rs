use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_core::Stream;
use http::{HeaderMap, Method};

use super::aggregate::Metrics;
use super::payload::{Payload, is_event_stream};

/// Identifies the response being measured, for logs.
#[derive(Debug, Clone)]
pub struct RequestInfo {
    pub method: Method,
    pub path: String,
    pub session: String,
}

/// What one measured response produced.
#[derive(Debug, Clone, Default)]
pub(super) struct ResponseStats {
    pub(super) status: u16,
    pub(super) tokens: u64,
    pub(super) tokens_reported: bool,
    pub(super) ttft: Option<Duration>,
    pub(super) duration: Duration,
    /// Time from the first token to the last, i.e. the generating itself.
    pub(super) generation: Duration,
    pub(super) tokens_per_sec: Option<f64>,
}

impl Metrics {
    /// Wraps a response body so it is measured while it streams to the caller.
    ///
    /// The upstream headers say how the body has to be read for a token count.
    pub fn watch<S>(
        self: &Arc<Self>,
        stream: S,
        started: Instant,
        info: RequestInfo,
        status: u16,
        upstream_headers: &HeaderMap,
    ) -> Measured<S> {
        Measured {
            inner: Box::pin(stream),
            tally: Tally::new(is_event_stream(upstream_headers)),
            metrics: Arc::clone(self),
            info,
            started,
            status,
            reported: false,
        }
    }
}

/// Running totals for one response, fed chunk by chunk.
struct Tally {
    payload: Payload,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Tally {
    fn new(event_stream: bool) -> Self {
        Self {
            payload: Payload::new(event_stream),
            first: None,
            last: None,
        }
    }

    fn observe(&mut self, chunk: &[u8], now: Instant) {
        if self.first.is_none() {
            self.first = Some(now);
        }
        self.last = Some(now);
        self.payload.observe(chunk);
    }

    fn finish(self, started: Instant, status: u16) -> ResponseStats {
        let (tokens, tokens_reported) = self.payload.tokens();
        let generation = match (self.first, self.last) {
            (Some(first), Some(last)) => last.saturating_duration_since(first),
            _ => Duration::ZERO,
        };

        ResponseStats {
            status,
            tokens,
            tokens_reported,
            ttft: self
                .first
                .map(|first| first.saturating_duration_since(started)),
            duration: self.last.map_or(Duration::ZERO, |last| {
                last.saturating_duration_since(started)
            }),
            generation,
            tokens_per_sec: (tokens > 0 && !generation.is_zero())
                .then(|| tokens as f64 / generation.as_secs_f64()),
        }
    }
}

/// Passes a body through untouched while tallying it.
pub struct Measured<S> {
    inner: Pin<Box<S>>,
    tally: Tally,
    metrics: Arc<Metrics>,
    info: RequestInfo,
    started: Instant,
    status: u16,
    reported: bool,
}

impl<S> Measured<S> {
    /// Records the response exactly once, whether it finished or the caller
    /// hung up halfway through.
    fn report(&mut self) {
        if self.reported {
            return;
        }
        self.reported = true;

        let stats = std::mem::take(&mut self.tally).finish(self.started, self.status);
        self.metrics.record(Instant::now(), &self.info, &stats);
    }
}

impl<S> Drop for Measured<S> {
    fn drop(&mut self) {
        self.report();
    }
}

impl Default for Tally {
    fn default() -> Self {
        Self::new(false)
    }
}

impl<S, B, E> Stream for Measured<S>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    type Item = Result<B, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let polled = this.inner.as_mut().poll_next(cx);

        match &polled {
            Poll::Ready(Some(Ok(chunk))) => this.tally.observe(chunk.as_ref(), Instant::now()),
            Poll::Ready(None) => this.report(),
            Poll::Ready(Some(Err(_))) | Poll::Pending => {}
        }

        polled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE: &[u8] = b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n";
    const DELTA: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
    const USAGE: &[u8] = b"data: {\"choices\":[],\"usage\":{\"completion_tokens\":42}}\n\n";
    const DONE: &[u8] = b"data: [DONE]\n\n";
    const JSON_BODY: &[u8] =
        br#"{"id":"cmpl-1","usage":{"prompt_tokens":3,"completion_tokens":11}}"#;

    fn info() -> RequestInfo {
        RequestInfo {
            method: Method::POST,
            path: "/v1/chat/completions".to_owned(),
            session: "ses_test".to_owned(),
        }
    }

    /// Feeds chunks to a tally at the given offsets from `start`.
    fn tally(event_stream: bool, chunks: &[(Duration, &[u8])], start: Instant) -> ResponseStats {
        let mut tally = Tally::new(event_stream);
        for (offset, chunk) in chunks {
            tally.observe(chunk, start + *offset);
        }
        tally.finish(start, 200)
    }

    #[test]
    fn counts_one_token_per_content_delta() {
        let start = Instant::now();
        // First byte at 10ms, last at 110ms: 2 tokens over 100ms.
        let stats = tally(
            true,
            &[
                (Duration::from_millis(10), ROLE),
                (Duration::from_millis(30), DELTA),
                (Duration::from_millis(50), DELTA),
                (Duration::from_millis(110), DONE),
            ],
            start,
        );

        assert_eq!(stats.tokens, 2, "only content deltas count");
        assert!(!stats.tokens_reported);
        assert_eq!(stats.ttft, Some(Duration::from_millis(10)));
        assert_eq!(stats.duration, Duration::from_millis(110));
        assert_eq!(stats.tokens_per_sec, Some(20.0));
    }

    #[test]
    fn prefers_the_usage_the_provider_reports() {
        let start = Instant::now();
        // Generating spans exactly two seconds: 42 tokens over 2s.
        let stats = tally(
            true,
            &[
                (Duration::from_millis(10), DELTA),
                (Duration::from_millis(2010), USAGE),
            ],
            start,
        );

        assert_eq!(stats.tokens, 42);
        assert!(stats.tokens_reported);
        assert_eq!(stats.tokens_per_sec, Some(21.0));
    }

    #[test]
    fn reassembles_an_event_split_across_chunks() {
        let start = Instant::now();
        let stats = tally(
            true,
            &[
                (Duration::from_millis(1), b"data: {\"choices\":[{\"del"),
                (Duration::from_millis(2), b"ta\":{\"content\":\"hi\"}}]}"),
                (Duration::from_millis(3), b"\n\n"),
            ],
            start,
        );

        assert_eq!(stats.tokens, 1);
    }

    #[test]
    fn reads_usage_from_a_body_that_is_not_an_event_stream() {
        let start = Instant::now();
        let stats = tally(
            false,
            &[
                (Duration::from_millis(10), &JSON_BODY[..20]),
                (Duration::from_millis(20), &JSON_BODY[20..]),
            ],
            start,
        );

        assert_eq!(stats.tokens, 11);
        assert!(stats.tokens_reported);
    }

    struct OneChunk(Option<&'static [u8]>);

    impl Stream for OneChunk {
        type Item = Result<&'static [u8], std::convert::Infallible>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.take().map(Ok))
        }
    }

    #[test]
    fn completed_and_interrupted_streams_each_report_once() {
        for complete in [true, false] {
            let metrics = Metrics::new();
            let mut headers = HeaderMap::new();
            headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("text/event-stream"),
            );
            let mut measured =
                metrics.watch(OneChunk(Some(DELTA)), Instant::now(), info(), 200, &headers);
            let mut cx = Context::from_waker(std::task::Waker::noop());

            assert!(matches!(
                Pin::new(&mut measured).poll_next(&mut cx),
                Poll::Ready(Some(Ok(_)))
            ));
            if complete {
                assert!(matches!(
                    Pin::new(&mut measured).poll_next(&mut cx),
                    Poll::Ready(None)
                ));
            }
            drop(measured);

            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.requests_total, 1, "complete: {complete}");
            assert_eq!(snapshot.tokens_total, 1, "complete: {complete}");
        }
    }
}
