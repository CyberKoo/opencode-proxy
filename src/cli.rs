//! Command line configuration.
//!
//! Everything is a flag with a default, so the proxy works with no arguments
//! at all. Only logging uses an environment variable (`RUST_LOG`), by the usual
//! convention. clap validates the values as it parses them, so there is no
//! separate validation step.

use std::time::Duration;

use clap::Parser;
use http::HeaderName;

/// Address the proxy listens on.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";

/// Upstream origin. The path of a forwarded request is appended to it, so a
/// local `/opencode/go/v1/chat/completions` (mount point included) becomes
/// `https://opencode.ai/zen/go/v1/chat/completions`.
pub const DEFAULT_UPSTREAM: &str = "https://opencode.ai/zen/go";

/// Header injected into every forwarded request.
pub const DEFAULT_SESSION_HEADER: &str = "x-opencode-session";

/// Optional client header carrying a conversation id, used instead of the
/// request body when deriving the session id.
pub const DEFAULT_CONVERSATION_HEADER: &str = "x-conversation-id";

/// How long the upstream connection may sit idle before it is refreshed.
pub const DEFAULT_KEEPWARM_SECS: u64 = 45;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "opencode-proxy",
    version,
    about = "Forward OpenAI-compatible requests to opencode zen, adding an x-opencode-session header"
)]
pub struct Cli {
    /// Address to listen on. Keep it on loopback: anything wider is an open
    /// relay, since Authorization is forwarded verbatim and /stats has no auth.
    #[arg(long, value_name = "ADDR", default_value = DEFAULT_LISTEN)]
    pub listen: String,

    /// Upstream origin; request paths are appended to it unchanged.
    #[arg(
        long,
        value_name = "URL",
        default_value = DEFAULT_UPSTREAM,
        value_parser = parse_upstream
    )]
    pub upstream: String,

    /// Header to inject into forwarded requests.
    #[arg(long, value_name = "NAME", default_value = DEFAULT_SESSION_HEADER)]
    pub session_header: HeaderName,

    /// Header to read the conversation id from.
    #[arg(long, value_name = "NAME", default_value = DEFAULT_CONVERSATION_HEADER)]
    pub conversation_header: HeaderName,

    /// Refresh the upstream connection once it has been idle this long;
    /// 0 disables warm-up.
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_KEEPWARM_SECS)]
    pub keepwarm_secs: u64,
}

impl Cli {
    /// How often to refresh the upstream connection, or `None` when warm-up is
    /// turned off.
    pub fn keepwarm(&self) -> Option<Duration> {
        (self.keepwarm_secs > 0).then(|| Duration::from_secs(self.keepwarm_secs))
    }
}

/// Trims a trailing slash and rejects anything that is not an http(s) origin.
fn parse_upstream(value: &str) -> Result<String, String> {
    let trimmed = value.trim().trim_end_matches('/');

    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(trimmed.to_owned())
    } else {
        Err(format!("must be an http(s) origin, got `{trimmed}`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("opencode-proxy").chain(arguments.iter().copied()))
    }

    #[test]
    fn runs_with_no_arguments() {
        let config = parse(&[]).unwrap();

        assert_eq!(config.listen, DEFAULT_LISTEN);
        assert_eq!(config.upstream, DEFAULT_UPSTREAM);
        assert_eq!(config.session_header, "x-opencode-session");
        assert_eq!(config.conversation_header, "x-conversation-id");
        assert_eq!(config.keepwarm(), Some(Duration::from_secs(45)));
    }

    #[test]
    fn reads_every_flag() {
        let config = parse(&[
            "--listen",
            "0.0.0.0:9000",
            "--upstream",
            "https://example.com/zen/go/",
            "--session-header",
            "x-custom-session",
            "--conversation-header",
            "x-custom-thread",
            "--keepwarm-secs",
            "5",
        ])
        .unwrap();

        assert_eq!(config.listen, "0.0.0.0:9000");
        assert_eq!(config.upstream, "https://example.com/zen/go");
        assert_eq!(config.session_header, "x-custom-session");
        assert_eq!(config.conversation_header, "x-custom-thread");
        assert_eq!(config.keepwarm(), Some(Duration::from_secs(5)));
    }

    #[test]
    fn zero_seconds_turns_warm_up_off() {
        let config = parse(&["--keepwarm-secs", "0"]).unwrap();

        assert_eq!(config.keepwarm(), None);
    }

    #[test]
    fn rejects_an_upstream_without_a_scheme() {
        let err = parse(&["--upstream", "opencode.ai/zen/go"]).unwrap_err();

        assert!(err.to_string().contains("http(s) origin"), "{err}");
    }

    #[test]
    fn rejects_an_invalid_header_name() {
        let err = parse(&["--session-header", "not a header"]).unwrap_err();

        assert!(err.to_string().contains("session-header"), "{err}");
    }
}
