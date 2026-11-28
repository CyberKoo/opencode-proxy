//! Which headers pass through untouched, and which cannot.
//!
//! The proxy's job is to change as little as possible, so both directions copy
//! headers verbatim except for the ones that cannot mean the same thing on the
//! next hop.

use http::header::{self, HeaderMap, HeaderName};

/// Client headers, minus the two the outgoing request has to state itself:
///
/// - `Host` names *this* proxy, not the upstream, so it must be left out and
///   regenerated from the target URL. Leaving it in would send the upstream a
///   vhost it does not serve.
/// - `Content-Length` describes the body as it arrived; the HTTP client
///   recomputes it from the bytes actually sent.
///
/// Everything else goes through untouched, hop-by-hop names included:
/// `Connection`, `Keep-Alive`, `Transfer-Encoding`, `TE`, `Trailer`,
/// `Upgrade`, `Proxy-*`. Measured behavior backs that up — forwarding
/// `Transfer-Encoding: chunked` from a client still produces a correctly
/// framed request, and `Connection: keep-alive` is inert.
pub fn forward_request(headers: &HeaderMap) -> HeaderMap {
    copy_without(headers, |name| {
        name == header::HOST || name == header::CONTENT_LENGTH
    })
}

/// Upstream headers, minus `Content-Length`: the body is streamed on to the
/// caller and re-framed on the way, so its length is not known up front. A
/// length copied from the upstream would leave a client waiting forever if the
/// stream were cut short.
///
/// Every other header survives, `Transfer-Encoding` included: the server
/// reuses the declared encoding instead of stacking a second one on top.
pub fn forward_response(headers: &HeaderMap) -> HeaderMap {
    copy_without(headers, |name| name == header::CONTENT_LENGTH)
}

fn copy_without(headers: &HeaderMap, skip: impl Fn(&HeaderName) -> bool) -> HeaderMap {
    let mut forwarded = HeaderMap::with_capacity(headers.len());

    for (name, value) in headers {
        if !skip(name) {
            forwarded.append(name.clone(), value.clone());
        }
    }

    forwarded
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::Request;

    fn request_headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut builder = Request::builder().uri("/v1/chat/completions");
        for (name, value) in pairs {
            builder = builder.header(*name, *value);
        }
        builder.body(()).unwrap().into_parts().0.headers
    }

    #[test]
    fn request_drops_exactly_host_and_length() {
        let headers = request_headers(&[
            ("host", "127.0.0.1:8787"),
            ("content-length", "42"),
            ("authorization", "Bearer key"),
            ("connection", "keep-alive, x-custom-hop"),
            ("transfer-encoding", "chunked"),
            ("te", "trailers"),
            ("upgrade", "h2c"),
            ("proxy-authorization", "Basic abc"),
            ("x-custom-hop", "kept"),
        ]);

        let forwarded = forward_request(&headers);

        assert!(
            forwarded.get("host").is_none(),
            "Host names the proxy, so it has to become the upstream's authority",
        );
        assert!(
            forwarded.get("content-length").is_none(),
            "the length is recomputed from the bytes actually sent",
        );

        assert_eq!(forwarded.get("authorization").unwrap(), "Bearer key");
        assert_eq!(
            forwarded.get("connection").unwrap(),
            "keep-alive, x-custom-hop",
        );
        assert_eq!(forwarded.get("transfer-encoding").unwrap(), "chunked");
        assert_eq!(forwarded.get("te").unwrap(), "trailers");
        assert_eq!(forwarded.get("upgrade").unwrap(), "h2c");
        assert_eq!(forwarded.get("proxy-authorization").unwrap(), "Basic abc");
        assert_eq!(forwarded.get("x-custom-hop").unwrap(), "kept");
    }

    #[test]
    fn response_drops_exactly_length() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "text/event-stream".parse().unwrap());
        headers.insert("content-encoding", "gzip".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        headers.insert("connection", "close".parse().unwrap());
        headers.insert("keep-alive", "timeout=5".parse().unwrap());
        headers.insert("content-length", "128".parse().unwrap());

        let forwarded = forward_response(&headers);

        assert!(forwarded.get("content-length").is_none());

        assert_eq!(forwarded.get("content-type").unwrap(), "text/event-stream");
        assert_eq!(forwarded.get("content-encoding").unwrap(), "gzip");
        assert_eq!(forwarded.get("transfer-encoding").unwrap(), "chunked");
        assert_eq!(forwarded.get("connection").unwrap(), "close");
        assert_eq!(forwarded.get("keep-alive").unwrap(), "timeout=5");
    }

    #[test]
    fn repeated_headers_keep_all_their_values() {
        let headers = request_headers(&[("cookie", "a=1"), ("cookie", "b=2")]);

        let forwarded = forward_request(&headers);

        let cookies: Vec<_> = forwarded.get_all("cookie").iter().collect();
        assert_eq!(cookies, vec!["a=1", "b=2"]);
    }
}
