use futures_util::{stream, Stream};
use tapestry_core::{
    EngineExecution, EventStore, ExecutionCompletion, InMemoryEventStore, TurnRequest,
};
use tapestry_protocol::{Command, Event, EventMsg, SessionId};
use tokio::task::AbortHandle;

use crate::{ApiError, ServerState};

pub(crate) struct Turn {
    execution: EngineExecution,
    completion: ExecutionCompletion,
    abort: AbortOnDrop,
    pub(crate) session_id: SessionId,
}

struct AbortOnDrop(Option<AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = &self.0 {
            abort.abort();
        }
    }
}

impl ServerState {
    pub(crate) async fn start(&self, command: Command) -> Result<Turn, ApiError> {
        let store: std::sync::Arc<dyn EventStore> = std::sync::Arc::new(InMemoryEventStore::new());
        self.start_request(command, None, None, store, false).await
    }

    pub(crate) async fn start_native(
        &self,
        command: Command,
        session_id: Option<SessionId>,
        principal: Option<String>,
    ) -> Result<Turn, ApiError> {
        let namespace = serde_json::to_string(&("native", &self.agent_id, principal))
            .map_err(|_| ApiError::internal())?;
        self.start_request(
            command,
            session_id,
            Some(namespace),
            self.store.clone(),
            true,
        )
        .await
    }

    async fn start_request(
        &self,
        command: Command,
        session_id: Option<SessionId>,
        namespace: Option<String>,
        store: std::sync::Arc<dyn EventStore>,
        native: bool,
    ) -> Result<Turn, ApiError> {
        let Command::StartTurn {
            content,
            name,
            turn_id,
        } = command
        else {
            return Err(ApiError::bad_request("expected a start_turn command"));
        };
        let mut request = TurnRequest::new(content, store);
        request.session_id = session_id.or_else(|| (!native).then(SessionId::new));
        request.turn_id = turn_id;
        request.namespace = namespace;
        request.name = name;
        request.settings = self.config.settings.clone();
        let execution = self
            .engine
            .start_turn(request)
            .await
            .map_err(core_failure)?;
        let abort = AbortOnDrop((!native).then(|| execution.abort_handle()));
        let session_id = execution.session_id;
        let completion = execution.completion_signal();
        Ok(Turn {
            execution,
            completion,
            abort,
            session_id,
        })
    }
}

impl Turn {
    pub(crate) fn abort_handle(&self) -> AbortHandle {
        self.abort.0.as_ref().expect("turn is active").clone()
    }

    pub(crate) fn events(self) -> impl Stream<Item = Result<Event, ApiError>> + Send {
        stream::unfold(Some((self, false)), |state| async move {
            let (mut turn, mut completed) = state?;
            let submission_id = turn.execution.submission_id;
            loop {
                let event = if completed {
                    turn.execution.events().next().await
                } else {
                    tokio::select! {
                        biased;
                        event = turn.execution.events().next() => event,
                        result = turn.completion.wait() => {
                            if result.is_err() {
                                tracing::debug!(submission_id = %submission_id, "engine turn completion failed; draining its terminal event");
                            }
                            completed = true;
                            continue;
                        }
                    }
                };
                let Some(event) = event else {
                    return Some((Err(ApiError::internal()), None));
                };
                let mut event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        return Some((Err(core_failure(error)), None));
                    }
                };
                if event.id != submission_id {
                    continue;
                }
                let terminal = matches!(
                    event.msg,
                    EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) | EventMsg::Error(_)
                );
                if terminal {
                    turn.abort.0 = None;
                    if let Err(error) = turn.execution.wait().await {
                        tracing::error!(%error, submission_id = %submission_id, "engine turn cleanup failed");
                    }
                    if let EventMsg::Error(error) = &mut event.msg {
                        tracing::warn!(submission_id = %event.id, session_id = %event.session_id, "agent turn failed");
                        error.message = "agent turn failed".into();
                    }
                    return Some((Ok(event), None));
                }
                return Some((Ok(event), Some((turn, completed))));
            }
        })
    }
}

fn core_failure(error: tapestry_core::CoreError) -> ApiError {
    match error {
        tapestry_core::CoreError::TurnInProgress | tapestry_core::CoreError::DuplicateTask => {
            ApiError {
                status: axum::http::StatusCode::CONFLICT,
                message: error.to_string(),
            }
        }
        tapestry_core::CoreError::InvalidInput(message) => ApiError::bad_request(message),
        error => {
            tracing::error!(%error, "agent event transport failed");
            ApiError::internal()
        }
    }
}
