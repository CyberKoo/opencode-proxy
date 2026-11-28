//! Shared harness: a fake upstream plus a fully wired proxy.
//!
//! Not every test binary uses every helper, so dead code is expected here.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::serve::ListenerExt;
use clap::Parser;
use futures_util::StreamExt;
use opencode_proxy::app::App;
use opencode_proxy::cli::Cli;
use opencode_proxy::proxy::upstream::ByteStream;

pub const ENDPOINT: &str = "/v1/chat/completions";
pub const PAYLOAD: &str =
    r#"{"model":"glm-5.2","stream":true,"messages":[{"role":"user","content":"ping"}]}"#;

/// A streaming completion, with usage reported the way providers do it.
pub const SSE_BODY: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\" there\"}}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"completion_tokens\":7}}\n\n",
    "data: [DONE]\n\n",
);

/// A non-streaming completion, reporting usage the same way.
pub const JSON_BODY: &str = concat!(
    r#"{"id":"cmpl-1","usage":{"prompt_tokens":3,"completion_tokens":11},"#,
    r#""choices":[{"message":{"role":"assistant","content":"hi"}}]}"#,
);

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path_and_query: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

pub struct FakeUpstream {
    pub origin: String,
    /// Every request the fake upstream received, oldest first.
    seen: Arc<Mutex<Vec<Recorded>>>,
    /// How many TCP connections were accepted. Reuse shows up as a count that
    /// stays at 1.
    connections: Arc<AtomicUsize>,
}

impl FakeUpstream {
    pub fn last_session_id(&self) -> String {
        let mut seen = self.seen.lock().unwrap();
        let headers = &seen.pop().expect("upstream saw no request").headers;

        let value = headers
            .get("x-opencode-session")
            .expect("proxy must inject x-opencode-session")
            .to_str()
            .unwrap()
            .to_owned();

        let hex = value
            .strip_prefix("ses_")
            .expect("session id must use the ses_ prefix");
        assert_eq!(hex.len(), 32, "unexpected session id: {value}");
        assert!(
            hex.chars().all(|c| c.is_ascii_hexdigit()),
            "unexpected session id: {value}",
        );

        value
    }

    pub fn only_request(&self) -> Recorded {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected exactly one upstream request");
        seen[0].clone()
    }

    pub fn request_count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// How many keep-warm pings the upstream received.
    pub fn warm_up_count(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|recorded| recorded.method == "GET" && recorded.path_and_query == "/")
            .count()
    }
}

/// Fake upstream: records the request and echoes the payload back.
async fn echo(State(seen): State<Arc<Mutex<Vec<Recorded>>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();

    seen.lock().unwrap().push(Recorded {
        method: parts.method.to_string(),
        path_and_query: parts
            .uri
            .path_and_query()
            .map(|value| value.as_str().to_owned())
            .unwrap_or_default(),
        headers: parts.headers,
        body: body.clone(),
    });

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("x-upstream", "fake")
        .body(Body::from(body))
        .unwrap()
}

/// Fake upstream streaming a completion.
async fn stream() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from(SSE_BODY))
        .unwrap()
}

/// A body served piece by piece, so the response is really framed chunk by
/// chunk instead of arriving with a known length.
struct Chunks(VecDeque<&'static str>);

impl futures_core::Stream for Chunks {
    type Item = Result<&'static str, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.pop_front().map(Ok))
    }
}

/// Fake upstream streaming a completion with an explicitly declared
/// `Transfer-Encoding: chunked` — the case the proxy must not re-frame twice.
async fn chunked() -> Response {
    let chunks = Chunks(SSE_BODY.split_inclusive("\n\n").collect());

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("transfer-encoding", "chunked")
        .body(Body::from_stream(chunks))
        .unwrap()
}

/// Fake upstream answering with a whole completion at once.
async fn json() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(JSON_BODY))
        .unwrap()
}

/// Fake upstream returning an error status with a body that would be counted
/// if the proxy measured error responses.
async fn error(Path(status): Path<u16>) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header("content-type", "text/event-stream")
        .body(Body::from(SSE_BODY))
        .unwrap()
}

/// Starts the fake upstream on a random port.
pub async fn spawn_upstream() -> FakeUpstream {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let connections = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route("/v1/stream", post(stream))
        .route("/v1/chunked", post(chunked))
        .route("/v1/json", post(json))
        .route("/v1/error/{status}", post(error))
        .fallback(echo)
        .with_state(seen.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());

    let listener = {
        let connections = Arc::clone(&connections);
        listener.tap_io(move |_| {
            connections.fetch_add(1, Ordering::SeqCst);
        })
    };

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    FakeUpstream {
        origin,
        seen,
        connections,
    }
}

/// Everything under test, wired by the same composition root as `main`.
pub struct Harness {
    pub app: App,
}

impl Harness {
    pub fn new(fake: &FakeUpstream) -> Self {
        Self::at(&fake.origin)
    }

    /// Points the proxy at any origin, reachable or not.
    pub fn at(origin: &str) -> Self {
        let cli = Cli::parse_from(["opencode-proxy", "--upstream", origin]);
        let app = App::build(&cli).unwrap();

        Self { app }
    }

    pub fn router(&self) -> Router {
        self.app.router()
    }
}

/// Serves the local API and returns its address.
pub async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    address
}

pub fn chat_request(body: &str) -> Request<Bytes> {
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions?stream=true")
        .header("content-type", "application/json")
        .header("authorization", "Bearer test-key")
        .header("x-custom", "kept")
        .header("connection", "keep-alive, x-custom-hop")
        .header("x-custom-hop", "kept too")
        .body(Bytes::from(body.to_owned()))
        .unwrap()
}

/// Reads a core response to completion. An unread body keeps the connection out
/// of the pool, which would quietly invalidate the reuse test.
pub async fn drain(response: http::Response<ByteStream>) -> Bytes {
    let chunks = response.into_body().collect::<Vec<_>>().await;
    let mut body = Vec::new();
    for chunk in chunks {
        body.extend_from_slice(&chunk.unwrap());
    }
    Bytes::from(body)
}
