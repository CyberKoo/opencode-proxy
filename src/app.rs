//! Shared composition of the proxy and its HTTP adapters.

use std::sync::Arc;

use axum::Router;

use crate::cli::Cli;
use crate::http::server;
use crate::http::upstream::Upstream;
use crate::proxy::Proxy;
use crate::proxy::metrics::Metrics;

/// The fully wired application.
pub struct App {
    pub proxy: Arc<Proxy>,
    pub upstream: Arc<Upstream>,
    pub metrics: Arc<Metrics>,
}

impl App {
    pub fn build(cli: &Cli) -> reqwest::Result<Self> {
        let upstream = Arc::new(Upstream::new(cli.upstream.clone())?);
        let metrics = Metrics::new();
        let proxy = Arc::new(Proxy::new(
            upstream.clone(),
            Arc::clone(&metrics),
            cli.session_header.clone(),
            cli.conversation_header.clone(),
        ));

        Ok(Self {
            proxy,
            upstream,
            metrics,
        })
    }

    pub fn router(&self) -> Router {
        server::router(Arc::clone(&self.proxy), Arc::clone(&self.metrics))
    }
}
