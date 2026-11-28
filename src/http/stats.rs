//! JSON representation of the proxy's statistics endpoint.

use serde_json::{Value, json};

use crate::proxy::metrics::Snapshot;

/// The shape served by `GET /stats`.
pub fn to_json(snapshot: &Snapshot) -> Value {
    json!({
        "uptime_secs": round(snapshot.uptime.as_secs_f64()),
        "requests_total": snapshot.requests_total,
        "tokens_total": snapshot.tokens_total,
        "tokens_reported": snapshot.tokens_reported,
        "tps": round(snapshot.tps),
        "tps_overall": round(snapshot.tps_overall),
        "window": {
            "secs": round(snapshot.span.as_secs_f64()),
            "requests": snapshot.requests_in_window,
            "tokens": snapshot.tokens_in_window,
        },
        "averages": {
            "ttft_ms": snapshot.avg_ttft.map(|ttft| round(ttft.as_secs_f64() * 1000.0)),
            "tokens_per_sec": snapshot.avg_tokens_per_sec.map(round),
        },
    })
}

/// Two decimals are plenty for a rate and keep the JSON readable.
fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn json_carries_the_token_rates() {
        let snapshot = Snapshot {
            uptime: Duration::from_secs(300),
            span: Duration::from_secs(60),
            requests_total: 1,
            tokens_total: 600,
            tokens_reported: true,
            requests_in_window: 1,
            tokens_in_window: 600,
            tps: 10.0,
            tps_overall: 2.345,
            avg_ttft: Some(Duration::from_millis(250)),
            avg_tokens_per_sec: Some(20.0),
        };

        let json = to_json(&snapshot);

        assert_eq!(json["requests_total"], 1);
        assert_eq!(json["tokens_total"], 600);
        assert_eq!(json["tps"], 10.0);
        assert_eq!(json["tps_overall"], 2.35);
        assert_eq!(json["window"]["tokens"], 600);
        assert_eq!(json["averages"]["ttft_ms"], 250.0);
        assert_eq!(json["averages"]["tokens_per_sec"], 20.0);
    }
}
