//! Token and throughput statistics.
//!
//! A successful upstream response is measured while it streams past: time to
//! first byte, output tokens, and how fast they came out. The bytes themselves
//! are never held back — the tally rides along as they are forwarded, so all
//! this can cost a request is a few microseconds of CPU.
//!
//! Tokens are taken from the provider's own `usage` whenever the response
//! carries it. When it does not, they are counted from the event stream, one
//! content delta per token; [`Snapshot::tokens_reported`] says which of the two
//! happened.

mod aggregate;
mod payload;
mod stream;

pub use aggregate::{Metrics, Snapshot};
pub use stream::{Measured, RequestInfo};
