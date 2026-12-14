use std::sync::Arc;

use tapestry_protocol::{Command, SessionId, Submission, SubmissionId};
use tokio::sync::mpsc;

use crate::error::CoreError;
use crate::store::store_trait::{EventStore, EventSubscription};

/// Handle for submitting commands to a session and subscribing to its events.
#[derive(Clone)]
pub struct SessionHandle {
    pub(super) session_id: SessionId,
    pub(super) submission_tx: mpsc::Sender<Submission>,
    pub(super) store: Arc<dyn EventStore>,
}

impl SessionHandle {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub async fn submit(&self, command: Command) -> Result<SubmissionId, CoreError> {
        let submission = Submission::new(command);
        let id = submission.id;
        self.submission_tx
            .send(submission)
            .await
            .map_err(|_| CoreError::ChannelClosed)?;
        Ok(id)
    }

    /// Follow the session's event log from just after `after_log_position` (0 = from the
    /// start). Every subscription has its own cursor and sees every event.
    pub async fn subscribe(&self, after_log_position: u64) -> Result<EventSubscription, CoreError> {
        self.store
            .subscribe(self.session_id, after_log_position)
            .await
    }
}
