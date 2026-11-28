use http::HeaderMap;
use http::header::CONTENT_TYPE;
use serde_json::Value;

/// Longest event line kept while waiting for its terminator. A stream that
/// never sends one must not be able to grow the buffer without bound.
const MAX_LINE: usize = 64 * 1024;

/// Most of a non-streaming body that is kept so `usage` can be read from it.
/// Past this the response is simply not counted, rather than held in memory.
const MAX_BODY: usize = 1024 * 1024;

/// Whether the output arrives as server-sent events, which is what decides how
/// the body has to be read for a token count.
pub(super) fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

/// How a body has to be read to find out how many tokens it carried.
pub(super) enum Payload {
    /// `text/event-stream`: count content deltas as they go by, and pick up
    /// `usage` if the provider reports it.
    Events {
        /// Bytes of the current line that have not been terminated yet.
        partial: Vec<u8>,
        deltas: u64,
        reported: Option<u64>,
    },
    /// Anything else: keep the body so `usage` can be read once it has all
    /// arrived, or give up if it turns out to be large.
    Whole(Option<Vec<u8>>),
}

impl Payload {
    pub(super) fn new(event_stream: bool) -> Self {
        if event_stream {
            Self::Events {
                partial: Vec::new(),
                deltas: 0,
                reported: None,
            }
        } else {
            Self::Whole(Some(Vec::new()))
        }
    }

    pub(super) fn observe(&mut self, chunk: &[u8]) {
        match self {
            Self::Events {
                partial,
                deltas,
                reported,
            } => {
                let mut rest = chunk;

                while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
                    let (line, tail) = rest.split_at(end);
                    rest = &tail[1..];

                    if partial.len() + line.len() > MAX_LINE {
                        partial.clear();
                        continue;
                    }
                    partial.extend_from_slice(line);

                    if let Some(event) = read_event(partial) {
                        if event.content {
                            *deltas += 1;
                        }
                        if event.reported.is_some() {
                            *reported = event.reported;
                        }
                    }
                    partial.clear();
                }

                if partial.len() + rest.len() <= MAX_LINE {
                    partial.extend_from_slice(rest);
                } else {
                    partial.clear();
                }
            }
            Self::Whole(body) => {
                let too_big = body
                    .as_ref()
                    .is_some_and(|buffer| buffer.len() + chunk.len() > MAX_BODY);

                if too_big {
                    *body = None;
                } else if let Some(buffer) = body {
                    buffer.extend_from_slice(chunk);
                }
            }
        }
    }

    /// Output tokens, and whether the provider reported the number.
    pub(super) fn tokens(&self) -> (u64, bool) {
        match self {
            Self::Events {
                deltas, reported, ..
            } => (reported.unwrap_or(*deltas), reported.is_some()),
            Self::Whole(body) => {
                let reported = body
                    .as_ref()
                    .and_then(|buffer| serde_json::from_slice::<Value>(buffer).ok())
                    .and_then(|value| {
                        value
                            .get("usage")
                            .and_then(|usage| usage.get("completion_tokens"))
                            .and_then(Value::as_u64)
                    });

                (reported.unwrap_or(0), reported.is_some())
            }
        }
    }
}

/// What one line of an event stream says.
#[derive(Default)]
struct Event {
    /// A non-empty content delta, i.e. one more token when nothing is reported.
    content: bool,
    /// `usage.completion_tokens`, if this line carried it.
    reported: Option<u64>,
}

/// Reads one line. Anything that is not a data event — comments, `event:`
/// lines, keep-alives — and the `[DONE]` sentinel all yield `None`.
fn read_event(line: &[u8]) -> Option<Event> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let payload = line.strip_prefix(b"data:")?;
    let payload = payload.strip_prefix(b" ").unwrap_or(payload);
    let payload = std::str::from_utf8(payload).ok()?.trim();

    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }

    let value: Value = serde_json::from_str(payload).ok()?;

    Some(Event {
        content: value
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().any(|choice| {
                    choice
                        .get("delta")
                        .and_then(|delta| delta.get("content"))
                        .and_then(Value::as_str)
                        .is_some_and(|content| !content.is_empty())
                })
            }),
        reported: value
            .get("usage")
            .and_then(|usage| usage.get("completion_tokens"))
            .and_then(Value::as_u64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELTA: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";

    #[test]
    fn oversized_payloads_are_not_counted() {
        let mut line = b"data: ".to_vec();
        line.resize(MAX_LINE + 1, b'x');
        line.push(b'\n');

        let mut events = Payload::new(true);
        events.observe(&line);
        events.observe(DELTA);
        assert_eq!(events.tokens(), (1, false));

        let mut whole = Payload::new(false);
        whole.observe(&vec![b' '; MAX_BODY + 1]);
        assert!(matches!(whole, Payload::Whole(None)));
        assert_eq!(whole.tokens(), (0, false));
    }
}
