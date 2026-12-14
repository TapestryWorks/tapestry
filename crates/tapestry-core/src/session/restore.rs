//! Session preparation and replay policy, independent of worker startup.

use tapestry_protocol::{Event, TurnId};

use crate::error::CoreError;
use crate::projection::ConversationProjection;
#[cfg(test)]
use crate::store::store_trait::{EventStore, SessionLease};
#[cfg(test)]
use tapestry_protocol::SessionId;

#[cfg(test)]
pub(crate) struct PreparedSession {
    pub(crate) id: SessionId,
    pub(crate) history: SessionHistory,
    pub(crate) lease: SessionLease,
}

#[cfg(test)]
pub(crate) async fn prepare(
    store: &dyn EventStore,
    session_id: Option<SessionId>,
    task_id: Option<TurnId>,
) -> Result<PreparedSession, CoreError> {
    if session_id.is_none() && task_id.is_some() {
        return Err(CoreError::InvalidInput(
            "task_id requires session_id".into(),
        ));
    }
    let id = session_id.unwrap_or_default();
    // Acquire before replay: checking for a duplicate without the lease would
    // race another worker starting a managed turn on the same history.
    let lease = store.acquire_session(id).await?;
    let history = match session_id {
        Some(_) => {
            let events = store.read_after(id, 0).await?;
            if let Some(task) = task_id {
                ensure_task_is_new(&events, task)?;
            }
            SessionHistory::from_events(&events)
        }
        None => SessionHistory::default(),
    };
    Ok(PreparedSession { id, history, lease })
}

#[derive(Default)]
pub(crate) struct SessionHistory {
    pub(crate) projection: ConversationProjection,
    pub(crate) cursor: u64,
}

impl SessionHistory {
    pub(crate) fn from_events(events: &[Event]) -> Self {
        Self {
            projection: ConversationProjection::fold(events),
            cursor: events.last().map_or(0, |event| event.log_position),
        }
    }
}

/// Restore history for a low-level resume, where the caller owns exclusivity.
#[cfg(test)]
pub(crate) async fn replay(
    store: &dyn EventStore,
    id: SessionId,
) -> Result<SessionHistory, CoreError> {
    let events = store.read_after(id, 0).await?;
    Ok(SessionHistory::from_events(&events))
}

pub(crate) fn ensure_task_is_new(events: &[Event], id: TurnId) -> Result<(), CoreError> {
    if events.iter().any(|event| event.turn_id == Some(id)) {
        return Err(CoreError::DuplicateTask);
    }
    Ok(())
}
