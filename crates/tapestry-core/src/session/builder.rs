use std::sync::Arc;

use tapestry_protocol::{Command, SessionId, SubmissionId, TurnId};
use tokio::sync::mpsc;

use crate::clock::{Clock, SystemClock};
use crate::engine::AgentEngine;
use crate::error::CoreError;
use crate::projection::ConversationProjection;
use crate::recorder::Recorder;
use crate::session::restore;
use crate::session::worker::{self, Backend};
use crate::session::{SessionHandle, TapestrySession};
use crate::store::store_trait::{EventStore, SessionLease};
use crate::store::{InMemoryEventStore, NamespacedEventStore};

/// Configures and starts a [`TapestrySession`]. Every session runs its turns
/// through an [`AgentEngine`]; skills, history recall, tracing, middleware and
/// agent implementations are configured on [`crate::AgentEngineBuilder`].
pub struct SessionBuilder {
    clock: Arc<dyn Clock>,
    store: Arc<dyn EventStore>,
    pub(super) namespace: Option<String>,
    engine: Arc<AgentEngine>,
    profile: Option<String>,
}

impl SessionBuilder {
    /// Build a session that resolves its configuration and resources from
    /// `engine` every turn, optionally scoped to one named profile. Used by
    /// [`AgentEngine::session_builder`], which has already validated the
    /// profile exists.
    pub(crate) fn from_engine(engine: Arc<AgentEngine>, profile: Option<String>) -> Self {
        SessionBuilder {
            clock: Arc::new(SystemClock),
            store: Arc::new(InMemoryEventStore::new()),
            namespace: None,
            engine,
            profile,
        }
    }

    /// Restore a session before submitting a turn. Share the event store across calls.
    pub async fn start_session(
        self,
        session_id: Option<SessionId>,
        task_id: Option<TurnId>,
        settings: tapestry_protocol::SessionSettings,
        content: String,
        name: Option<String>,
    ) -> Result<(TapestrySession, SessionHandle, SubmissionId), CoreError> {
        let (session, handle, _) = self.prepare_session(session_id, task_id).await?;
        handle.submit(Command::UpdateSettings { settings }).await?;
        let submission = handle
            .submit(Command::StartTurn {
                content,
                name,
                turn_id: task_id,
            })
            .await?;
        Ok((session, handle, submission))
    }

    /// Prepare one managed session under an execution lease, before submitting
    /// commands. Returns the last persisted position for a live-only subscription.
    pub async fn prepare_session(
        mut self,
        session_id: Option<SessionId>,
        task_id: Option<TurnId>,
    ) -> Result<(TapestrySession, SessionHandle, u64), CoreError> {
        self.apply_namespace();
        let prepared = restore::prepare(self.store.as_ref(), session_id, task_id).await?;
        let cursor = prepared.history.cursor;
        let (session, handle) = self.start(
            prepared.id,
            prepared.history.projection,
            Some(prepared.lease),
        );
        Ok((session, handle, cursor))
    }

    fn apply_namespace(&mut self) {
        if let Some(namespace) = self.namespace.take() {
            self.store = Arc::new(NamespacedEventStore::new(self.store.clone(), &namespace));
        }
    }

    /// Stable, caller-controlled agent/tenant namespace. Use a distinct name
    /// for each agent sharing a backend. Managed sessions preserve public IDs.
    pub fn agent_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Where the session's events are stored; defaults to [`InMemoryEventStore`].
    pub fn event_store(mut self, store: Arc<dyn EventStore>) -> Self {
        self.store = store;
        self
    }

    /// Start a new session. Must be called within a Tokio runtime.
    pub fn spawn(mut self) -> (TapestrySession, SessionHandle) {
        self.apply_namespace();
        self.start(SessionId::new(), ConversationProjection::new(), None)
    }

    /// Continue an existing session from its event log: history is folded from
    /// the log and new events continue their log positions. Settings are not
    /// stored in the log, so the resumed session is unconfigured until
    /// `UpdateSettings`. This low-level API requires caller-side exclusivity;
    /// use `prepare_session` or `start_session` for managed execution.
    pub async fn resume(
        mut self,
        session_id: SessionId,
    ) -> Result<(TapestrySession, SessionHandle), CoreError> {
        self.apply_namespace();
        let history = restore::replay(self.store.as_ref(), session_id).await?;
        Ok(self.start(session_id, history.projection, None))
    }

    fn start(
        self,
        session_id: SessionId,
        projection: ConversationProjection,
        lease: Option<SessionLease>,
    ) -> (TapestrySession, SessionHandle) {
        let (submission_tx, submission_rx) = mpsc::channel(worker::DEFAULT_CHANNEL_CAPACITY);
        let handle = SessionHandle {
            session_id,
            submission_tx,
            store: self.store.clone(),
        };
        let mut recorder =
            Recorder::with_projection(self.store, self.clock.clone(), session_id, projection);
        recorder.set_lease(lease);
        let backend = Backend {
            engine: self.engine,
            profile: self.profile,
            clock: self.clock,
        };
        let worker = tokio::spawn(worker::run_session_loop(submission_rx, recorder, backend));

        let session = TapestrySession {
            session_id,
            handle: handle.clone(),
            worker,
        };
        (session, handle)
    }
}
