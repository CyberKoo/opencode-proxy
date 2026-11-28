//! What the proxy does to a request on its way through: one header added,
//! everything else untouched, and no handshake per request.

mod common;

use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use bytes::Bytes;
use common::{ENDPOINT, Harness, PAYLOAD, SSE_BODY, chat_request, drain, spawn_upstream};

#[tokio::test]
async fn injects_session_header_and_changes_nothing_else() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);

    let response = harness
        .app
        .proxy
        .forward(chat_request(PAYLOAD))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-upstream").unwrap(), "fake");
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream",
    );
    // The body is re-framed while streaming, so the upstream length is dropped.
    assert!(response.headers().get("content-length").is_none());

    let echoed = drain(response).await;
    assert_eq!(
        echoed,
        PAYLOAD.as_bytes(),
        "response body must pass through"
    );

    let recorded = fake.only_request();
    assert_eq!(recorded.method, "POST");
    assert_eq!(
        recorded.path_and_query, "/v1/chat/completions?stream=true",
        "path and query must pass through",
    );
    assert_eq!(
        recorded.body,
        PAYLOAD.as_bytes(),
        "body must be byte-identical",
    );
    assert_eq!(
        recorded.headers.get("authorization").unwrap(),
        "Bearer test-key",
    );
    assert_eq!(
        recorded.headers.get("content-type").unwrap(),
        "application/json",
    );

    // Apart from Host and length, headers go through untouched.
    assert_eq!(recorded.headers.get("x-custom").unwrap(), "kept");
    assert_eq!(
        recorded.headers.get("connection").unwrap(),
        "keep-alive, x-custom-hop",
    );
    assert_eq!(recorded.headers.get("x-custom-hop").unwrap(), "kept too");
    assert_eq!(
        recorded
            .headers
            .get("content-length")
            .unwrap()
            .to_str()
            .unwrap(),
        PAYLOAD.len().to_string(),
        "length must describe the bytes actually sent",
    );
    assert_ne!(
        recorded.headers.get("host").unwrap(),
        "127.0.0.1:8787",
        "host must be rewritten for the upstream",
    );

    let session = recorded.headers.get("x-opencode-session").unwrap();
    assert!(
        session.to_str().unwrap().starts_with("ses_"),
        "unexpected session header: {session:?}",
    );
}

#[tokio::test]
async fn warm_up_lets_every_request_reuse_one_connection() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);

    harness.app.upstream.warm_up().await;
    assert_eq!(
        fake.connection_count(),
        1,
        "warm-up must open the connection",
    );

    for _ in 0..3 {
        let response = harness
            .app
            .proxy
            .forward(chat_request(PAYLOAD))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drain(response).await;
    }

    assert_eq!(
        fake.connection_count(),
        1,
        "no request may pay for another DNS + TCP + TLS handshake",
    );
    assert_eq!(
        fake.request_count(),
        4,
        "warm-up plus three forwarded requests",
    );
}

#[tokio::test]
async fn keep_warm_stays_out_of_the_way_of_requests() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let interval = Duration::from_millis(200);
    harness.app.upstream.spawn_warmer(interval);

    // Keep requests flowing for several keep-warm intervals.
    for _ in 0..15 {
        harness
            .app
            .proxy
            .forward(chat_request(PAYLOAD))
            .await
            .unwrap();
        tokio::time::sleep(interval / 5).await;
    }

    assert_eq!(
        fake.warm_up_count(),
        1,
        "only the start-up warm-up: requests already keep the connection warm",
    );
}

#[tokio::test]
async fn keep_warm_refreshes_a_connection_left_idle() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let interval = Duration::from_millis(50);
    harness.app.upstream.spawn_warmer(interval);

    // Let the start-up warm-up land before counting.
    tokio::time::sleep(interval * 2).await;
    let after_startup = fake.warm_up_count();

    tokio::time::sleep(interval * 4).await;

    assert!(
        fake.warm_up_count() > after_startup,
        "an idle connection must still be refreshed",
    );
}

#[tokio::test]
async fn session_id_is_stable_while_the_conversation_grows() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);

    let first_turn = r#"{"model":"glm-5.2","messages":[{"role":"system","content":"be brief"},{"role":"user","content":"what is rust?"}]}"#;
    let second_turn = r#"{"model":"glm-5.2","messages":[{"role":"system","content":"be brief"},{"role":"user","content":"what is rust?"},{"role":"assistant","content":"a language"},{"role":"user","content":"and cargo?"}]}"#;
    let other_conversation = r#"{"model":"glm-5.2","messages":[{"role":"system","content":"be brief"},{"role":"user","content":"unrelated question"}]}"#;

    let mut sessions = Vec::new();
    for payload in [first_turn, second_turn, other_conversation] {
        harness
            .app
            .proxy
            .forward(chat_request(payload))
            .await
            .unwrap();
        sessions.push(fake.last_session_id());
    }

    assert_eq!(
        sessions[0], sessions[1],
        "later turns of a conversation must reuse the session",
    );
    assert_ne!(
        sessions[0], sessions[2],
        "a different conversation must get a different session",
    );
}

#[tokio::test]
async fn explicit_session_header_wins() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);

    let request = Request::builder()
        .method("POST")
        .uri(ENDPOINT)
        .header("x-opencode-session", "ses_from_the_client")
        .body(Bytes::from(
            r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();

    harness.app.proxy.forward(request).await.unwrap();

    assert_eq!(
        fake.only_request()
            .headers
            .get("x-opencode-session")
            .unwrap(),
        "ses_from_the_client",
    );
}

#[tokio::test]
async fn conversation_header_drives_the_session() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let payload = r#"{"messages":[{"role":"user","content":"hi"}]}"#;

    let mut sessions = Vec::new();
    for conversation in ["thread-1", "thread-1", "thread-2"] {
        let request = Request::builder()
            .method("POST")
            .uri(ENDPOINT)
            .header("x-conversation-id", conversation)
            .body(Bytes::from(payload))
            .unwrap();

        harness.app.proxy.forward(request).await.unwrap();
        sessions.push(fake.last_session_id());
    }

    assert_eq!(
        sessions[0], sessions[1],
        "same conversation id, same session"
    );
    assert_ne!(
        sessions[1], sessions[2],
        "different conversation id, different session",
    );
}

#[tokio::test]
async fn transfer_encoding_is_forwarded_once_and_the_body_stays_intact() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);

    let request = Request::builder()
        .method("POST")
        .uri("/v1/chunked")
        .body(Bytes::from(PAYLOAD))
        .unwrap();

    let response = harness.app.proxy.forward(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let framings: Vec<_> = response
        .headers()
        .get_all("transfer-encoding")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(
        framings,
        ["chunked"],
        "the declared encoding is reused, not stacked with a second one",
    );

    let echoed = drain(response).await;
    assert_eq!(
        echoed,
        SSE_BODY.as_bytes(),
        "re-framing must not lose or duplicate a single byte",
    );
}
