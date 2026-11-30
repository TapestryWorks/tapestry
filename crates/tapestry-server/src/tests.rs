use std::time::Duration;

use axum::{
    body::{to_bytes, Body},
    http::{header, Request},
};
use serde_json::Value;
use tapestry_core::{CoreError, MockModelClient};
use tapestry_protocol::{Event, EventMsg, ModelRequest, ModelResponse, TurnId};
use tower::ServiceExt;

use super::*;

fn app(protocols: Vec<Protocol>) -> Router {
    with_model(protocols, Arc::new(MockModelClient))
}

fn with_model(protocols: Vec<Protocol>, model: Arc<dyn ModelClient>) -> Router {
    router(
        ServerConfig {
            protocols,
            settings: ThreadSettings {
                model: Some("mock-model".into()),
                include_time_context: Some(false),
                ..Default::default()
            },
            base_url: Url::parse("https://agent.example.test/").unwrap(),
        },
        model,
        Arc::new(ToolRegistry::new()),
    )
}

fn a2a_message() -> Value {
    json!({
        "message": {
            "messageId": "client-message-1",
            "role": "ROLE_USER",
            "parts": [{"text": "hello"}, {"text": "world"}]
        }
    })
}

fn post_msg(path: &str, value: Value) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

fn post_a2a(path: &str, value: Value, version: &str) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/a2a+json")
        .header("A2A-Version", version)
        .body(Body::from(value.to_string()))
        .unwrap()
}

