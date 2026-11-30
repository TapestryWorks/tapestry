use std::sync::Arc;

use futures_util::{stream, Stream};
use tapestry_core::{CoreError, EventSubscription, InMemoryEventStore, TapestryThread};
use tapestry_protocol::{Command, Event, EventMsg, SubmissionId, ThreadId};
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
    _store: Arc<InMemoryEventStore>,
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
        let (thread, handle) = TapestryThread::builder(self.model.clone(), self.tools.clone())
            .event_store(store.clone())
            .spawn();
        let abort = AbortOnDrop(Some(thread.abort_handle()));
        let thread_id = thread.thread_id();
        let events = handle.subscribe(0).await.map_err(core_failure)?;
        handle
            .submit(Command::UpdateSettings {
                settings: self.config.settings.clone(),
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
            _store: store,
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
            }
            let done = terminal || result.is_err();
            Some((result, (!done).then_some(turn)))
        })
    }

    async fn next(&mut self) -> Result<Event, ApiError> {
        loop {
            // Prefer already-recorded events over a simultaneous worker exit.
            let event = tokio::select! {
                biased;
                event = self.events.next() => event,
                outcome = &mut self.worker => {
                    if !matches!(&outcome, Ok(Err(error)) if error.is_cancelled()) {
                        tracing::error!(?outcome, submission_id = %self.submission, "agent worker exited without a terminal event");
                    }
                    return Err(ApiError::internal());
                }
            };
            let mut event = event
                .ok_or_else(ApiError::internal)?
                .map_err(core_failure)?;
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
    tracing::error!(%error, "agent event transport failed");
    ApiError::internal()
}
