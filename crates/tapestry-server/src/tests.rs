use std::time::Duration;

use axum::{
    body::{to_bytes, Body},
    http::{header, Request},
};
use futures_util::StreamExt;
use serde_json::Value;
use tapestry_core::{AgentEngine, CoreError, Llm, MockLlm, ModelStream};
use tapestry_protocol::{Event, EventMsg, ModelRequest, ModelResponse, ModelStreamItem, TurnId};
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;

async fn app(protocols: Vec<Protocol>) -> Router {
    with_model(protocols, Arc::new(MockLlm)).await
}

async fn with_model(protocols: Vec<Protocol>, model: Arc<dyn Llm>) -> Router {
    let engine = AgentEngine::builder(model).build().await.unwrap();
    router(
        ServerConfig {
            protocols,
            settings: SessionSettings {
                model: Some("mock-model".into()),
                include_time_context: Some(false),
                ..Default::default()
            },
            base_url: Url::parse("https://agent.example.test/").unwrap(),
        },
        engine,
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
        let app = app(vec![protocol]).await;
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
            "session_id": SessionId::new(),
            "turn_id": turn_id
        }),
    );
    let response = app(vec![Protocol::Msg, Protocol::A2a])
        .await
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
    let app = app(vec![Protocol::Msg, Protocol::A2a]).await;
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
    let app = app(vec![Protocol::Msg, Protocol::A2a]).await;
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

const PRIVATE_PROVIDER_ERROR: &str = "simulated private provider failure";

struct FailingModel;

#[async_trait::async_trait]
impl Llm for FailingModel {
    async fn complete(&self, _request: ModelRequest) -> Result<ModelResponse, CoreError> {
        Err(CoreError::Model(PRIVATE_PROVIDER_ERROR.into()))
    }
}

#[tokio::test]
async fn failed_turns_close_the_stream_with_a_terminal_event() {
    let app = with_model(vec![Protocol::Msg, Protocol::A2a], Arc::new(FailingModel)).await;
    for _ in 0..20 {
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
        assert!(matches!(
            event.msg,
            EventMsg::Error(error) if error.message == "agent turn failed"
        ));
        assert!(!stream.contains(PRIVATE_PROVIDER_ERROR));
    }

    let request = post_a2a("/message:stream", a2a_message(), "1.0");
    let stream = body(app.clone().oneshot(request).await.unwrap()).await;
    assert!(!stream.contains(PRIVATE_PROVIDER_ERROR));
    let status: Value = serde_json::from_str(sse_data(&stream).last().unwrap()).unwrap();
    assert_eq!(
        status["statusUpdate"]["status"]["state"],
        "TASK_STATE_FAILED"
    );
}

async fn json_response(response: Response) -> Value {
    serde_json::from_str(&body(response).await).unwrap()
}

fn task_request(method: &str, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap()
}

fn owned(mut request: Request<Body>, name: &str) -> Request<Body> {
    request
        .extensions_mut()
        .insert(A2aTaskPrincipal(name.into()));
    request
}

#[tokio::test]
async fn accepts_a2a_text_media_type_and_query_version() {
    let mut request = a2a_message();
    request["message"]["parts"] =
        json!([{"text": "hello", "mediaType": "text/plain; charset=utf-8"}]);
    let response = app(vec![Protocol::A2a])
        .await
        .oneshot(post_msg("/message:send?A2A-Version=1.0", request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_response(response).await["task"]["artifacts"][0]["parts"][0]["text"],
        "Echo: hello"
    );
}

#[tokio::test]
async fn blocking_a2a_returns_and_retains_sanitized_failure() {
    let app = with_model(vec![Protocol::A2a], Arc::new(FailingModel)).await;
    let response = app
        .clone()
        .oneshot(post_a2a("/message:send", a2a_message(), "1.0"))
        .await
        .unwrap();
    let sent = body(response).await;
    assert!(!sent.contains(PRIVATE_PROVIDER_ERROR));
    let request: Value = serde_json::from_str(&sent).unwrap();
    let task = &request["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_FAILED");

    let path = format!("/tasks/{}", task["id"].as_str().unwrap());
    let response = app.oneshot(task_request("GET", &path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&json_response(response).await, task);
}

#[derive(Default)]
struct ControlledModel {
    started: Notify,
    release: Notify,
    dropped: Notify,
}

struct NotifyOnDrop<'a>(&'a Notify);

impl Drop for NotifyOnDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait::async_trait]
impl Llm for ControlledModel {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
        let _guard = NotifyOnDrop(&self.dropped);
        self.started.notify_one();
        self.release.notified().await;
        MockLlm.complete(request).await
    }
}

