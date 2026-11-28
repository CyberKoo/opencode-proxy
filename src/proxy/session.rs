//! Which session id a request carries, and how one is derived when the caller
//! does not bring its own.
//!
//! Upstream expects an opaque, fixed-width id and uses it to keep a
//! conversation pinned to one session. Clients pointed at this proxy usually
//! have no such thing, so the id comes from the most stable identifier a
//! request carries, in order of preference:
//!
//! 1. the session header itself — a caller that already knows its id keeps it,
//! 2. the conversation header (`x-conversation-id` by default),
//! 3. the `user` field of the body (standard OpenAI parameter),
//! 4. the opening message of the conversation — the one part that never
//!    changes while the conversation grows,
//! 5. failing all of these, the request body itself.
//!
//! Everything but the first is hashed; a supplied session id is used as-is.

use http::{HeaderMap, HeaderName};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Prefix of every generated session id, mirroring the reference client.
pub const SESSION_PREFIX: &str = "ses_";

/// Which session id this request should carry, and whether the proxy has to
/// inject it: `false` when the caller supplied the id itself, `true` when it
/// was derived here.
pub fn resolve(
    incoming: &HeaderMap,
    session_header: &HeaderName,
    conversation_header: &HeaderName,
    body: &[u8],
) -> (String, bool) {
    match supplied_session(incoming, session_header) {
        Some(session_id) => (session_id, false),
        None => {
            let conversation = conversation_id(incoming, conversation_header, body);
            (session_id_for(&conversation), true)
        }
    }
}

