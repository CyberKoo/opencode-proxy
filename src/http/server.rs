//! The local HTTP server: routes, socket options, graceful shutdown.

use std::io;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::routing::get;
use axum::serve::ListenerExt;
use http::{Request, Response, StatusCode};
use tokio::net::TcpListener;
use tracing::{debug, info, warn};

use crate::http::{jsend, stats};
use crate::proxy::Proxy;
use crate::proxy::metrics::Metrics;

/// The one local path that is forwarded. Requests under it lose the prefix and
/// travel upstream verbatim, so `/opencode/go/v1/chat/completions` reaches the
/// upstream origin as `/v1/chat/completions`.
///
/// Nothing else is forwarded: a path outside this mount point is answered here.
const MOUNT: &str = "/opencode/go";

/// Request bodies are buffered so the session id can be derived from the
/// conversation before anything is forwarded. 64 MiB is far beyond a chat
/// completion payload, even with inline images.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Shared by every route.
#[derive(Clone)]
struct AppState {
    proxy: Arc<Proxy>,
    metrics: Arc<Metrics>,
}

/// The proxy's own endpoints, plus the mount point everything is forwarded
/// through.
///
/// `nest` matches the mount point and strips it from the request target, so the
/// handler inside sees exactly the path and query that go upstream.
pub fn router(proxy: Arc<Proxy>, metrics: Arc<Metrics>) -> Router {
    let mounted = Router::new().fallback(forward);

    Router::new()
        .route("/healthz", get(health))
        .route("/stats", get(stats))
        .nest(MOUNT, mounted)
        .fallback(not_forwarded)
        .with_state(AppState { proxy, metrics })
}

async fn health() -> &'static str {
    "ok\n"
}

/// Request throughput, for polling and graphing.
async fn stats(State(state): State<AppState>) -> Response<Body> {
    jsend::ok(stats::to_json(&state.metrics.snapshot()))
}

/// Forwards one request under the mount point. The prefix has already been
/// removed from the request target by the router.
async fn forward(State(state): State<AppState>, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let body = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => {
            return jsend::failed(
                StatusCode::BAD_REQUEST,
                format!("could not read request body: {err}"),
            );
        }
    };

    match state.proxy.forward(Request::from_parts(parts, body)).await {
        Ok(response) => response.map(Body::from_stream),
        Err(err) => {
            warn!(
                target: "opencode_proxy::proxy",
                method = %err.method,
                path = %err.path,
                session = %err.session,
                error = %err.source,
                "upstream request failed",
            );
            jsend::failed(StatusCode::BAD_GATEWAY, err.to_string())
        }
    }
}

/// Anything outside the mount point. Not forwarded, and logged, because it
/// almost always means a client pointed at the wrong base URL.
async fn not_forwarded(request: Request<Body>) -> Response<Body> {
    warn!(
        method = %request.method(),
        path = %request.uri().path(),
        "not forwarded: outside {MOUNT}",
    );

    jsend::failed(
        StatusCode::NOT_FOUND,
        format!("not forwarded: only paths under {MOUNT} are proxied"),
    )
}

/// Binds `address` and serves until the process is asked to stop.
pub async fn serve(address: &str, router: Router) -> io::Result<()> {
    let listener = TcpListener::bind(address).await?;

    // Nagle would batch small SSE chunks together; the point is to hand each
    // one to the caller the moment it arrives.
    let listener = listener.tap_io(|stream| {
        if let Err(err) = stream.set_nodelay(true) {
            debug!("could not set TCP_NODELAY on an incoming connection: {err}");
        }
    });

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install the Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install the SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }

    info!("shutting down");
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures_core::Stream;
    use http::HeaderName;
    use serde_json::Value;

    use super::*;
    use crate::http::upstream::Upstream;

    struct Broken;

    impl Stream for Broken {
        type Item = Result<&'static str, io::Error>;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(Some(Err(io::Error::other("broken request body"))))
        }
    }

    #[tokio::test]
    async fn unreadable_bodies_come_back_as_jsend_errors() {
        let upstream = Arc::new(Upstream::new("http://127.0.0.1:1".to_owned()).unwrap());
        let metrics = Metrics::new();
        let proxy = Arc::new(Proxy::new(
            upstream,
            Arc::clone(&metrics),
            HeaderName::from_static("x-opencode-session"),
            HeaderName::from_static("x-conversation-id"),
        ));
        let request = Request::builder()
            .uri("/v1/chat/completions")
            .body(Body::from_stream(Broken))
            .unwrap();

        let response = forward(State(AppState { proxy, metrics }), request).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let envelope: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(envelope["status"], "error");
        assert_eq!(envelope["code"], 400);
        assert!(
            envelope["message"]
                .as_str()
                .unwrap()
                .contains("could not read request body")
        );
    }
}
