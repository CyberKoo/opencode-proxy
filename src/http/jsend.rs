//! The envelope this proxy wraps the JSON it generates itself in.
//!
//! Follows [JSend](https://github.com/omniti-labs/jsend): a `status` of
//! `success` or `error`, the payload under `data`, and `code` plus `message`
//! when something went wrong.
//!
//! Only responses the proxy answers *by itself* are wrapped this way. Anything
//! the upstream produced is forwarded byte for byte, envelope or not.

use axum::body::Body;
use http::header::{CONTENT_TYPE, HeaderValue};
use http::{Response, StatusCode};
use serde_json::{Value, json};

/// A successful JSON response: `{"status":"success","data":…}`.
pub fn ok(data: Value) -> Response<Body> {
    build(StatusCode::OK, json!({ "status": "success", "data": data }))
}

/// An error the proxy produced on its own behalf:
/// `{"status":"error","code":…,"message":…}`.
pub fn failed(status: StatusCode, message: impl Into<String>) -> Response<Body> {
    build(
        status,
        json!({
            "status": "error",
            "code": status.as_u16(),
            "message": message.into(),
        }),
    )
}

fn build(status: StatusCode, envelope: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(envelope.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body_of(response: Response<Body>) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn success_carries_the_payload_under_data() {
        let response = ok(json!({ "tps": 1.5 }));

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "application/json",
        );
        assert_eq!(
            body_of(response).await,
            json!({ "status": "success", "data": { "tps": 1.5 } }),
        );
    }

    #[tokio::test]
    async fn errors_carry_the_http_code_and_a_message() {
        let response = failed(StatusCode::BAD_GATEWAY, "upstream request failed");

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            body_of(response).await,
            json!({
                "status": "error",
                "code": 502,
                "message": "upstream request failed",
            }),
        );
    }
}