async fn body(response: Response) -> String {
    let bytes = tokio::time::timeout(
        Duration::from_secs(3),
        to_bytes(response.into_body(), 1 << 20),
    )
    .await
    .expect("response must terminate")
    .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn sse_data(body: &str) -> impl Iterator<Item = &str> {
    body.lines().filter_map(|line| line.strip_prefix("data: "))
}

#[tokio::test]
async fn protocol_selection_controls_routes() {
    for (protocol, active, inactive) in [
        (Protocol::Msg, "/msg", "/message:stream"),
        (Protocol::A2a, "/message:stream", "/msg"),
    ] {
        let app = app(vec![protocol]);
        // GET on a registered POST route yields 405.
        for (uri, expected) in [
            (active, StatusCode::METHOD_NOT_ALLOWED),
            (inactive, StatusCode::NOT_FOUND),
            ("/healthz", StatusCode::OK),
        ] {
            let request = Request::get(uri).body(Body::empty()).unwrap();
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                expected
            );
        }

        let request = Request::get("/.well-known/agent-card.json")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        if protocol == Protocol::A2a {
            assert_eq!(response.status(), StatusCode::OK);
            let card: Value = serde_json::from_str(&body(response).await).unwrap();
            assert_eq!(
                card["supportedInterfaces"][0],
                json!({
                    "url": "https://agent.example.test/",
                    "protocolVersion": "1.0",
                    "protocolBinding": "HTTP+JSON"
                })
            );
            assert_eq!(card["capabilities"]["streaming"], true);
        } else {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
}

#[tokio::test]
async fn native_stream_returns_only_events_for_the_requested_turn() {
    let turn_id = TurnId::new();
    let request = post_msg(
        "/msg",
        json!({
            "type": "start_turn",
            "content": "hello",
            "turn_id": turn_id
        }),
    );
    let response = app(vec![Protocol::Msg, Protocol::A2a])
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let body = body(response).await;
    let events: Vec<Event> = sse_data(&body)
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert!(matches!(
        events.first().unwrap().msg,
        EventMsg::TurnStarted(_)
    ));
    assert!(matches!(
        events.last().unwrap().msg,
        EventMsg::TurnComplete(_)
    ));
    assert!(events
        .iter()
        .all(|event| event.id == events[0].id && event.turn_id == Some(turn_id)));
    assert!(events
        .windows(2)
        .all(|pair| pair[0].log_position < pair[1].log_position));
    assert!(events.iter().any(|event| matches!(
        &event.msg, EventMsg::AssistantMessage(message) if message.content.as_deref() == Some("Echo: hello")
    )));
}

#[tokio::test]
async fn a2a_supports_streaming_and_blocking_responses_on_the_same_server() {
    let app = app(vec![Protocol::Msg, Protocol::A2a]);
    let streaming = app
        .clone()
        .oneshot(post_a2a("/message:stream", a2a_message(), "1.0"));
    let blocking = app.oneshot(post_a2a("/message:send", a2a_message(), "1.0"));
    let (streaming, blocking) = tokio::join!(streaming, blocking);
    let streaming = streaming.unwrap();
    let blocking = blocking.unwrap();

    assert_eq!(streaming.status(), StatusCode::OK);
    assert_eq!(
        streaming.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let sse = body(streaming).await;
    let frames: Vec<Value> = sse_data(&sse)
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let started = &frames[0]["task"];
    assert_eq!(started["status"]["state"], "TASK_STATE_WORKING");
    let final_status = &frames.last().unwrap()["statusUpdate"];
    assert_eq!(final_status["taskId"], started["id"]);
    assert_eq!(final_status["contextId"], started["contextId"]);
    assert_eq!(final_status["status"]["state"], "TASK_STATE_COMPLETED");
    assert!(frames
        .iter()
        .any(|frame| frame["artifactUpdate"]["lastChunk"] == true
            && frame["artifactUpdate"]["artifact"]["parts"][0]["text"] == "Echo: hello\nworld"));

    assert_eq!(blocking.status(), StatusCode::OK);
    assert_eq!(
        blocking.headers()[header::CONTENT_TYPE],
        "application/a2a+json"
    );
    let response: Value = serde_json::from_str(&body(blocking).await).unwrap();
    let task = &response["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED");
    assert_ne!(task["contextId"], started["contextId"]);
    assert_eq!(
        task["artifacts"][0]["parts"][0]["text"],
        "Echo: hello\nworld"
    );
}

#[tokio::test]
async fn invalid_requests_fail_before_opening_a_stream() {
    let app = app(vec![Protocol::Msg, Protocol::A2a]);
    let mut followup = a2a_message();
    followup["message"]["taskId"] = json!("unavailable");
    let mut binary_part = a2a_message();
    binary_part["message"]["parts"] = json!([{"raw": "aGVsbG8="}]);
    let mut push = a2a_message();
    push["configuration"] = json!({"taskPushNotificationConfig": {}});
    for (request, status, reason) in [
        (
            post_msg("/msg", json!({"type": "interrupt"})),
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            post_msg("/msg", json!({"type": "start_turn", "content": " "})),
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            post_a2a("/message:stream", binary_part, "1.0"),
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            post_a2a("/message:stream", a2a_message(), "0.3"),
            StatusCode::BAD_REQUEST,
            Some("VERSION_NOT_SUPPORTED"),
        ),
        (
            post_msg("/message:stream", a2a_message()),
            StatusCode::BAD_REQUEST,
            Some("VERSION_NOT_SUPPORTED"),
        ),
        (
            post_a2a("/message:stream", followup, "1.0"),
            StatusCode::NOT_FOUND,
            Some("TASK_NOT_FOUND"),
        ),
        (
            post_a2a("/message:send", push, "1.0"),
            StatusCode::BAD_REQUEST,
            Some("PUSH_NOTIFICATION_NOT_SUPPORTED"),
        ),
    ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        assert_ne!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        if let Some(reason) = reason {
            let error: Value = serde_json::from_str(&body(response).await).unwrap();
            assert_eq!(error["error"]["details"][0]["reason"], reason);
        }
    }
}

struct FailingModel;

#[async_trait::async_trait]
impl ModelClient for FailingModel {
    async fn complete(&self, _request: ModelRequest) -> Result<ModelResponse, CoreError> {
        Err(CoreError::Model("simulated provider failure".into()))
    }
}

#[tokio::test]
async fn failed_turns_close_the_stream_with_a_terminal_event() {
    let app = with_model(vec![Protocol::Msg, Protocol::A2a], Arc::new(FailingModel));
    let native = app
        .clone()
        .oneshot(post_msg(
            "/msg",
            json!({"type": "start_turn", "content": "hello"}),
        ))
        .await
        .unwrap();
    let stream = body(native).await;
    let event: Event = serde_json::from_str(sse_data(&stream).last().unwrap()).unwrap();
    assert!(matches!(event.msg, EventMsg::Error(_)));

    let request = post_a2a("/message:stream", a2a_message(), "1.0");
    let stream = body(app.oneshot(request).await.unwrap()).await;
    let status: Value = serde_json::from_str(sse_data(&stream).last().unwrap()).unwrap();
    assert_eq!(
        status["statusUpdate"]["status"]["state"],
        "TASK_STATE_FAILED"
    );
}
