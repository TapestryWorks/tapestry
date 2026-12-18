use std::sync::Arc;

use axum::{
    extract::{rejection::JsonRejection, Path, Query, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tapestry_adapter_a2a::TaskState;
use tapestry_protocol::TurnId;

use crate::{
    sse,
    tasks::{CancelOnDrop, TaskListOptions, TaskSubscription, TrackedTask},
    A2aTaskPrincipal, ApiError, ServerState,
};

const VERSION: &str = "1.0";
const MEDIA_TYPE: &str = "application/a2a+json";

pub(crate) fn routes() -> Router<ServerState> {
    Router::new()
        .route("/.well-known/agent-card.json", get(card))
        .route("/message:send", post(send_message))
        .route("/message:stream", post(stream_message))
        .route("/tasks", get(list_tasks))
        .route("/tasks/{id}", get(get_task).post(task_action))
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
    #[serde(rename = "filename")]
    _filename: Option<String>,
    #[serde(rename = "mediaType")]
    media_type: Option<String>,
}

fn check_version(headers: &HeaderMap, uri: &Uri) -> Result<(), A2aError> {
    let mut versions = headers.get_all("a2a-version").iter();
    let header = versions.next();
    let mut params = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .filter(|(name, _)| name.eq_ignore_ascii_case("a2a-version"))
        .map(|(_, version)| version);
    let query = params.next();
    let valid = match (header, query.as_deref()) {
        (Some(header), None) => header == VERSION,
        (None, Some(query)) => query == VERSION,
        (Some(header), Some(query)) => header == VERSION && query == VERSION,
        (None, None) => false,
    };
    if !valid || versions.next().is_some() || params.next().is_some() {
        return Err(A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "unsupported A2A version; use 1.0",
            "VERSION_NOT_SUPPORTED",
        ));
    }
    Ok(())
}

async fn start(
    state: ServerState,
    request: Result<Json<SendRequest>, JsonRejection>,
    owner: Option<A2aTaskPrincipal>,
) -> Result<(Arc<TrackedTask>, TaskSubscription, bool), A2aError> {
    let Json(request) = request.map_err(|rejection| {
        if rejection.status() == StatusCode::UNPROCESSABLE_ENTITY {
            ApiError::bad_request(rejection.body_text())
        } else {
            ApiError::from(rejection)
        }
    })?;
    let message = request.message;
    let UserRole::User = message.role;
    if let Some(id) = message.task_id.as_deref() {
        find_task(&state, id, owner.as_ref())?;
        return Err(A2aError::unsupported("follow-up messages are unavailable"));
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
    if request
        .configuration
        .accepted_output_modes
        .is_some_and(|modes| !modes.is_empty() && !modes.iter().any(|mode| mode == "text/plain"))
        || message.parts.iter().any(|part| {
            part.media_type.as_deref().is_some_and(|media_type| {
                !media_type
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("text/plain")
            })
        })
    {
        return Err(A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "only text/plain is supported",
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

    if state.require_principal && owner.is_none() {
        return Err(A2aError::protocol(
            StatusCode::UNAUTHORIZED,
            "missing caller identity",
            "UNAUTHENTICATED",
        ));
    }
    let admission = crate::task_db::Admission {
        id: TurnId::new(),
        session: tapestry_protocol::SessionId::new(),
        owner: owner.map(|owner| owner.0),
        content,
        settings: state.config.settings.clone(),
    };
    let task = state.tasks.insert(&admission)?;
    if task.is_durable() {
        let subscription = task.subscription();
        let worker = task.clone();
        tokio::spawn(async move {
            let lifecycle = worker.lifecycle.lock().await;
            if worker.snapshot().task.status.state != tapestry_adapter_a2a::TaskState::Working {
                return;
            }
            match state.start_a2a(&admission, false).await {
                Ok(turn) => {
                    worker.set_abort(turn.abort_handle());
                    drop(lifecycle);
                    worker
                        .run(turn, tapestry_adapter_a2a::A2aAdapter::new())
                        .await;
                }
                Err(_) => worker.fail_restart("unable to start task"),
            }
        });
        return Ok((
            task,
            subscription,
            request.configuration.return_immediately == Some(true),
        ));
    }
    let turn = match state.start_a2a(&admission, false).await {
        Ok(turn) => turn,
        Err(error) => {
            task.fail_restart("unable to start task");
            return Err(error.into());
        }
    };
    task.set_abort(turn.abort_handle());
    let subscription = task.subscription();
    tokio::spawn(
        task.clone()
            .run(turn, tapestry_adapter_a2a::A2aAdapter::new()),
    );
    Ok((
        task,
        subscription,
        request.configuration.return_immediately == Some(true),
    ))
}

async fn stream_message(
    State(state): State<ServerState>,
    owner: Option<Extension<A2aTaskPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
    request: Result<Json<SendRequest>, JsonRejection>,
) -> Result<Response, A2aError> {
    check_version(&headers, &uri)?;
    let (task, subscription, _) = start(state, request, owner.map(|owner| owner.0)).await?;
    let guard = (!task.is_durable()).then(|| CancelOnDrop(task.clone()));
    Ok(sse(subscription.events(task, guard)))
}

async fn send_message(
    State(state): State<ServerState>,
    owner: Option<Extension<A2aTaskPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
    request: Result<Json<SendRequest>, JsonRejection>,
) -> Result<Response, A2aError> {
    check_version(&headers, &uri)?;
    let (task, subscription, return_immediately) =
        start(state, request, owner.map(|owner| owner.0)).await?;
    let snapshot = if return_immediately {
        subscription.initial_snapshot().clone()
    } else {
        let _guard = (!task.is_durable()).then(|| CancelOnDrop(task.clone()));
        task.wait().await
    };
    Ok(a2a_json(json!({"task": snapshot})))
}

async fn get_task(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    owner: Option<Extension<A2aTaskPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, A2aError> {
    check_version(&headers, &uri)?;
    let task = find_task(&state, &id, owner.as_ref().map(|owner| &owner.0))?;
    Ok(a2a_json(task.snapshot()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    context_id: Option<String>,
    status: Option<TaskState>,
    page_size: Option<u32>,
    page_token: Option<String>,
    status_timestamp_after: Option<DateTime<Utc>>,
    #[serde(default)]
    include_artifacts: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskPage {
    tasks: Vec<crate::tasks::TaskSnapshot>,
    next_page_token: String,
    page_size: usize,
    total_size: usize,
}

async fn list_tasks(
    State(state): State<ServerState>,
    owner: Option<Extension<A2aTaskPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
    query: Result<Query<ListQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, A2aError> {
    check_version(&headers, &uri)?;
    let Query(query) = query.map_err(|error| ApiError::bad_request(error.body_text()))?;
    let before = match query.page_token.as_deref() {
        None | Some("") => u64::MAX,
        Some(token) => token
            .parse()
            .map_err(|_| ApiError::bad_request("invalid page token"))?,
    };
    let limit = match query.page_size {
        None | Some(0) => 50,
        Some(limit) => limit.min(100) as usize,
    };
    let (tasks, next, total_size) = state.tasks.list(TaskListOptions {
        owner: owner.as_ref().map(|owner| &owner.0),
        before,
        context_id: query.context_id.as_deref(),
        status: query.status,
        status_since: query.status_timestamp_after,
        limit,
        include_artifacts: query.include_artifacts,
    });
    Ok(a2a_json(TaskPage {
        tasks,
        next_page_token: next.map(|token| token.to_string()).unwrap_or_default(),
        page_size: limit,
        total_size,
    }))
}

async fn task_action(
    State(state): State<ServerState>,
    Path(operation): Path<String>,
    owner: Option<Extension<A2aTaskPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, A2aError> {
    check_version(&headers, &uri)?;
    let (id, action) = operation
        .rsplit_once(':')
        .ok_or_else(A2aError::task_not_found)?;
    let task = find_task(&state, id, owner.as_ref().map(|owner| &owner.0))?;
    match action {
        "cancel" => {
            let _lifecycle = task.lifecycle.lock().await;
            task.cancel()?.map(a2a_json).ok_or_else(|| {
                A2aError::protocol(
                    StatusCode::BAD_REQUEST,
                    "task cannot be canceled",
                    "TASK_NOT_CANCELABLE",
                )
            })
        }
        "subscribe" => {
            let subscription = task.subscription();
            if subscription.terminal() {
                return Err(A2aError::unsupported("task is already terminal"));
            }
            Ok(sse(subscription.events(task, None)))
        }
        _ => Err(A2aError::task_not_found()),
    }
}

fn find_task(
    state: &ServerState,
    id: &str,
    owner: Option<&A2aTaskPrincipal>,
) -> Result<Arc<TrackedTask>, A2aError> {
    if state.require_principal && owner.is_none() {
        return Err(A2aError::task_not_found());
    }
    id.parse()
        .ok()
        .and_then(|id| state.tasks.get(id, owner))
        .ok_or_else(A2aError::task_not_found)
}

fn a2a_json(value: impl Serialize) -> Response {
    let mut response = Json(value).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(MEDIA_TYPE),
    );
    response
}

struct A2aError {
    error: ApiError,
    reason: Option<&'static str>,
}

impl A2aError {
    fn task_not_found() -> Self {
        Self::protocol(StatusCode::NOT_FOUND, "unknown task", "TASK_NOT_FOUND")
    }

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
            (StatusCode::SERVICE_UNAVAILABLE, _) => "UNAVAILABLE",
            (
                _,
                Some(
                    "VERSION_NOT_SUPPORTED"
                    | "PUSH_NOTIFICATION_NOT_SUPPORTED"
                    | "UNSUPPORTED_OPERATION"
                    | "TASK_NOT_CANCELABLE",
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
