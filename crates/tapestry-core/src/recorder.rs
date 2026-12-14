//! The only write path of a session: append an event, then project it.

use std::sync::Arc;

use tapestry_protocol::{ConversationItem, Event, EventMsg, SessionId, SubmissionId, TurnId};

use crate::clock::Clock;
use crate::error::CoreError;
use crate::projection::ConversationProjection;
use crate::store::store_trait::{EventStore, NewEvent, SessionLease};
use crate::telemetry::TurnTrace;

/// Records a session's events and keeps its history projection current.
///
/// Events are stamped with the current submission and turn, which the owner
/// sets with [`Recorder::begin_submission`] and [`Recorder::set_turn`].
pub struct Recorder {
    store: Arc<dyn EventStore>,
    clock: Arc<dyn Clock>,
    session_id: SessionId,
    projection: ConversationProjection,
    submission_id: SubmissionId,
    turn_id: Option<TurnId>,
    trace: Option<TurnTrace>,
    lease: Option<SessionLease>,
}

impl Recorder {
    pub fn new(store: Arc<dyn EventStore>, clock: Arc<dyn Clock>, session_id: SessionId) -> Self {
        Self::with_projection(store, clock, session_id, ConversationProjection::new())
    }

    /// Continue from an existing projection, e.g. one folded from the log.
    pub fn with_projection(
        store: Arc<dyn EventStore>,
        clock: Arc<dyn Clock>,
        session_id: SessionId,
        projection: ConversationProjection,
    ) -> Self {
        Self {
            store,
            clock,
            session_id,
            projection,
            submission_id: SubmissionId::new(),
            turn_id: None,
            trace: None,
            lease: None,
        }
    }

    pub(crate) fn set_lease(&mut self, lease: Option<SessionLease>) {
        self.lease = lease;
    }

    #[cfg(test)]
    pub(crate) fn managed(&self) -> bool {
        self.lease.is_some()
    }

    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Stamp later events with `id` and no turn.
    pub fn begin_submission(&mut self, id: SubmissionId) {
        self.submission_id = id;
        self.turn_id = None;
    }

    pub fn set_turn(&mut self, turn_id: Option<TurnId>) {
        self.turn_id = turn_id;
    }

    pub fn turn_id(&self) -> Option<TurnId> {
        self.turn_id
    }

    pub(crate) fn start_trace(&mut self, turn_id: TurnId) {
        self.trace = Some(TurnTrace::new(self.session_id, turn_id, self.submission_id));
    }

    pub(crate) fn trace_mut(&mut self) -> Option<&mut TurnTrace> {
        self.trace.as_mut()
    }

    pub(crate) fn take_trace(&mut self) -> Option<TurnTrace> {
        self.trace.take()
    }

    pub fn messages(&self) -> Vec<ConversationItem> {
        self.projection.messages()
    }

    pub(crate) fn event_store(&self) -> &Arc<dyn EventStore> {
        &self.store
    }

    /// Read an immutable snapshot of the session's complete event log.
    pub async fn events(&self) -> Result<Vec<Event>, CoreError> {
        self.store.read_after(self.session_id, 0).await
    }

    /// Read only the model window after the latest persisted checkpoint.
    pub async fn model_events(&self) -> Result<Vec<Event>, CoreError> {
        let mut events = self
            .store
            .read_after(
                self.session_id,
                self.projection.retained_from.saturating_sub(1),
            )
            .await?;
        if let Some(latest) = events
            .iter()
            .rposition(|event| matches!(event.msg, EventMsg::HistoryCompacted(_)))
        {
            let position = events[latest].log_position;
            events.retain(|event| {
                !matches!(event.msg, EventMsg::HistoryCompacted(_))
                    || event.log_position == position
            });
        }
        Ok(events)
    }

    pub fn projection(&self) -> &ConversationProjection {
        &self.projection
    }

    /// Append `msg` to the store and apply it to the history projection. On
    /// failure nothing is projected.
    pub async fn record(&mut self, msg: EventMsg) -> Result<Event, CoreError> {
        let event = self
            .store
            .append_leased(
                self.session_id,
                NewEvent {
                    id: self.submission_id,
                    turn_id: self.turn_id,
                    timestamp_ms: self.clock.unix_millis(),
                    msg,
                },
                self.lease.clone(),
            )
            .await?;
        self.projection.apply(&event);
        if let Some(trace) = self.trace_mut() {
            trace.observe(&event.msg);
        }
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use tapestry_protocol::{UserMessageEvent, WarningEvent};

    use super::*;
    use crate::clock::FixedClock;
    use crate::store::InMemoryEventStore;

    #[tokio::test]
    async fn record_stamps_envelope_and_projects() {
        let store = Arc::new(InMemoryEventStore::new());
        let clock = Arc::new(FixedClock::new("2026-11-05", "UTC"));
        clock.set_unix_millis(42);
        let session = SessionId::new();
        let mut recorder = Recorder::new(store.clone(), clock, session);

        let sid = SubmissionId::new();
        let turn = TurnId::new();
        recorder.begin_submission(sid);
        recorder.set_turn(Some(turn));
        let event = recorder
            .record(EventMsg::UserMessage(UserMessageEvent {
                name: None,
                content: "hi".into(),
            }))
            .await
            .unwrap();
        assert_eq!(
            (
                event.id,
                event.log_position,
                event.session_id,
                event.turn_id
            ),
            (sid, 1, session, Some(turn))
        );
        assert_eq!(event.timestamp_ms, 42);
        assert_eq!(recorder.messages(), [ConversationItem::user(None, "hi")]);

        recorder.begin_submission(SubmissionId::new());
        let event = recorder
            .record(EventMsg::Warning(WarningEvent {
                message: "x".into(),
            }))
            .await
            .unwrap();
        assert_eq!(event.turn_id, None);
        assert_eq!(event.log_position, 2);
        assert_eq!(store.read_after(session, 0).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn events_returns_an_immutable_complete_snapshot() {
        let store = Arc::new(InMemoryEventStore::new());
        let mut recorder = Recorder::new(
            store.clone(),
            Arc::new(FixedClock::new("2026-11-05", "UTC")),
            SessionId::new(),
        );
        recorder
            .record(EventMsg::Warning(WarningEvent {
                message: "first".into(),
            }))
            .await
            .unwrap();
        let snapshot = recorder.events().await.unwrap();
        recorder
            .record(EventMsg::Warning(WarningEvent {
                message: "second".into(),
            }))
            .await
            .unwrap();

        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].log_position, 1);
        assert_eq!(recorder.events().await.unwrap().len(), 2);
    }
}