/// The session id the caller already supplied, if any.
fn supplied_session(headers: &HeaderMap, session_header: &HeaderName) -> Option<String> {
    headers
        .get(session_header)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// What identifies the conversation for this request: the caller's own
/// conversation header if it sent one, otherwise whatever the body reveals.
fn conversation_id(headers: &HeaderMap, conversation_header: &HeaderName, body: &[u8]) -> String {
    let supplied = headers
        .get(conversation_header)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match supplied {
        Some(value) => format!("{}:{value}", conversation_header.as_str()),
        None => conversation_key(body),
    }
}

/// Builds `ses_<32 hex chars>` from `sha256(conversation_id)`, matching the
/// reference implementation:
///
/// ```js
/// const digest = crypto.createHash("sha256").update(String(conversationId)).digest("hex").slice(0, 32);
/// return "ses_" + digest;
/// ```
pub fn session_id_for(conversation_id: &str) -> String {
    let digest = Sha256::digest(conversation_id.as_bytes());
    format!("{SESSION_PREFIX}{}", hex::encode(&digest[..16]))
}

/// Extracts a conversation key from a chat completion request body.
///
/// The key is only ever hashed, never forwarded, so it may contain whatever
/// identifies the conversation (including message content).
pub fn conversation_key(body: &[u8]) -> String {
    let Ok(json) = serde_json::from_slice::<Value>(body) else {
        return body_key(body);
    };

    user_field(&json)
        .or_else(|| opening_message(&json))
        .unwrap_or_else(|| body_key(body))
}

/// `user` is the OpenAI-sanctioned end-user identifier and is stable for a
/// whole conversation.
fn user_field(json: &Value) -> Option<String> {
    let user = json.get("user")?.as_str()?.trim();
    (!user.is_empty()).then(|| format!("user:{user}"))
}

/// The first message stays byte-identical as the conversation grows, so
/// hashing it yields the same session for every turn.
///
/// The opening *user* turn is preferred over the first message, because system
/// prompts are frequently a shared template that would collide across
/// unrelated conversations.
fn opening_message(json: &Value) -> Option<String> {
    let messages = json.get("messages")?.as_array()?;
    let message = messages
        .iter()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .or_else(|| messages.first())?;

    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
    let content = match message.get("content")? {
        Value::String(text) => text.clone(),
        // Multimodal content (text plus images) arrives as an array.
        other => other.to_string(),
    };
    if content.trim().is_empty() {
        return None;
    }

    Some(format!("message:{role}:{content}"))
}

/// Deterministic last resort: identical requests share a session, and retrying
/// a request keeps it, which is the best that can be done without a
/// conversation id.
fn body_key(body: &[u8]) -> String {
    format!("body:{}", hex::encode(Sha256::digest(body)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderValue;
    use serde_json::json;

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    const CONVERSATION_HEADER: &str = "x-conversation-id";
    const BODY: &[u8] = br#"{"messages":[{"role":"user","content":"hi"}]}"#;

    #[test]
    fn matches_the_reference_derivation() {
        // sha256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        assert_eq!(session_id_for(""), "ses_e3b0c44298fc1c149afbf4c8996fb924");
    }

    #[test]
    fn session_ids_are_fixed_width_and_distinct() {
        let first = session_id_for("thread-1");
        let second = session_id_for("thread-2");

        assert!(first.starts_with(SESSION_PREFIX));
        assert_eq!(first.len(), SESSION_PREFIX.len() + 32);
        assert!(
            first[SESSION_PREFIX.len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
        assert_ne!(first, second);
        assert_eq!(
            first,
            session_id_for("thread-1"),
            "derivation must be stable"
        );
    }

    #[test]
    fn prefers_the_user_field() {
        let body = serde_json::to_vec(&json!({
            "user": "end-user-7",
            "messages": [{ "role": "user", "content": "hello" }],
        }))
        .unwrap();

        assert_eq!(conversation_key(&body), "user:end-user-7");
    }

    #[test]
    fn session_survives_growing_conversation() {
        let turn_one = serde_json::to_vec(&json!({
            "model": "glm-5.2",
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": "what is rust?" },
            ],
        }))
        .unwrap();
        let turn_two = serde_json::to_vec(&json!({
            "model": "glm-5.2",
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": "what is rust?" },
                { "role": "assistant", "content": "a language" },
                { "role": "user", "content": "and cargo?" },
            ],
        }))
        .unwrap();

        assert_eq!(
            session_id_for(&conversation_key(&turn_one)),
            session_id_for(&conversation_key(&turn_two)),
        );
    }

    #[test]
    fn different_conversations_get_different_sessions() {
        let first = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        let second = json!({ "messages": [{ "role": "user", "content": "hey" }] });

        let first = session_id_for(&conversation_key(&serde_json::to_vec(&first).unwrap()));
        let second = session_id_for(&conversation_key(&serde_json::to_vec(&second).unwrap()));

        assert_ne!(first, second);
    }

    #[test]
    fn ignores_a_shared_system_prompt_when_a_user_turn_exists() {
        let first = json!({
            "messages": [
                { "role": "system", "content": "You are a helpful assistant." },
                { "role": "user", "content": "conversation a" },
            ],
        });
        let second = json!({
            "messages": [
                { "role": "system", "content": "You are a helpful assistant." },
                { "role": "user", "content": "conversation b" },
            ],
        });

        assert_ne!(
            conversation_key(&serde_json::to_vec(&first).unwrap()),
            conversation_key(&serde_json::to_vec(&second).unwrap()),
        );
    }

    #[test]
    fn falls_back_to_the_body_for_non_json_payloads() {
        let body = b"not json at all";

        assert_eq!(conversation_key(body), conversation_key(body));
        assert_ne!(conversation_key(body), conversation_key(b"something else"));
    }

    #[test]
    fn conversation_header_wins_over_the_body() {
        let headers = header_map(&[(CONVERSATION_HEADER, " thread-7 ")]);
        let name = HeaderName::from_static(CONVERSATION_HEADER);

        assert_eq!(
            conversation_id(&headers, &name, BODY),
            "x-conversation-id:thread-7"
        );
    }

    #[test]
    fn falls_back_to_the_body_without_a_conversation_header() {
        let name = HeaderName::from_static(CONVERSATION_HEADER);
        let from_body = conversation_id(&HeaderMap::new(), &name, BODY);

        assert_eq!(from_body, conversation_key(BODY));
        assert_ne!(from_body, conversation_id(&HeaderMap::new(), &name, b"{}"));
    }

    #[test]
    fn an_empty_conversation_header_is_ignored() {
        let headers = header_map(&[(CONVERSATION_HEADER, "   ")]);
        let name = HeaderName::from_static(CONVERSATION_HEADER);

        assert_eq!(
            conversation_id(&headers, &name, BODY),
            conversation_key(BODY)
        );
    }

    #[test]
    fn a_supplied_session_is_reused() {
        let session_header = HeaderName::from_static("x-opencode-session");
        let headers = header_map(&[("x-opencode-session", "ses_from_the_client")]);

        assert_eq!(
            supplied_session(&headers, &session_header).as_deref(),
            Some("ses_from_the_client"),
        );

        let headers = header_map(&[("x-opencode-session", "")]);
        assert_eq!(supplied_session(&headers, &session_header), None);
    }
}
