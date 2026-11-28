//! HTTP on both sides of the proxy.
//!
//! - [`server`]: the local surface clients talk to
//! - [`upstream`]: the connection requests are forwarded through
//! - [`jsend`]: the envelope for JSON this proxy generates itself
//! - [`stats`]: the JSON representation of the statistics endpoint

pub mod jsend;
pub mod server;
pub mod stats;
pub mod upstream;