async fn notified(notify: &Notify) {
    tokio::time::timeout(Duration::from_secs(3), notify.notified())
        .await
        .expect("model must reach the expected state");
}

#[tokio::test]
async fn dropping_a2a_sse_response_aborts_the_model_call() {
    let model = Arc::new(ControlledModel::default());
    let response = with_model(vec![Protocol::Msg, Protocol::A2a], model.clone())
        .await
        .oneshot(post_a2a("/message:stream", a2a_message(), "1.0"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    notified(&model.started).await;
    drop(response);
    notified(&model.dropped).await;
}

async fn submit_background(app: &Router) -> String {
    let mut message = a2a_message();
    message["configuration"] = json!({"returnImmediately": true});
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        app.clone()
            .oneshot(post_a2a("/message:send", message, "1.0")),
    )
    .await
    .expect("submission must not wait for the model")
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = json_response(response).await;
    assert_eq!(response["task"]["status"]["state"], "TASK_STATE_WORKING");
    response["task"]["id"].as_str().unwrap().into()
}

#[tokio::test]
async fn background_a2a_task_can_be_polled_and_subscribed() {
    let model = Arc::new(ControlledModel::default());
    let app = with_model(vec![Protocol::A2a], model.clone()).await;
    let id = submit_background(&app).await;
    let path = format!("/tasks/{id}");
    let subscription = format!("{path}:subscribe");
    let running = app
        .clone()
        .oneshot(task_request("GET", &path))
        .await
        .unwrap();
    assert_eq!(
        json_response(running).await["status"]["state"],
        "TASK_STATE_WORKING"
    );

    let updates = app
        .clone()
        .oneshot(task_request("POST", &subscription))
        .await
        .unwrap();
    assert_eq!(updates.status(), StatusCode::OK);
    drop(updates);
    let updates = app
        .clone()
        .oneshot(task_request("POST", &subscription))
        .await
        .unwrap();
    model.release.notify_one();
    let stream = body(updates).await;
    let frames: Vec<Value> = sse_data(&stream)
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert_eq!(frames[0]["task"]["id"], id);
    assert_eq!(
        frames.last().unwrap()["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let done = app
        .clone()
        .oneshot(task_request("GET", &path))
        .await
        .unwrap();
    let done = json_response(done).await;
    assert_eq!(done["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(
        done["artifacts"][0]["parts"][0]["text"],
        "Echo: hello\nworld"
    );
    let late = app
        .oneshot(task_request("POST", &subscription))
        .await
        .unwrap();
    assert_eq!(late.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn canceling_a_background_task_stops_worker_and_retains_terminal_state() {
    let model = Arc::new(ControlledModel::default());
    let app = with_model(vec![Protocol::A2a], model.clone()).await;
    let id = submit_background(&app).await;
    notified(&model.started).await;
    let path = format!("/tasks/{id}");
    let cancel = format!("{path}:cancel");
    let updates = app
        .clone()
        .oneshot(task_request("POST", &format!("{path}:subscribe")))
        .await
        .unwrap();

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(task_request("POST", &cancel))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_response(response).await["status"]["state"],
            "TASK_STATE_CANCELED"
        );
    }
    notified(&model.dropped).await;
    let stream = body(updates).await;
    let final_frame: Value = serde_json::from_str(sse_data(&stream).last().unwrap()).unwrap();
    assert_eq!(
        final_frame["statusUpdate"]["status"]["state"],
        "TASK_STATE_CANCELED"
    );
    let response = app.oneshot(task_request("GET", &path)).await.unwrap();
    assert_eq!(
        json_response(response).await["status"]["state"],
        "TASK_STATE_CANCELED"
    );
}

#[tokio::test]
async fn task_listing_is_scoped_paginated_and_respects_artifact_filter() {
    let app = app(vec![Protocol::A2a]).await;
    let mut ids = Vec::new();
    for owner in ["alice", "alice", "bob"] {
        let response = app
            .clone()
            .oneshot(owned(
                post_a2a("/message:send", a2a_message(), "1.0"),
                owner,
            ))
            .await
            .unwrap();
        ids.push(
            json_response(response).await["task"]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let path = format!("/tasks/{}", ids[0]);
    for request in [
        owned(task_request("GET", &path), "bob"),
        task_request("GET", &path),
    ] {
        let denied = app.clone().oneshot(request).await.unwrap();
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    }

    let response = app
        .clone()
        .oneshot(owned(task_request("GET", "/tasks?pageSize=1"), "alice"))
        .await
        .unwrap();
    let first = json_response(response).await;
    assert_eq!(first["totalSize"], 2);
    assert_eq!(first["tasks"][0]["id"], ids[1]);
    assert!(first["tasks"][0].get("artifacts").is_none());
    let cursor = first["nextPageToken"].as_str().unwrap();
    let path = format!("/tasks?pageSize=1&pageToken={cursor}&includeArtifacts=true");
    let response = app
        .clone()
        .oneshot(owned(task_request("GET", &path), "alice"))
        .await
        .unwrap();
    let next = json_response(response).await;
    assert_eq!(next["nextPageToken"], "");
    assert_eq!(next["totalSize"], 2);
    assert_eq!(next["tasks"][0]["id"], ids[0]);
    assert_eq!(
        next["tasks"][0]["artifacts"][0]["parts"][0]["text"],
        "Echo: hello\nworld"
    );

    let response = app.oneshot(task_request("GET", "/tasks")).await.unwrap();
    assert_eq!(json_response(response).await["tasks"], json!([]));
}

struct BurstModel;

#[async_trait::async_trait]
impl Llm for BurstModel {
    async fn complete(&self, _: ModelRequest) -> Result<ModelResponse, CoreError> {
        Ok(ModelResponse {
            content: Some("x".repeat(128)),
            tool_calls: Vec::new(),
            usage: Default::default(),
        })
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, CoreError> {
        let mut items: Vec<_> = (0..128)
            .map(|_| Ok(ModelStreamItem::TextDelta { text: "x".into() }))
            .collect();
        items.push(Ok(ModelStreamItem::Completed {
            response: self.complete(request).await?,
        }));
        Ok(ModelStream::from_items(items))
    }
}

#[tokio::test]
async fn slow_a2a_stream_recovers_artifact_and_terminal_frames() {
    let app = with_model(vec![Protocol::A2a], Arc::new(BurstModel)).await;
    let response = app
        .clone()
        .oneshot(post_a2a("/message:stream", a2a_message(), "1.0"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = stream.next().await.unwrap().unwrap();
    let first: Value = serde_json::from_str(
        sse_data(std::str::from_utf8(&first).unwrap())
            .next()
            .unwrap(),
    )
    .unwrap();
    let id = first["task"]["id"].as_str().unwrap();
    let path = format!("/tasks/{id}");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let response = app
                .clone()
                .oneshot(task_request("GET", &path))
                .await
                .unwrap();
            if json_response(response).await["status"]["state"] == "TASK_STATE_COMPLETED" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("task must complete without a reader");

    let rest = body(Body::from_stream(stream).into_response()).await;
    let frames: Vec<Value> = sse_data(&rest)
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["artifactUpdate"]["append"], false);
    assert_eq!(frames[0]["artifactUpdate"]["lastChunk"], true);
    assert_eq!(
        frames[0]["artifactUpdate"]["artifact"]["parts"][0]["text"],
        "x".repeat(128)
    );
    assert_eq!(
        frames[1]["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
}

#[derive(Default)]
struct RecordingModel(std::sync::Mutex<Vec<(tapestry_core::TurnIdentity, usize)>>);

#[async_trait::async_trait]
impl Llm for RecordingModel {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
        let users = request
            .events
            .iter()
            .filter(|event| matches!(event.msg, EventMsg::UserMessage(_)))
            .count();
        self.0
            .lock()
            .unwrap()
            .push((tapestry_core::TurnIdentity::current().unwrap(), users));
        MockLlm.complete(request).await
    }
}

#[tokio::test]
async fn native_session_routes_turn_events() {
    let model = Arc::new(RecordingModel::default());
    let app = with_model(vec![Protocol::Msg], model.clone()).await;
    let send = |fields: Value| {
        let mut input = json!({"type":"start_turn","content":"hello"});
        input
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        app.clone().oneshot(post_msg("/msg", input))
    };
    async fn events(response: Response) -> Vec<Event> {
        assert_eq!(response.status(), StatusCode::OK);
        sse_data(&body(response).await)
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }
    let first = events(send(json!({})).await.unwrap()).await;
    let session = first[0].session_id;
    let second = events(send(json!({"session_id":session})).await.unwrap()).await;
    assert_eq!(second[0].session_id, session);
    assert_ne!(first[0].turn_id, second[0].turn_id);
    assert!(second[0].log_position > first.last().unwrap().log_position);
    let task = TurnId::new();
    let third = events(
        send(json!({"session_id":session,"task_id":task}))
            .await
            .unwrap(),
    )
    .await;
    assert!(third
        .iter()
        .all(|e| e.session_id == session && e.turn_id == Some(task)));
    assert_eq!(
        send(json!({"task_id":task})).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let calls = model.0.lock().unwrap();
    assert_eq!(
        calls.iter().map(|(_, users)| *users).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(calls[2].0.session_id, session);
    assert_eq!(calls[2].0.task_id, task);
}

fn native_config() -> ServerConfig {
    ServerConfig {
        protocols: vec![Protocol::Msg],
        settings: SessionSettings {
            model: Some("mock-model".into()),
            include_time_context: Some(false),
            ..Default::default()
        },
        base_url: Url::parse("https://agent.example.test/").unwrap(),
    }
}

fn native_request(session: SessionId, task: TurnId) -> Request<Body> {
    post_msg(
        "/msg",
        json!({
            "type": "start_turn", "content": "hello",
            "session_id": session, "task_id": task
        }),
    )
}

#[tokio::test]
async fn native_rejects_legacy_task_without_session_and_duplicate_task() {
    let app = app(vec![Protocol::Msg]).await;
    let session = SessionId::new();
    let task = TurnId::new();
    let response = app
        .clone()
        .oneshot(post_msg(
            "/msg",
            json!({"type":"start_turn", "content":"hello", "turn_id":task}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = app
        .clone()
        .oneshot(native_request(session, task))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body(response).await;
    let response = app.oneshot(native_request(session, task)).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn native_disconnect_keeps_execution_and_lease_until_worker_finishes() {
    let model = Arc::new(ControlledModel::default());
    let app = with_model(vec![Protocol::Msg], model.clone()).await;
    let session = SessionId::new();
    let task = TurnId::new();
    let response = app
        .clone()
        .oneshot(native_request(session, task))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    notified(&model.started).await;
    drop(response);
    let response = app
        .clone()
        .oneshot(native_request(session, TurnId::new()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    model.release.notify_one();
    notified(&model.dropped).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            // Inspect the persisted terminal event through the same namespace.
            let response = app
                .clone()
                .oneshot(native_request(session, task))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            // A different task eventually acquires the lease.
            let response = app
                .clone()
                .oneshot(native_request(session, TurnId::new()))
                .await
                .unwrap();
            if response.status() == StatusCode::OK {
                model.release.notify_one();
                body(response).await;
                break;
            }
            assert_eq!(response.status(), StatusCode::CONFLICT);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_principals_and_agent_namespaces_are_isolated_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let model = Arc::new(RecordingModel::default());
    let engine = AgentEngine::builder(model.clone()).build().await.unwrap();
    let session = SessionId::new();
    let task = TurnId::new();
    for (agent, owner, task) in [
        ("parent", "alice", task),
        ("parent", "alice", TurnId::new()),
        ("parent", "bob", task),
        ("child", "alice", task),
    ] {
        let store = Arc::new(tapestry_core::SqliteEventStore::open(&path).await.unwrap());
        let app = router_with_agent_store(native_config(), engine.clone(), store, agent, true);
        let response = app
            .clone()
            .oneshot(native_request(session, task))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let mut request = native_request(session, task);
        request
            .extensions_mut()
            .insert(NativeSessionPrincipal(owner.into()));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let stream = body(response).await;
        let events: Vec<Event> = sse_data(&stream)
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert!(events
            .iter()
            .all(|event| event.session_id == session && event.turn_id == Some(task)));
    }
    let calls = model.0.lock().unwrap();
    assert_eq!(
        calls.iter().map(|(_, users)| *users).collect::<Vec<_>>(),
        [1, 2, 1, 1]
    );
}

struct RestartModel {
    phase: u8,
    boundary: Arc<Notify>,
}

#[async_trait::async_trait]
impl Llm for RestartModel {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
        use tapestry_protocol::{ToolCall, ToolCallId};
        let prior_result = request.events.iter().any(
            |e| matches!(&e.msg, EventMsg::ToolCallEnd(t) if t.result.output == "effect recorded"),
        );
        if self.phase == 0 && prior_result {
            self.boundary.notify_one();
            return std::future::pending().await;
        }
        if self.phase == 1 {
            assert!(prior_result, "resume must include previous tool evidence");
            return Ok(ModelResponse {
                content: Some("checkpoint resumed".into()),
                tool_calls: Vec::new(),
                usage: Default::default(),
            });
        }
        Ok(ModelResponse {
            content: Some("starting work".into()),
            tool_calls: vec![ToolCall::new(
                ToolCallId::generate(),
                "effect",
                json!({"description":"record effect"}),
            )],
            usage: Default::default(),
        })
    }
}

struct RestartTool {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    block: bool,
    boundary: Arc<Notify>,
}

#[async_trait::async_trait]
impl tapestry_core::Tool for RestartTool {
    fn name(&self) -> &str {
        "effect"
    }
    fn spec(&self) -> tapestry_protocol::ToolSpec {
        tapestry_protocol::ToolSpec {
            name: "effect".into(),
            description: "record a mock side effect".into(),
            parameters: json!({"type":"object","properties":{}}),
        }
    }
    async fn execute(&self, call: &tapestry_protocol::ToolCall) -> tapestry_protocol::ToolResult {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.block {
            self.boundary.notify_one();
            return std::future::pending().await;
        }
        tapestry_protocol::ToolResult::completed(call, "effect recorded")
    }
}

#[test]
fn durable_a2a_restart_preserves_id_and_never_repeats_tools() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (interrupted_tool, truncated, cancel, busy) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (true, false, true, false),
        (false, false, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let open = |phase| {
            let dir = dir.path().to_owned();
            let calls = calls.clone();
            async move {
                let boundary = Arc::new(Notify::new());
                let engine = AgentEngine::builder(Arc::new(RestartModel {
                    phase,
                    boundary: boundary.clone(),
                }))
                .tool(Arc::new(RestartTool {
                    calls,
                    block: interrupted_tool,
                    boundary: boundary.clone(),
                }))
                .build()
                .await
                .unwrap();
                let app = durable_router(
                    ServerConfig {
                        protocols: vec![Protocol::A2a],
                        settings: SessionSettings {
                            include_time_context: Some(false),
                            ..Default::default()
                        },
                        base_url: Url::parse("https://agent.example.test/").unwrap(),
                    },
                    engine,
                    dir.join("events.db"),
                    dir.join("tasks.db"),
                    "test-agent",
                    true,
                )
                .await
                .unwrap();
                (app, boundary)
            }
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (id, session) = runtime.block_on(async {
            let (app, boundary) = open(0).await;
            let mut payload = a2a_message();
            payload["configuration"] = json!({"returnImmediately":true});
            let response = app
                .clone()
                .oneshot(owned(post_a2a("/message:send", payload, "1.0"), "alice"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let initial = json_response(response).await;
            let id = initial["task"]["id"].as_str().unwrap().to_owned();
            let session = initial["task"]["contextId"]
                .as_str()
                .unwrap()
                .parse::<SessionId>()
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), boundary.notified())
                .await
                .unwrap();
            let snapshot_path = format!("/tasks/{id}");
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let snapshot = json_response(
                        app.clone()
                            .oneshot(owned(task_request("GET", &snapshot_path), "alice"))
                            .await
                            .unwrap(),
                    )
                    .await;
                    if snapshot.to_string().contains("starting work") {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("pre-restart artifact must be committed");
            if cancel {
                let path = format!("/tasks/{id}:cancel");
                let response = app
                    .oneshot(owned(task_request("POST", &path), "alice"))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let event_path = dir.path().join("events.db").canonicalize().unwrap();
                let task_path = dir.path().join("tasks.db");
                let identity = tapestry_core::SqliteEventStore::open(&event_path)
                    .await
                    .unwrap()
                    .database_identity()
                    .await
                    .unwrap();
                // Reclaim the database without stopping this runtime: the
                // canceled projection reader cannot hold an orphaned DB lease.
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if crate::task_db::TaskDb::open(
                            &task_path,
                            &event_path,
                            &identity,
                            "test-agent",
                        )
                        .is_ok()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("canceled projection must exit");
            }
            (id, session)
        });
        // Discard the entire runtime, simulating abrupt worker termination
        // without going through the A2A cancellation path.
        drop(runtime);
        if truncated {
            let raw = rusqlite::Connection::open(dir.path().join("events.db")).unwrap();
            raw.execute("DELETE FROM tapestry_events WHERE log_position=(SELECT max(log_position) FROM tapestry_events)",[]).unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let _lease = if busy {
                let events = tapestry_core::SqliteEventStore::open(dir.path().join("events.db"))
                    .await
                    .unwrap();
                let namespaced = tapestry_core::NamespacedEventStore::new(
                    Arc::new(events),
                    &serde_json::to_string(&("a2a", "test-agent")).unwrap(),
                );
                Some(namespaced.acquire_session(session).await.unwrap())
            } else {
                None
            };
            let (app, _) = open(1).await;
            let path = format!("/tasks/{id}");
            let wrong = app
                .clone()
                .oneshot(owned(task_request("GET", &path), "bob"))
                .await
                .unwrap();
            assert_eq!(wrong.status(), StatusCode::NOT_FOUND);
            if busy {
                let snapshot = json_response(
                    app.oneshot(owned(task_request("GET", &path), "alice"))
                        .await
                        .unwrap(),
                )
                .await;
                assert_eq!(snapshot["status"]["state"], "TASK_STATE_WORKING");
                assert!(snapshot.to_string().contains("starting work"));
                return;
            }
            let task = tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    let value = json_response(
                        app.clone()
                            .oneshot(owned(task_request("GET", &path), "alice"))
                            .await
                            .unwrap(),
                    )
                    .await;
                    if value["status"]["state"] != "TASK_STATE_WORKING" {
                        break value;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(task["id"], id);
            if cancel {
                assert_eq!(task["status"]["state"], "TASK_STATE_CANCELED");
            } else if truncated {
                assert_eq!(task["status"]["state"], "TASK_STATE_FAILED");
                assert!(task
                    .to_string()
                    .contains("event store checkpoint missing or inconsistent"));
            } else if interrupted_tool {
                assert_eq!(task["status"]["state"], "TASK_STATE_FAILED");
                assert!(task.to_string().contains("reconcile prior side effects"));
            } else {
                assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED", "{task}");
                assert!(task.to_string().contains("checkpoint resumed"));
            }
            assert!(task.to_string().contains("starting work"));
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn native_event_pages_replay_without_model_calls_and_isolate_principals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replay.sqlite");
    let model = Arc::new(RecordingModel::default());
    let engine = AgentEngine::builder(model.clone()).build().await.unwrap();
    let session = SessionId::new();
    let task = TurnId::new();
    let store = Arc::new(tapestry_core::SqliteEventStore::open(&path).await.unwrap());
    let app = router_with_agent_store(native_config(), engine.clone(), store, "parent", true);
    let mut request = native_request(session, task);
    request
        .extensions_mut()
        .insert(NativeSessionPrincipal("alice".into()));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = body(response).await;
    let original: Vec<Event> = sse_data(&stream)
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    drop(app);

    let store = Arc::new(tapestry_core::SqliteEventStore::open(&path).await.unwrap());
    let app = router_with_agent_store(native_config(), engine, store, "parent", true);
    let route = format!("/sessions/{session}/events");
    let request = |uri: &str, principal: Option<&str>| {
        let mut request = Request::get(uri).body(Body::empty()).unwrap();
        if let Some(owner) = principal {
            request
                .extensions_mut()
                .insert(NativeSessionPrincipal(owner.into()));
        }
        request
    };
    for (principal, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("bob"), StatusCode::NOT_FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(request(&route, principal))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    for suffix in ["?limit=0", "?limit=201", "?after=999999"] {
        let response = app
            .clone()
            .oneshot(request(&format!("{route}{suffix}"), Some("alice")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let mut cursor = 0;
    let mut replayed = Vec::<Event>::new();
    loop {
        let uri = format!("{route}?after={cursor}&limit=2");
        let response = app
            .clone()
            .oneshot(request(&uri, Some("alice")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let page = json_response(response).await;
        let events: Vec<Event> = serde_json::from_value(page["events"].clone()).unwrap();
        assert!(events.len() <= 2);
        assert_eq!(
            events
                .iter()
                .map(|event| event.log_position)
                .collect::<Vec<_>>(),
            ((cursor + 1)..=(cursor + events.len() as u64)).collect::<Vec<_>>()
        );
        cursor = page["next_after"].as_u64().unwrap();
        replayed.extend(events);
        if !page["has_more"].as_bool().unwrap() {
            assert_eq!(cursor, page["head"].as_u64().unwrap());
            break;
        }
    }
    assert_eq!(
        replayed
            .into_iter()
            .filter(|event| event.turn_id == Some(task))
            .collect::<Vec<_>>(),
        original
    );
    let response = app
        .oneshot(request(&format!("{route}?after={cursor}"), Some("alice")))
        .await
        .unwrap();
    let page = json_response(response).await;
    assert_eq!(page["events"], json!([]));
    assert_eq!(page["next_after"], cursor);
    assert_eq!(page["has_more"], false);
    assert_eq!(model.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn native_event_replay_redacts_failures_and_requires_msg_protocol() {
    let native = with_model(vec![Protocol::Msg], Arc::new(FailingModel)).await;
    let session = SessionId::new();
    let response = native
        .clone()
        .oneshot(native_request(session, TurnId::new()))
        .await
        .unwrap();
    body(response).await;
    let path = format!("/sessions/{session}/events");
    let response = native
        .oneshot(Request::get(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = body(response).await;
    assert!(!response.contains(PRIVATE_PROVIDER_ERROR));
    assert!(response.contains("agent turn failed"));
    let response = app(vec![Protocol::A2a])
        .await
        .oneshot(Request::get(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

async fn next_native_sse_event(
    stream: &mut (impl futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin),
    buffer: &mut String,
) -> Event {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(end) = buffer.find("\n\n") {
                let frame = buffer[..end].to_owned();
                buffer.drain(..end + 2);
                if let Some(data) = frame.lines().find_map(|line| line.strip_prefix("data: ")) {
                    let event: Event = serde_json::from_str(data).unwrap();
                    let id = frame
                        .lines()
                        .find_map(|line| line.strip_prefix("id: "))
                        .unwrap();
                    assert_eq!(id.parse::<u64>().unwrap(), event.log_position);
                    return event;
                }
            } else {
                let chunk = stream
                    .next()
                    .await
                    .expect("stream must remain open")
                    .unwrap();
                buffer.push_str(std::str::from_utf8(&chunk).unwrap());
            }
        }
    })
    .await
    .expect("event stream must make progress")
}

#[tokio::test]
async fn native_sse_stream_replays_then_follows_and_reconnects_without_dispatch() {
    let model = Arc::new(RecordingModel::default());
    let engine = AgentEngine::builder(model.clone()).build().await.unwrap();
    let app = router_with_agent_store(
        native_config(),
        engine,
        Arc::new(InMemoryEventStore::new()),
        "agent",
        true,
    );
    let session = SessionId::new();
    let first_task = TurnId::new();
    let second_task = TurnId::new();
    let as_alice = |mut request: Request<Body>| {
        request
            .extensions_mut()
            .insert(NativeSessionPrincipal("alice".into()));
        request
    };
    let response = app
        .clone()
        .oneshot(as_alice(native_request(session, first_task)))
        .await
        .unwrap();
    let first: Vec<Event> = sse_data(&body(response).await)
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let path = format!("/sessions/{session}/events/stream?after=0");
    for (principal, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("bob"), StatusCode::NOT_FOUND),
    ] {
        let mut request = Request::get(&path).body(Body::empty()).unwrap();
        if let Some(owner) = principal {
            request
                .extensions_mut()
                .insert(NativeSessionPrincipal(owner.into()));
        }
        assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
    }
    for cursor in ["invalid", "999999"] {
        let request = Request::get(&path)
            .header("last-event-id", cursor)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(as_alice(request)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let request = Request::get(&path)
        .header("last-event-id", (first[0].log_position - 1).to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(as_alice(request)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let mut stream = response.into_body().into_data_stream();
    let mut buffer = String::new();
    for event in &first {
        assert_eq!(
            next_native_sse_event(&mut stream, &mut buffer).await,
            *event
        );
    }

    let response = app
        .clone()
        .oneshot(as_alice(native_request(session, second_task)))
        .await
        .unwrap();
    let second: Vec<Event> = sse_data(&body(response).await)
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let mut observed = Vec::new();
    let mut last = first.last().unwrap().log_position;
    loop {
        let event = next_native_sse_event(&mut stream, &mut buffer).await;
        assert_eq!(event.log_position, last + 1);
        last = event.log_position;
        if event.turn_id == Some(second_task) {
            observed.push(event);
        }
        if last == second.last().unwrap().log_position {
            break;
        }
    }
    assert_eq!(observed, second);
    drop(stream);

    let request = Request::get(&path)
        .header("last-event-id", (last - 1).to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(as_alice(request)).await.unwrap();
    let mut stream = response.into_body().into_data_stream();
    let event = next_native_sse_event(&mut stream, &mut String::new()).await;
    assert_eq!(event, *second.last().unwrap());
    assert_eq!(model.0.lock().unwrap().len(), 2);
}
