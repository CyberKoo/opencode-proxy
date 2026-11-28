//! A small local proxy that forwards OpenAI-compatible requests to
//! `opencode.ai/zen` and pins every conversation to an upstream session.
//!
//! Only the `/opencode/go` mount point is forwarded: the prefix is stripped and
//! the rest of the request passes through untouched — same method, same path,
//! same query, same headers, same bytes — with a single addition: an
//! `x-opencode-session` header. Every other path is answered here, never
//! forwarded.
//!
//! # Layout
//!
//! ```text
//! app             shared composition root
//! cli             command line configuration
//! http/           inbound and outbound HTTP adapters
//!   server        Axum routes, body adaptation, error presentation and shutdown
//!   upstream      Reqwest implementation of the upstream port
//!   jsend         envelope for the JSON this proxy generates itself
//!   stats         JSON representation of metrics snapshots
//! proxy/          the forwarding use case and its policies
//!   upstream      upstream port and client-independent request/response types
//!   headers       which headers have to be rewritten (no I/O)
//!   session       which session id a request carries (no I/O)
//!   metrics       aggregation, payload parsing and stream measurement
//! ```
//!
//! `Proxy::forward` is bounded by `Request<Bytes>` and a client-independent
//! byte stream. Both HTTP adapters depend on `proxy`; the core does not depend
//! back on them. `app` owns composition and is shared by the binary and tests.

pub mod app;
pub mod cli;
pub mod http;
pub mod proxy;
