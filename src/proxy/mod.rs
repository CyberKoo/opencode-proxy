//! Forwarding one request upstream and the reply back.
//!
//! - [`headers`]: which headers have to be rewritten on the way through
//! - [`session`]: which session id a request carries
//! - [`metrics`]: request throughput counters
//! - [`upstream`]: the port through which the use case reaches an upstream

pub mod headers;
pub mod metrics;
pub mod session;
pub mod upstream;

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use http::header::HeaderValue;
use http::{HeaderName, Method, Request, Response};

use crate::proxy::metrics::{Metrics, RequestInfo};
use crate::proxy::upstream::{ByteStream, UpstreamError, UpstreamPort, UpstreamRequest};

pub struct Proxy {
    upstream: Arc<dyn UpstreamPort>,
    metrics: Arc<Metrics>,
    /// Header injected into forwarded requests.
    session_header: HeaderName,
    /// Header read from incoming requests to identify a conversation.
    conversation_header: HeaderName,
}

/// An upstream failure together with the request context needed for logging.
#[derive(Debug)]
pub struct ProxyError {
    pub method: Method,
    pub path: String,
    pub session: String,
    pub source: UpstreamError,
}

impl fmt::Display for ProxyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "upstream request failed: {}", self.source)
    }
}

impl Error for ProxyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

impl Proxy {
    pub fn new(
        upstream: Arc<dyn UpstreamPort>,
        metrics: Arc<Metrics>,
        session_header: HeaderName,
        conversation_header: HeaderName,
    ) -> Self {
        Self {
            upstream,
            metrics,
            session_header,
            conversation_header,
        }
    }

    /// Forwards `request` upstream, adding the session header and changing
    /// nothing else about it.
    pub async fn forward(
        &self,
        request: Request<Bytes>,
    ) -> Result<Response<ByteStream>, ProxyError> {
        let started = Instant::now();
        let (parts, body) = request.into_parts();

        let mut headers = headers::forward_request(&parts.headers);
        let (session_id, inject) = session::resolve(
            &parts.headers,
            &self.session_header,
            &self.conversation_header,
            &body,
        );
        if inject {
            headers.insert(
                self.session_header.clone(),
                HeaderValue::from_str(&session_id).expect("session ids are ASCII"),
            );
        }

        let path_and_query = parts
            .uri
            .path_and_query()
            .map_or("/", |value| value.as_str())
            .to_owned();
        let upstream = self
            .upstream
            .send(UpstreamRequest {
                method: parts.method.clone(),
                path_and_query,
                headers,
                body,
            })
            .await
            .map_err(|source| ProxyError {
                method: parts.method.clone(),
                path: parts.uri.path().to_owned(),
                session: session_id.clone(),
                source,
            })?;

        let status = upstream.status;
        let upstream_headers = upstream.headers;
        // Only successful upstream responses are completions for metrics.
        let body: ByteStream = if status.is_success() {
            let info = RequestInfo {
                method: parts.method,
                path: parts.uri.path().to_owned(),
                session: session_id,
            };
            // Counting happens while the body streams; the line for the finished
            // response is logged by the recorder.
            Box::pin(self.metrics.watch(
                upstream.body,
                started,
                info,
                status.as_u16(),
                &upstream_headers,
            ))
        } else {
            upstream.body
        };

        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers::forward_response(&upstream_headers);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::proxy::upstream::UpstreamFuture;

    struct FailingUpstream;

    impl UpstreamPort for FailingUpstream {
        fn send(&self, _: UpstreamRequest) -> UpstreamFuture<'_> {
            Box::pin(async { Err(UpstreamError::new(io::Error::other("offline"))) })
        }
    }

    #[tokio::test]
    async fn upstream_errors_keep_their_request_context() {
        let proxy = Proxy::new(
            Arc::new(FailingUpstream),
            Metrics::new(),
            HeaderName::from_static("x-opencode-session"),
            HeaderName::from_static("x-conversation-id"),
        );
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions?stream=true")
            .body(Bytes::from_static(
                br#"{"messages":[{"role":"user","content":"hi"}]}"#,
            ))
            .unwrap();

        let result = proxy.forward(request).await;

        let Err(err) = result else {
            panic!("a failed upstream must not produce a response");
        };
        assert_eq!(err.method, Method::POST);
        assert_eq!(err.path, "/v1/chat/completions");
        assert!(err.session.starts_with("ses_"));
        assert_eq!(err.source.to_string(), "offline");
        assert_eq!(err.to_string(), "upstream request failed: offline");
    }
}
