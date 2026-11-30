use std::sync::Arc;

use futures_util::{stream, Stream};
use tapestry_core::{CoreError, EventSubscription, InMemoryEventStore, TapestryThread};
use tapestry_protocol::{Command, Event, EventMsg, SubmissionId};
use tokio::task::{JoinError, JoinHandle};

use crate::{ApiError, ServerState};

pub(crate) struct Turn {
    events: EventSubscription,
    submission: SubmissionId,
    worker: JoinHandle<Result<(), JoinError>>,
    // The in-memory subscription holds a weak reference. Keep the final events
    // readable even when the worker has already finished.
    _store: Arc<InMemoryEventStore>,
}

impl ServerState {
    pub(crate) async fn start(&self, command: Command) -> Result<Turn, ApiError> {
        let store = Arc::new(InMemoryEventStore::new());
        let (thread, handle) = TapestryThread::builder(self.model.clone(), self.tools.clone())
            .event_store(store.clone())
            .spawn();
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
            worker,
            _store: store,
        })
    }
}

impl Turn {
    pub(crate) fn events(self) -> impl Stream<Item = Result<Event, ApiError>> + Send {
        stream::unfold(Some(self), |turn| async move {
            let mut turn = turn?;
            let result = turn.next().await;
            let done = match &result {
                Ok(event) => matches!(
                    event.msg,
                    EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) | EventMsg::Error(_)
                ),
                Err(_) => true,
            };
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
                    tracing::error!(?outcome, "agent worker exited without a terminal event");
                    return Err(ApiError::internal());
                }
            };
            let event = event
                .ok_or_else(ApiError::internal)?
                .map_err(core_failure)?;
            if event.id == self.submission {
                return Ok(event);
            }
        }
    }
}

fn core_failure(error: CoreError) -> ApiError {
    tracing::error!(%error, "agent event transport failed");
    ApiError::internal()
}
