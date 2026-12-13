use std::sync::Arc;

use crate::engine::{AgentEngine, EngineExecution, TurnRequest};
use crate::error::CoreError;
use tapestry_protocol::{SessionId, TurnId};

/// Routing identity shared by an agent and the agents it invokes in one turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TurnIdentity {
    pub session_id: SessionId,
    pub task_id: TurnId,
}

tokio::task_local! { pub(super) static ACTIVE_TURN: TurnIdentity; }

impl TurnIdentity {
    /// Capture before spawning independent work or serializing a downstream request.
    pub fn current() -> Option<Self> {
        ACTIVE_TURN.try_with(|identity| *identity).ok()
    }

    /// Explicitly propagate the identity into independently spawned work.
    pub async fn scope<F: std::future::Future>(self, future: F) -> F::Output {
        ACTIVE_TURN.scope(self, future).await
    }

    /// Run a child agent in an explicitly named namespace with the parent's identifiers.
    pub async fn start_child(
        self,
        engine: Arc<AgentEngine>,
        mut request: TurnRequest,
        namespace: impl Into<String>,
    ) -> Result<EngineExecution, CoreError> {
        let namespace = namespace.into();
        if namespace.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "child agent requires an explicit agent namespace".into(),
            ));
        }
        request.session_id = Some(self.session_id);
        request.turn_id = Some(self.task_id);
        request.namespace = Some(namespace);
        engine.start_turn(request).await
    }
}
