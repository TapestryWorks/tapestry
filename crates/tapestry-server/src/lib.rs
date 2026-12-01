//! HTTP entry points for a Tapestry agent.

mod a2a;
mod tasks;
mod turn;

use std::{convert::Infallible, sync::Arc};

use axum::{
    extract::{rejection::JsonRejection, State},
    http::StatusCode,
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Extension, Json, Router,
};
use clap::ValueEnum;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tapestry_core::{EventStore, InMemoryEventStore, ModelClient, ToolRegistry};
use tapestry_protocol::{Command, ThreadId, ThreadSettings, TurnId};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Protocol {
    /// Tapestry's native Command and Event JSON.
    Msg,
    /// A2A 1.0 HTTP+JSON text messaging.
    A2a,
}

#[derive(Clone)]
pub struct ServerConfig {
    pub protocols: Vec<Protocol>,
    pub settings: ThreadSettings,
    /// Externally reachable server root used in the A2A Agent Card.
    pub base_url: Url,
}

/// Set this request extension from trusted authentication middleware to scope
/// A2A task operations to a verified caller.
#[derive(Clone, PartialEq, Eq)]
pub struct A2aTaskPrincipal(pub String);

/// Verified identity supplied by trusted authentication middleware, never JSON.
#[derive(Clone, PartialEq, Eq)]
pub struct NativeSessionPrincipal(pub String);

#[derive(Clone)]
struct ServerState {
    config: ServerConfig,
    model: Arc<dyn ModelClient>,
    tools: Arc<ToolRegistry>,
    tasks: Arc<tasks::TaskStore>,
    store: Arc<dyn EventStore>,
    agent_id: String,
    require_principal: bool,
}

/// Build an Axum router hosting the selected protocols.
pub fn router(
    config: ServerConfig,
    model: Arc<dyn ModelClient>,
    tools: Arc<ToolRegistry>,
) -> Router {
    router_with_store(config, model, tools, Arc::new(InMemoryEventStore::new()))
}

pub fn router_with_store(
    config: ServerConfig,
    model: Arc<dyn ModelClient>,
    tools: Arc<ToolRegistry>,
    store: Arc<dyn EventStore>,
) -> Router {
    router_with_agent_store(config, model, tools, store, "native", false)
}

/// Configure a stable namespace for an agent sharing a store. Public/multi-user
/// deployments must enable require_principal and install trusted auth middleware.
pub fn router_with_agent_store(
    config: ServerConfig,
    model: Arc<dyn ModelClient>,
    tools: Arc<ToolRegistry>,
    store: Arc<dyn EventStore>,
    agent_id: impl Into<String>,
    require_principal: bool,
) -> Router {
    let mut app = Router::new().route("/healthz", get(|| async { Json(json!({"status": "ok"})) }));
    if config.protocols.contains(&Protocol::Msg) {
        app = app.route("/msg", post(native_msg));
    }
    if config.protocols.contains(&Protocol::A2a) {
        app = app.merge(a2a::routes());
    }
    app.with_state(ServerState {
        config,
        model,
        tools,
        store,
        agent_id: agent_id.into(),
        require_principal,
        tasks: Arc::new(tasks::TaskStore::default()),
    })
}

#[derive(Deserialize)]
struct NativeRequest {
    session_id: Option<ThreadId>,
    task_id: Option<TurnId>,
    #[serde(flatten)]
    command: Command,
}

async fn native_msg(
    State(state): State<ServerState>,
    principal: Option<Extension<NativeSessionPrincipal>>,
    request: Result<Json<NativeRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(NativeRequest {
        session_id,
        task_id,
        mut command,
    }) = request.map_err(ApiError::from)?;
    let Command::StartTurn { content, name, .. } = &command else {
        return Err(ApiError::bad_request("expected a start_turn command"));
    };
    if content.trim().is_empty() {
        return Err(ApiError::bad_request("content must not be empty"));
    }
    if name
        .as_ref()
        .is_some_and(|name| name.trim().is_empty() || name.contains(['\r', '\n']))
    {
        return Err(ApiError::bad_request(
            "name must be non-empty and on one line",
        ));
    }
    if state.require_principal && principal.is_none() {
        return Err(ApiError {
            status: StatusCode::UNAUTHORIZED,
            message: "verified session principal required".into(),
        });
    }
    if let Command::StartTurn { turn_id, .. } = &mut command {
        if task_id.is_some() && turn_id.is_some() && task_id != *turn_id {
            return Err(ApiError::bad_request("task_id and turn_id disagree"));
        }
        *turn_id = task_id.or(*turn_id);
        if turn_id.is_some() && session_id.is_none() {
            return Err(ApiError::bad_request("task_id requires session_id"));
        }
    }
    let principal = principal.map(|Extension(value)| value.0);
    let turn = state.start_native(command, session_id, principal).await?;
    Ok(sse(turn.events()))
}

fn sse<T: Serialize>(events: impl Stream<Item = Result<T, ApiError>> + Send + 'static) -> Response {
    let stream = events.map(|event| {
        let frame = match event {
            Ok(event) => SseEvent::default()
                .json_data(event)
                .unwrap_or_else(|error| {
                    tracing::error!(%error, "failed to serialize SSE event");
                    sse_error()
                }),
            Err(_) => sse_error(),
        };
        Ok::<_, Infallible>(frame)
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn sse_error() -> SseEvent {
    SseEvent::default()
        .event("error")
        .data(r#"{"message":"agent event stream failed"}"#)
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "agent event stream failed".into(),
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(error: JsonRejection) -> Self {
        Self {
            status: error.status(),
            message: error.body_text(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"message": self.message}))).into_response()
    }
}

#[cfg(test)]
mod tests;
