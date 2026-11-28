use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tracing::info;

use super::stream::{RequestInfo, ResponseStats};

/// Rates are computed over this much recent history.
const WINDOW: Duration = Duration::from_secs(60);

/// Shortest span used as a rate denominator, so one early response does not
/// report an absurd number.
const MIN_SPAN: Duration = Duration::from_secs(1);

/// Aggregate counters plus the recent history the rates are computed from.
pub struct Metrics {
    started: Instant,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    requests: u64,
    tokens: u64,
    /// Responses whose tokens had to be counted instead of read from `usage`.
    counted: u64,
    window: VecDeque<Sample>,
}

/// One response, kept for as long as it stays inside the window.
struct Sample {
    at: Instant,
    tokens: u64,
    ttft: Option<Duration>,
    /// Time from the first token to the last, i.e. the generating itself.
    generation: Duration,
}

/// A point-in-time view of the counters.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub uptime: Duration,
    /// Span the windowed rate covers.
    pub span: Duration,
    /// Successful upstream responses measured so far.
    pub requests_total: u64,
    pub tokens_total: u64,
    /// False once any response had its tokens counted rather than reported by
    /// the provider.
    pub tokens_reported: bool,
    pub requests_in_window: u64,
    pub tokens_in_window: u64,
    /// Output tokens per second over the window.
    pub tps: f64,
    /// Output tokens per second since start.
    pub tps_overall: f64,
    pub avg_ttft: Option<Duration>,
    /// Output tokens per second while the model was generating, averaged over
    /// the window: idle time and prefill excluded.
    pub avg_tokens_per_sec: Option<f64>,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            inner: Mutex::new(Inner::default()),
        })
    }

    /// Snapshot of everything measured so far.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_at(Instant::now())
    }

    pub(super) fn record(&self, at: Instant, info: &RequestInfo, stats: &ResponseStats) {
        {
            let mut inner = self.lock();
            inner.requests += 1;
            inner.tokens += stats.tokens;
            inner.counted += u64::from(!stats.tokens_reported);
            inner.window.push_back(Sample {
                at,
                tokens: stats.tokens,
                ttft: stats.ttft,
                generation: stats.generation,
            });
            inner.prune(at);
        }

        info!(
            target: "opencode_proxy::proxy::metrics",
            method = %info.method,
            path = %info.path,
            session = %info.session,
            status = stats.status,
            ttft_ms = stats.ttft.map(|ttft| ttft.as_millis() as u64),
            duration_ms = stats.duration.as_millis() as u64,
            tokens = stats.tokens,
            tokens_reported = stats.tokens_reported,
            tokens_per_sec = stats.tokens_per_sec.map(round),
            "response complete",
        );
    }

    fn snapshot_at(&self, now: Instant) -> Snapshot {
        let mut inner = self.lock();
        inner.prune(now);

        let span = inner
            .window
            .front()
            .map_or(MIN_SPAN, |oldest| now.saturating_duration_since(oldest.at))
            .clamp(MIN_SPAN, WINDOW);

        let tokens_in_window: u64 = inner.window.iter().map(|sample| sample.tokens).sum();
        let generating: Duration = inner.window.iter().map(|sample| sample.generation).sum();
        let ttfts: Vec<Duration> = inner
            .window
            .iter()
            .filter_map(|sample| sample.ttft)
            .collect();
        let uptime = now.saturating_duration_since(self.started);

        Snapshot {
            uptime,
            span,
            requests_total: inner.requests,
            tokens_total: inner.tokens,
            tokens_reported: inner.counted == 0,
            requests_in_window: inner.window.len() as u64,
            tokens_in_window,
            tps: tokens_in_window as f64 / span.as_secs_f64(),
            tps_overall: inner.tokens as f64 / uptime.as_secs_f64().max(f64::EPSILON),
            avg_ttft: mean_duration(&ttfts),
            avg_tokens_per_sec: (!generating.is_zero())
                .then(|| tokens_in_window as f64 / generating.as_secs_f64()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic in a critical section must not take every later response down
        // with it; the sections are only ever a push and a pop.
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl Inner {
    /// Drops what has aged out of the window.
    fn prune(&mut self, now: Instant) {
        while let Some(oldest) = self.window.front() {
            if now.saturating_duration_since(oldest.at) > WINDOW {
                self.window.pop_front();
            } else {
                break;
            }
        }
    }
}

fn mean_duration(values: &[Duration]) -> Option<Duration> {
    (!values.is_empty()).then(|| values.iter().sum::<Duration>() / values.len() as u32)
}

/// Two decimals are plenty for a rate and keep the log readable.
fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use http::Method;

    use super::*;

    fn info() -> RequestInfo {
        RequestInfo {
            method: Method::POST,
            path: "/v1/chat/completions".to_owned(),
            session: "ses_test".to_owned(),
        }
    }

    #[test]
    fn windowed_rates_count_tokens_per_second() {
        let metrics = Metrics::new();
        let start = Instant::now();

        for (offset, tokens) in [(0, 100), (10, 100)] {
            metrics.record(
                start + Duration::from_secs(offset),
                &info(),
                &ResponseStats {
                    tokens,
                    tokens_reported: true,
                    generation: Duration::from_secs(5),
                    ..ResponseStats::default()
                },
            );
        }

        let snapshot = metrics.snapshot_at(start + Duration::from_secs(10));

        assert_eq!(snapshot.tokens_total, 200);
        assert!(snapshot.tokens_reported);
        assert_eq!(snapshot.span, Duration::from_secs(10));
        assert_eq!(snapshot.tps, 20.0);
        assert_eq!(snapshot.avg_tokens_per_sec, Some(20.0));
    }

    #[test]
    fn samples_leave_the_window_but_not_the_totals() {
        let metrics = Metrics::new();
        let start = Instant::now();
        metrics.record(
            start,
            &info(),
            &ResponseStats {
                tokens: 500,
                tokens_reported: true,
                ..ResponseStats::default()
            },
        );

        let snapshot = metrics.snapshot_at(start + Duration::from_secs(61));

        assert_eq!(snapshot.tokens_total, 500);
        assert_eq!(snapshot.tokens_in_window, 0);
        assert_eq!(snapshot.tps, 0.0);
    }

    #[test]
    fn counted_tokens_are_flagged_as_not_reported() {
        let metrics = Metrics::new();
        let start = Instant::now();
        metrics.record(
            start,
            &info(),
            &ResponseStats {
                tokens: 5,
                tokens_reported: false,
                ..ResponseStats::default()
            },
        );

        assert!(!metrics.snapshot_at(start).tokens_reported);
    }
}
