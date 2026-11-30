use axum::{
    extract::{rejection::JsonRejection, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tapestry_adapter_a2a::{A2aAdapter, Artifact, StreamResponse, Task};
use tapestry_protocol::{Command, EventAdapter, EventMsg};

use crate::{sse, turn::Turn, ApiError, ServerState};

const VERSION: &str = "1.0";
const MEDIA_TYPE: &str = "application/a2a+json";

pub(crate) fn routes() -> Router<ServerState> {
    Router::new()
        .route("/.well-known/agent-card.json", get(card))
        .route("/message:send", post(send_message))
        .route("/message:stream", post(stream_message))
}

async fn card(State(state): State<ServerState>) -> impl IntoResponse {
    Json(json!({
        "name": state.config.settings.agent_name.as_deref().unwrap_or("Tapestry Agent"),
        "description": "Runs a single text turn with a Tapestry agent.",
        "version": env!("CARGO_PKG_VERSION"),
        "supportedInterfaces": [{
            "url": state.config.base_url.as_str(),
            "protocolBinding": "HTTP+JSON",
            "protocolVersion": VERSION
        }],
        "capabilities": {"streaming": true},
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": [{
            "id": "text-chat",
            "name": "Text chat",
            "description": "Answer a text prompt in a single turn.",
            "tags": ["chat"]
        }]
    }))
}

#[derive(Deserialize)]
struct SendRequest {
    message: UserMessage,
    #[serde(default)]
    configuration: SendConfiguration,
    tenant: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendConfiguration {
    return_immediately: Option<bool>,
    accepted_output_modes: Option<Vec<String>>,
    task_push_notification_config: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserMessage {
    message_id: String,
    role: UserRole,
    parts: Vec<TextPart>,
    context_id: Option<String>,
    task_id: Option<String>,
}

#[derive(Deserialize)]
enum UserRole {
    #[serde(rename = "ROLE_USER")]
    User,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextPart {
    text: String,
    #[serde(rename = "metadata")]
    _metadata: Option<serde_json::Value>,
}

async fn start(
    state: ServerState,
    headers: HeaderMap,
    request: Result<Json<SendRequest>, JsonRejection>,
    streaming: bool,
) -> Result<Turn, A2aError> {
    let mut versions = headers.get_all("a2a-version").iter();
    if !versions.next().is_some_and(|version| version == VERSION) || versions.next().is_some() {
        return Err(A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "unsupported A2A version; use 1.0",
            "VERSION_NOT_SUPPORTED",
        ));
    }

    let Json(request) = request.map_err(|rejection| {
        if rejection.status() == StatusCode::UNPROCESSABLE_ENTITY {
            ApiError::bad_request(rejection.body_text())
        } else {
            ApiError::from(rejection)
        }
    })?;
    let message = request.message;
    let UserRole::User = message.role;
    if message.task_id.is_some() {
        return Err(A2aError::protocol(
            StatusCode::NOT_FOUND,
            "unknown task",
            "TASK_NOT_FOUND",
        ));
    }
    if request.tenant.is_some() || message.context_id.is_some() {
        return Err(A2aError::unsupported(
            "only new single-turn messages are supported",
        ));
    }
    if request
        .configuration
        .task_push_notification_config
        .is_some()
    {
        return Err(A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "push notifications are unavailable",
            "PUSH_NOTIFICATION_NOT_SUPPORTED",
        ));
    }
    if !streaming && request.configuration.return_immediately == Some(true) {
        return Err(A2aError::unsupported("returnImmediately is unavailable"));
    }
    if request
        .configuration
        .accepted_output_modes
        .is_some_and(|modes| !modes.is_empty() && !modes.iter().any(|mode| mode == "text/plain"))
    {
        return Err(A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "only text/plain output is supported",
            "CONTENT_TYPE_NOT_SUPPORTED",
        ));
    }
    let content = message
        .parts
        .into_iter()
        .map(|part| part.text)
        .collect::<Vec<_>>()
        .join("\n");
    if message.message_id.trim().is_empty() || content.trim().is_empty() {
        return Err(ApiError::bad_request("messageId and text parts must be non-empty").into());
    }

    Ok(state
        .start(Command::StartTurn {
            content,
            name: None,
            turn_id: None,
        })
        .await?)
}

