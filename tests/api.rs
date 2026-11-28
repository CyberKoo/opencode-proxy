//! What the proxy answers on its own behalf: its routes and the JSend envelope
//! around the JSON it generates.

mod common;

use axum::http::StatusCode;
use common::{ENDPOINT, Harness, JSON_BODY, PAYLOAD, SSE_BODY, serve, spawn_upstream};

/// The only path prefix that is forwarded.
const MOUNT: &str = "/opencode/go";

async fn get(
    client: &reqwest::Client,
    address: &str,
    path: &str,
) -> (StatusCode, serde_json::Value) {
    let response = client
        .get(format!("http://{address}{path}"))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();

    (status, serde_json::from_str(&body).unwrap())
}

#[tokio::test]
async fn health_is_plain_text_and_paths_under_the_mount_are_forwarded() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let address = serve(harness.router()).await;
    let client = reqwest::Client::new();

    let health = client
        .get(format!("http://{address}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(health.text().await.unwrap(), "ok\n");
    assert_eq!(harness.app.metrics.snapshot().requests_total, 0);

    let proxied = client
        .post(format!("http://{address}{MOUNT}/v1/embeddings"))
        .header("content-type", "application/json")
        .body(PAYLOAD)
        .send()
        .await
        .unwrap();
    assert_eq!(proxied.status(), StatusCode::OK);

    let recorded = fake.only_request();
    assert_eq!(
        recorded.path_and_query, "/v1/embeddings",
        "the mount point must be stripped, not forwarded",
    );
    assert!(recorded.headers.get("x-opencode-session").is_some());
}

#[tokio::test]
async fn the_mount_point_itself_is_the_upstream_root() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let address = serve(harness.router()).await;

    let response = reqwest::Client::new()
        .get(format!("http://{address}{MOUNT}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text().await.unwrap();

    assert_eq!(fake.only_request().path_and_query, "/");
}

#[tokio::test]
async fn paths_outside_the_mount_point_are_not_forwarded() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let address = serve(harness.router()).await;
    let client = reqwest::Client::new();

    for path in [
        "/",
        "/v1/chat/completions",
        "/opencode",
        "/opencode/goofy/v1",
    ] {
        let (status, envelope) = get(&client, &address, path).await;

        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "`{path}` must not be forwarded",
        );
        assert_eq!(envelope["status"], "error");
        assert_eq!(envelope["code"], 404);
        assert!(
            envelope["message"].as_str().unwrap().contains(MOUNT),
            "unexpected envelope: {envelope}",
        );
    }

    assert_eq!(
        fake.request_count(),
        0,
        "nothing outside the mount point may reach the upstream",
    );
    assert_eq!(
        harness.app.metrics.snapshot().requests_total,
        0,
        "unrelated paths must not be measured",
    );
}

#[tokio::test]
async fn upstream_error_responses_are_not_measured() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let address = serve(harness.router()).await;
    let client = reqwest::Client::new();

    for expected in [StatusCode::NOT_FOUND, StatusCode::INTERNAL_SERVER_ERROR] {
        let response = client
            .post(format!(
                "http://{address}{MOUNT}/v1/error/{}",
                expected.as_u16()
            ))
            .body(PAYLOAD)
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), expected);
        assert_eq!(response.text().await.unwrap(), SSE_BODY);
    }

    let snapshot = harness.app.metrics.snapshot();
    assert_eq!(snapshot.requests_total, 0);
    assert_eq!(snapshot.tokens_total, 0);
}

#[tokio::test]
async fn stats_report_tokens_per_second_in_a_jsend_envelope() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let address = serve(harness.router()).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{address}{MOUNT}/v1/stream"))
        .header("content-type", "application/json")
        .body(PAYLOAD)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), SSE_BODY);

    let (status, envelope) = get(&client, &address, "/stats").await;

    assert_eq!(harness.app.metrics.snapshot().requests_total, 1);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(envelope["status"], "success");

    let data = &envelope["data"];
    assert_eq!(data["requests_total"], 1);
    assert_eq!(
        data["tokens_total"], 7,
        "the usage the provider reported must win over counting deltas",
    );
    assert_eq!(data["tokens_reported"], true);
    assert_eq!(data["window"]["tokens"], 7);
    assert!(
        data["tps"].as_f64().unwrap() > 0.0,
        "unexpected stats: {envelope}",
    );
}

#[tokio::test]
async fn stats_count_tokens_from_a_non_streaming_body() {
    let fake = spawn_upstream().await;
    let harness = Harness::new(&fake);
    let address = serve(harness.router()).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{address}{MOUNT}/v1/json"))
        .header("content-type", "application/json")
        .body(PAYLOAD)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), JSON_BODY);

    let (_, envelope) = get(&client, &address, "/stats").await;

    assert_eq!(envelope["data"]["tokens_total"], 11);
    assert_eq!(envelope["data"]["tokens_reported"], true);
}

#[tokio::test]
async fn upstream_failures_come_back_as_jsend_errors() {
    // A port with nothing listening on it: bind, then let the listener go.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);

    let harness = Harness::at(&dead);
    let address = serve(harness.router()).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}{MOUNT}{ENDPOINT}"))
        .body(PAYLOAD)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    let envelope: serde_json::Value =
        serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(envelope["status"], "error");
    assert_eq!(envelope["code"], 502);
    assert!(
        envelope["message"]
            .as_str()
            .unwrap()
            .contains("upstream request failed"),
        "unexpected envelope: {envelope}",
    );
}
