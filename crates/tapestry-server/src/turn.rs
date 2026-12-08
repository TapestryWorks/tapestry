use std::sync::Arc;

use futures_util::{stream, Stream};
use tapestry_core::{CoreError, EventStore, EventSubscription, InMemoryEventStore, TapestryThread};
use tapestry_protocol::{Command, Event, EventMsg, SubmissionId, ThreadId, ThreadSettings};
use tokio::task::{AbortHandle, JoinError, JoinHandle};

use crate::{ApiError, ServerState};

pub(crate) struct Turn {
    events: EventSubscription,
    submission: SubmissionId,
    pub(crate) thread_id: ThreadId,
    abort: AbortOnDrop,
    worker: JoinHandle<Result<(), JoinError>>,
    // The in-memory subscription holds a weak reference. Keep the final events
    // readable even when the worker has already finished.
    store: Arc<dyn EventStore>,
    cursor: u64,
    tail: Option<std::vec::IntoIter<Event>>,
    native: bool,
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
        let store = Arc::new(InMemoryEventStore::new());
        let builder = self.engine.thread_builder(None).map_err(core_failure)?;
        let (thread, handle) = builder.event_store(store.clone()).spawn();
        self.submit_turn(thread, handle, command, 0, store, false)
            .await
    }

    pub(crate) async fn start_native(
        &self,
        command: Command,
        session: Option<ThreadId>,
        principal: Option<String>,
    ) -> Result<Turn, ApiError> {
        let Command::StartTurn { turn_id, .. } = &command else {
            return Err(ApiError::bad_request("expected a start_turn command"));
        };
        // Encode the tuple unambiguously, including anonymous vs authenticated.
        let namespace = serde_json::to_string(&("native", &self.agent_id, principal))
            .map_err(|_| ApiError::internal())?;
        let store: Arc<dyn EventStore> = Arc::new(tapestry_core::NamespacedEventStore::new(
            self.store.clone(),
            &namespace,
        ));
        let builder = self.engine.thread_builder(None).map_err(core_failure)?;
        let (thread, handle, cursor) = builder
            .event_store(store.clone())
            .prepare_session(session, *turn_id)
            .await
            .map_err(core_failure)?;
        self.submit_turn(thread, handle, command, cursor, store, true)
            .await
    }

    async fn submit_turn(
        &self,
        thread: TapestryThread,
        handle: tapestry_core::ThreadHandle,
        command: Command,
        cursor: u64,
        store: Arc<dyn EventStore>,
        native: bool,
    ) -> Result<Turn, ApiError> {
        // A native session is durable work, independent of the SSE connection.
        // A2A preserves its existing cancellation semantics.
        let abort = AbortOnDrop((!native).then(|| thread.abort_handle()));
        let thread_id = thread.thread_id();
        let events = handle.subscribe(cursor).await.map_err(core_failure)?;
        // Deployment configuration (model, system prompt, ...) now lives in
        // the engine's `EngineConfig.defaults`; an empty settings update only
        // completes the thread's configuration gate.
        handle
            .submit(Command::UpdateSettings {
                settings: ThreadSettings::default(),
            })
            .await
            .map_err(core_failure)?;
        let submission = handle.submit(command).await.map_err(core_failure)?;
        drop(handle);
        let worker = tokio::spawn(thread.join());
        Ok(Turn {
            events,
            submission,
            thread_id,
            abort,
            worker,
            store,
            cursor,
            tail: None,
            native,
        })
    }
}

impl Turn {
    pub(crate) fn abort_handle(&self) -> AbortHandle {
        self.abort.0.as_ref().expect("turn is active").clone()
    }

    pub(crate) fn events(self) -> impl Stream<Item = Result<Event, ApiError>> + Send {
        stream::unfold(Some(self), |turn| async move {
            let mut turn = turn?;
            let result = turn.next().await;
            let terminal = result.as_ref().is_ok_and(|event| {
                matches!(
                    event.msg,
                    EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) | EventMsg::Error(_)
                )
            });
            if terminal {
                turn.abort.0 = None;
                // Do not expose completion until the native worker has released
                // its execution lease. A tail replay already joined the worker.
                if turn.native && turn.tail.is_none() {
                    let _ = (&mut turn.worker).await;
                }
            }
            let done = terminal || result.is_err();
            Some((result, (!done).then_some(turn)))
        })
    }

    async fn next(&mut self) -> Result<Event, ApiError> {
        loop {
            // Prefer already-recorded events over a simultaneous worker exit.
            let event = if let Some(tail) = &mut self.tail {
                tail.next().map(Ok)
            } else {
                tokio::select! {
                    biased;
                    event = self.events.next() => event,
                    outcome = &mut self.worker => {
                        if matches!(&outcome, Ok(Ok(()))) {
                            self.tail = Some(self.store.read_after(self.thread_id, self.cursor).await.map_err(core_failure)?.into_iter());
                            continue;
                        }
                        if !matches!(&outcome, Ok(Err(error)) if error.is_cancelled()) {
                            tracing::error!(?outcome, submission_id = %self.submission, "agent worker exited without a terminal event");
                        }
                        return Err(ApiError::internal());
                    }
                }
            };
            let mut event = event
                .ok_or_else(ApiError::internal)?
                .map_err(core_failure)?;
            self.cursor = event.log_position;
            if event.id == self.submission {
                if let EventMsg::Error(error) = &mut event.msg {
                    tracing::warn!(submission_id = %event.id, thread_id = %event.thread_id, "agent turn failed");
                    error.message = "agent turn failed".into();
                }
                return Ok(event);
            }
        }
    }
}

fn core_failure(error: CoreError) -> ApiError {
    match error {
        CoreError::TurnInProgress | CoreError::DuplicateTask => ApiError {
            status: axum::http::StatusCode::CONFLICT,
            message: error.to_string(),
        },
        CoreError::InvalidInput(message) => ApiError::bad_request(message),
        error => {
            tracing::error!(%error, "agent event transport failed");
            ApiError::internal()
        }
    }
}