async fn stream_message(
    State(state): State<ServerState>,
    headers: HeaderMap,
    request: Result<Json<SendRequest>, JsonRejection>,
) -> Result<Response, A2aError> {
    Ok(sse(responses(start(state, headers, request, true).await?)))
}

fn responses(turn: Turn) -> impl Stream<Item = Result<StreamResponse, ApiError>> + Send {
    stream::unfold(
        (Box::pin(turn.events()), A2aAdapter::new(), false),
        |(mut events, mut adapter, mut finished)| async move {
            if finished {
                return None;
            }
            loop {
                let batch = match events.next().await {
                    Some(Ok(event)) => {
                        let output = adapter.adapt(&event);
                        if output.is_empty() && matches!(event.msg, EventMsg::Error(_)) {
                            vec![Err(ApiError::internal())]
                        } else {
                            output.into_iter().map(Ok).collect()
                        }
                    }
                    Some(Err(error)) => {
                        finished = true;
                        let last = adapter.finish();
                        if last.is_empty() {
                            vec![Err(error)]
                        } else {
                            last.into_iter().map(Ok).collect()
                        }
                    }
                    None => {
                        finished = true;
                        adapter.finish().into_iter().map(Ok).collect()
                    }
                };
                if finished || !batch.is_empty() {
                    return Some((stream::iter(batch), (events, adapter, finished)));
                }
            }
        },
    )
    .flatten()
}

#[derive(Serialize)]
struct CompletedTask {
    #[serde(flatten)]
    task: Task,
    artifacts: Vec<Artifact>,
}

async fn send_message(
    State(state): State<ServerState>,
    headers: HeaderMap,
    request: Result<Json<SendRequest>, JsonRejection>,
) -> Result<impl IntoResponse, A2aError> {
    let mut events = Box::pin(responses(start(state, headers, request, false).await?));
    let mut task = None;
    let mut artifacts = Vec::new();
    let mut terminal = false;
    while let Some(event) = events.next().await {
        match event? {
            StreamResponse::Task(snapshot) => task = Some(snapshot),
            StreamResponse::ArtifactUpdate(update) if update.last_chunk => {
                artifacts.push(update.artifact);
            }
            StreamResponse::ArtifactUpdate(_) => {}
            StreamResponse::StatusUpdate(update) => {
                if let Some(task) = &mut task {
                    task.status = update.status;
                    terminal = true;
                }
            }
        }
    }
    let task = task.filter(|_| terminal).ok_or_else(ApiError::internal)?;
    let mut response = Json(json!({"task": CompletedTask {
        task,
        artifacts,
    }}))
    .into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(MEDIA_TYPE));
    Ok(response)
}

struct A2aError {
    error: ApiError,
    reason: Option<&'static str>,
}

impl A2aError {
    fn unsupported(message: &str) -> Self {
        Self::protocol(StatusCode::BAD_REQUEST, message, "UNSUPPORTED_OPERATION")
    }

    fn protocol(status: StatusCode, message: &str, reason: &'static str) -> Self {
        Self {
            error: ApiError {
                status,
                message: message.into(),
            },
            reason: Some(reason),
        }
    }
}

impl From<ApiError> for A2aError {
    fn from(error: ApiError) -> Self {
        Self {
            error,
            reason: None,
        }
    }
}

impl IntoResponse for A2aError {
    fn into_response(self) -> Response {
        let status = self.error.status;
        let canonical_status = match (status, self.reason) {
            (StatusCode::NOT_FOUND, _) => "NOT_FOUND",
            (StatusCode::INTERNAL_SERVER_ERROR, _) => "INTERNAL",
            (StatusCode::PAYLOAD_TOO_LARGE, _) => "RESOURCE_EXHAUSTED",
            (
                _,
                Some(
                    "VERSION_NOT_SUPPORTED"
                    | "PUSH_NOTIFICATION_NOT_SUPPORTED"
                    | "UNSUPPORTED_OPERATION",
                ),
            ) => "FAILED_PRECONDITION",
            _ => "INVALID_ARGUMENT",
        };
        let mut error = json!({
            "code": status.as_u16(),
            "status": canonical_status,
            "message": self.error.message,
        });
        if let Some(reason) = self.reason {
            error["details"] = json!([{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": reason,
                "domain": "a2a-protocol.org"
            }]);
        }
        (
            status,
            [(header::CONTENT_TYPE, MEDIA_TYPE)],
            Json(json!({"error": error})),
        )
            .into_response()
    }
}
