use std::sync::Arc;

use futures_util::{stream, Stream};
use tapestry_core::{CoreError, EventStore, EventSubscription, InMemoryEventStore, TapestryThread};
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
    store: Arc<dyn EventStore>,
    cursor: u64,
    tail: Option<std::vec::IntoIter<Event>>,
    _lease: Option<SessionLease>,
}

struct AbortOnDrop(Option<AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = &self.0 {
            abort.abort();
        }
    }
}

struct SessionLease {
    active: Arc<std::sync::Mutex<std::collections::HashSet<ThreadId>>>,
    id: ThreadId,
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        self.active.lock().unwrap().remove(&self.id);
    }
}

impl ServerState {
    pub(crate) async fn start(&self, command: Command) -> Result<Turn, ApiError> {
        self.start_with(command, None, Arc::new(InMemoryEventStore::new()), false)
            .await
    }

    pub(crate) async fn start_native(
        &self,
        command: Command,
        session: Option<ThreadId>,
    ) -> Result<Turn, ApiError> {
        self.start_with(command, session, self.store.clone(), true)
            .await
    }

    async fn start_with(
        &self,
        command: Command,
        session: Option<ThreadId>,
        store: Arc<dyn EventStore>,
        native: bool,
    ) -> Result<Turn, ApiError> {
        let builder = TapestryThread::builder(self.model.clone(), self.tools.clone())
            .event_store(store.clone());
        let acquire = |id| {
            if !self.active.lock().unwrap().insert(id) {
                return Err(ApiError {
                    status: axum::http::StatusCode::CONFLICT,
                    message: "session already has an active turn".into(),
                });
            }
            Ok(SessionLease {
                active: self.active.clone(),
                id,
            })
        };
        let (thread, handle, lease, cursor) = match session {
            Some(id) => {
                let lease = acquire(id)?;
                let cursor = store
                    .read_before(id, u64::MAX, 1)
                    .await
                    .map_err(core_failure)?
                    .first()
                    .map_or(0, |e| e.log_position);
                let (thread, handle) = builder.resume(id).await.map_err(core_failure)?;
                (thread, handle, Some(lease), cursor)
            }
            None => {
                let (thread, handle) = builder.spawn();
                let lease = native.then(|| acquire(thread.thread_id())).transpose()?;
                (thread, handle, lease, 0)
            }
        };
        let abort = AbortOnDrop(Some(thread.abort_handle()));
        let thread_id = thread.thread_id();
        let events = handle.subscribe(cursor).await.map_err(core_failure)?;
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
            store,
            cursor,
            tail: None,
            _lease: lease,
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
    tracing::error!(%error, "agent event transport failed");
    ApiError::internal()
}
