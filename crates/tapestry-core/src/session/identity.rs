use crate::error::CoreError;
use crate::session::{SessionBuilder, SessionHandle, TapestrySession};
use tapestry_protocol::{SessionId, SubmissionId, TurnId};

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
        builder: SessionBuilder,
        settings: tapestry_protocol::SessionSettings,
        content: String,
        name: Option<String>,
    ) -> Result<(TapestrySession, SessionHandle, SubmissionId), CoreError> {
        if builder.namespace.is_none() {
            return Err(CoreError::InvalidInput(
                "child agent requires an explicit agent namespace".into(),
            ));
        }
        builder
            .start_session(
                Some(self.session_id),
                Some(self.task_id),
                settings,
                content,
                name,
            )
            .await
    }
}
