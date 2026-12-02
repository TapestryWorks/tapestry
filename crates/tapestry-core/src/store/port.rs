//! Application-owned contract for the append-only event log.

use std::sync::Arc;

use async_trait::async_trait;
use tapestry_protocol::{Event, EventMsg, SubmissionId, ThreadId, TurnId};

use crate::error::CoreError;

/// An owned execution lease. Clones keep it alive through in-flight writes.
#[derive(Clone)]
pub struct SessionLease {
    _guard: Arc<dyn Send + Sync>,
}

impl SessionLease {
    pub fn new(guard: impl Send + Sync + 'static) -> Self {
        Self {
            _guard: Arc::new(guard),
        }
    }
}

pub(super) fn process_lease(thread: ThreadId) -> Result<SessionLease, CoreError> {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static ACTIVE: OnceLock<Mutex<HashSet<ThreadId>>> = OnceLock::new();
    struct Guard(ThreadId);
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(active) = ACTIVE.get() {
                if let Ok(mut active) = active.lock() {
                    active.remove(&self.0);
                }
            }
        }
    }
    let mut active = ACTIVE
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| CoreError::EventStore("session lease lock poisoned".into()))?;
    if !active.insert(thread) {
        return Err(CoreError::TurnInProgress);
    }
    Ok(SessionLease::new(Guard(thread)))
}

/// An event before the store assigns its position in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent {
    pub id: SubmissionId,
    pub turn_id: Option<TurnId>,
    pub timestamp_ms: u64,
    pub msg: EventMsg,
}

/// Append-only, per-thread event log. Persistent backends must allocate positions
/// and commit events atomically, including when multiple writers share a log.
#[async_trait]
pub trait EventStore: Send + Sync {
    /// Acquire exclusive managed execution for a session. Remote backends must
    /// override this with a cross-process lease and keep it alive during writes.
    async fn acquire_session(&self, thread: ThreadId) -> Result<SessionLease, CoreError> {
        process_lease(thread)
    }

    /// Persistent backends with detached writes must retain the lease until the
    /// write has actually finished, even if the calling future is cancelled.
    async fn append_leased(
        &self,
        thread: ThreadId,
        event: NewEvent,
        lease: Option<SessionLease>,
    ) -> Result<Event, CoreError> {
        let _lease = lease;
        self.append(thread, event).await
    }

    /// Append `event`, assigning the next log position (starting at 1) of `thread`.
    async fn append(&self, thread: ThreadId, event: NewEvent) -> Result<Event, CoreError>;

    /// Stored events of `thread` with `log_position > after_log_position`, in order.
    async fn read_after(
        &self,
        thread: ThreadId,
        after_log_position: u64,
    ) -> Result<Vec<Event>, CoreError>;

    /// Up to `limit` events before the exclusive cursor, newest first.
    ///
    /// Persistent backends can override this default to page through an index.
    async fn read_before(
        &self,
        thread: ThreadId,
        before_log_position: u64,
        limit: usize,
    ) -> Result<Vec<Event>, CoreError> {
        Ok(self
            .read_after(thread, 0)
            .await?
            .into_iter()
            .rev()
            .skip_while(|event| event.log_position >= before_log_position)
            .take(limit)
            .collect())
    }

    /// Replay events with `log_position > after_log_position`, then follow newly appended ones.
    async fn subscribe(
        &self,
        thread: ThreadId,
        after_log_position: u64,
    ) -> Result<EventSubscription, CoreError>;
}

/// Backend-specific source behind an [`EventSubscription`].
#[async_trait]
pub trait SubscriptionSource: Send {
    /// Next event in log-position order; `None` once the log can no longer grow.
    async fn next(&mut self) -> Option<Result<Event, CoreError>>;
}

/// One subscriber's ordered view of a thread's event log.
pub struct EventSubscription {
    source: Box<dyn SubscriptionSource>,
}

impl EventSubscription {
    pub fn new(source: impl SubscriptionSource + 'static) -> Self {
        Self {
            source: Box::new(source),
        }
    }

    pub async fn next(&mut self) -> Option<Result<Event, CoreError>> {
        self.source.next().await
    }

    /// Read until the terminal event (`TurnComplete`, `TurnAborted`, `Error`
    /// or `SessionConfigured`) of `submission_id`. The result may include
    /// events of other submissions; correlate them with `Event.id`.
    pub async fn collect_events_for(
        &mut self,
        submission_id: SubmissionId,
    ) -> Result<Vec<Event>, CoreError> {
        let mut events = Vec::new();
        while let Some(event) = self.next().await {
            let event = event?;
            let done = event.id == submission_id
                && matches!(
                    event.msg,
                    EventMsg::TurnComplete(_)
                        | EventMsg::TurnAborted(_)
                        | EventMsg::Error(_)
                        | EventMsg::SessionConfigured(_)
                );
            events.push(event);
            if done {
                break;
            }
        }
        Ok(events)
    }
}
