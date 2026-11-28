//! The connection to the upstream origin.
//!
//! Owns the HTTP client (handshake budget, connection pool) and keeps a
//! connection ready at all times, because a cold DNS + TCP + TLS handshake
//! costs 50-300ms and would otherwise sit on the critical path of a request.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tracing::{debug, warn};

use crate::proxy::upstream::{
    UpstreamError, UpstreamFuture, UpstreamPort, UpstreamRequest, UpstreamResponse,
};

/// There is no overall request timeout: completions and their SSE streams run
/// long. Only the handshake is bounded.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Idle sockets are dropped after 90 seconds by default. Holding them longer
/// means a pause between turns does not cost another handshake.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// A warm-up request is background noise and must never pile up.
const WARMUP_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Upstream {
    client: reqwest::Client,
    /// Origin without a trailing slash, e.g. `https://opencode.ai/zen/go`.
    origin: String,
    /// When the connection last carried a request, or `None` before the first
    /// one. The keep-warm task reads this so it stays out of the way while real
    /// traffic is keeping the connection warm.
    last_request: Mutex<Option<Instant>>,
}

impl Upstream {
    pub fn new(origin: String) -> reqwest::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .build()?;

        Ok(Self {
            client,
            origin,
            last_request: Mutex::new(None),
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    async fn send_request(&self, request: UpstreamRequest) -> reqwest::Result<reqwest::Response> {
        self.mark_used(Instant::now());

        self.client
            .request(request.method, self.url(&request.path_and_query))
            .headers(request.headers)
            .body(request.body)
            .send()
            .await
    }

    /// Establishes (or refreshes) the pooled connection, so no client request
    /// has to pay for DNS + TCP + TLS.
    ///
    /// The pool is keyed by scheme, host and port, so any request to the origin
    /// warms the connection the API calls will use. This one hits the origin
    /// root: cheap, unauthenticated and free of side effects.
    pub async fn warm_up(&self) {
        let started = Instant::now();

        let response = match self
            .client
            .get(self.url("/"))
            .timeout(WARMUP_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                warn!(origin = %self.origin, error = %err, "warm-up request failed");
                return;
            }
        };

        // The connection only returns to the pool once the body is drained, and
        // a 404 or 401 is still a perfectly good warm connection.
        let status = response.status();
        match response.bytes().await {
            Ok(_) => debug!(
                origin = %self.origin,
                status = status.as_u16(),
                latency_ms = started.elapsed().as_millis() as u64,
                "upstream connection warm",
            ),
            Err(err) => {
                warn!(origin = %self.origin, error = %err, "could not drain the warm-up response");
            }
        }
    }

    /// Warms the connection at start-up, then refreshes it only while it has
    /// been idle for `interval`.
    ///
    /// Real requests keep the connection warm on their own, so pinging on top
    /// of them would only add traffic. The ping itself does not count as use,
    /// otherwise it would suppress the next one.
    pub fn spawn_warmer(self: &Arc<Self>, interval: Duration) {
        let upstream = Arc::clone(self);

        tokio::spawn(async move {
            // Nothing has used the connection yet, so it needs the handshake.
            upstream.warm_up().await;

            loop {
                tokio::time::sleep(interval).await;

                if upstream.is_idle_at(Instant::now(), interval) {
                    upstream.warm_up().await;
                }
            }
        });
    }

    /// Records that a request just went out over the connection.
    fn mark_used(&self, at: Instant) {
        *self.lock() = Some(at);
    }

    /// Whether no request has used the connection in the `interval` leading up
    /// to `now`. A connection that has never carried a request counts as idle.
    fn is_idle_at(&self, now: Instant, interval: Duration) -> bool {
        match *self.lock() {
            Some(last) => now.saturating_duration_since(last) >= interval,
            None => true,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Instant>> {
        self.last_request
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn url(&self, path_and_query: &str) -> String {
        format!("{}{path_and_query}", self.origin)
    }
}

impl UpstreamPort for Upstream {
    fn send(&self, request: UpstreamRequest) -> UpstreamFuture<'_> {
        Box::pin(async move {
            let response = self
                .send_request(request)
                .await
                .map_err(UpstreamError::new)?;
            let status = response.status();
            let headers = response.headers().clone();
            let body = response
                .bytes_stream()
                .map(|chunk| chunk.map_err(UpstreamError::new));

            Ok(UpstreamResponse {
                status,
                headers,
                body: Box::pin(body),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upstream() -> Upstream {
        Upstream::new("https://opencode.ai/zen/go".to_owned()).unwrap()
    }

    #[test]
    fn joins_the_origin_and_the_request_target() {
        let upstream = upstream();

        assert_eq!(
            upstream.url("/v1/chat/completions?stream=true"),
            "https://opencode.ai/zen/go/v1/chat/completions?stream=true",
        );
        assert_eq!(upstream.url("/"), "https://opencode.ai/zen/go/");
    }

    #[test]
    fn a_fresh_connection_is_idle() {
        let upstream = upstream();

        assert!(upstream.is_idle_at(Instant::now(), Duration::from_secs(45)));
    }

    #[test]
    fn a_recent_request_keeps_the_connection_busy() {
        let upstream = upstream();
        let interval = Duration::from_secs(45);
        let start = Instant::now();

        upstream.mark_used(start);

        assert!(!upstream.is_idle_at(start, interval));
        assert!(
            !upstream.is_idle_at(start + interval - Duration::from_millis(1), interval),
            "a request keeps the connection warm for the whole interval",
        );
    }

    #[test]
    fn the_connection_goes_idle_again_after_the_interval() {
        let upstream = upstream();
        let interval = Duration::from_secs(45);
        let start = Instant::now();

        upstream.mark_used(start);

        assert!(upstream.is_idle_at(start + interval, interval));
        assert!(upstream.is_idle_at(start + interval * 4, interval));
    }
}
