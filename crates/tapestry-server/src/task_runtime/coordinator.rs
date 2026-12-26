//! Single-owner task coordinator over the existing engine execution boundary.

use std::{collections::HashMap, sync::Arc};

use tapestry_core::{AgentEngine, EngineExecution, EventStore, NamespacedEventStore, TurnRequest};
use tapestry_protocol::{EventMsg, SessionSettings};
use tokio::{sync::Mutex, task::AbortHandle};

use super::{
    AdmissionResult, TaskAdmission, TaskAdmissionStore, TaskFingerprint, TaskKey, TaskRecord,
    TaskSignal, TaskStoreError,
};

/// Trusted request, not a wire type. The namespace and non-secret deployment
/// revision must come from the host, never an asserted client identity.
pub struct CoordinatedTaskRequest {
    pub key: TaskKey,
    pub content: String,
    pub name: Option<String>,
    pub profile: Option<String>,
    pub settings: SessionSettings,
    pub config_revision: String,
}

impl CoordinatedTaskRequest {
    fn admission(&self) -> Result<TaskAdmission, TaskStoreError> {
        if self.content.trim().is_empty()
            || self.key.namespace.trim().is_empty()
            || self.config_revision.trim().is_empty()
            || self
                .name
                .as_ref()
                .is_some_and(|name| name.trim().is_empty() || name.contains(['\r', '\n']))
        {
            return Err(TaskStoreError::InvalidAdmission);
        }
        let canonical = serde_json::to_vec(&(
            &self.content,
            &self.name,
            &self.profile,
            &self.settings,
            &self.config_revision,
        ))
        .map_err(|_| TaskStoreError::InvalidAdmission)?;
        Ok(TaskAdmission {
            key: self.key.clone(),
            fingerprint: TaskFingerprint::from_canonical_bytes(&canonical),
            config_revision: self.config_revision.clone(),
        })
    }
}

/// Opt-in coordinator for a single trusted owner of one admission/event-store
/// pair. Share this Arc across callers; never instantiate competing owners.
/// It does not replace the engine's lease or provide a distributed lease.
///
/// Only first admission may dispatch. Running represents a durable dispatch
/// claim, not proof a worker started. Unknown outcomes are never retried.
pub struct TaskCoordinator {
    engine: Arc<AgentEngine>,
    admissions: Arc<dyn TaskAdmissionStore>,
    events: Arc<dyn EventStore>,
    active: Mutex<HashMap<TaskKey, AbortHandle>>,
}

impl TaskCoordinator {
    pub fn new(
        engine: Arc<AgentEngine>,
        admissions: Arc<dyn TaskAdmissionStore>,
        events: Arc<dyn EventStore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            engine,
            admissions,
            events,
            active: Mutex::new(HashMap::new()),
        })
    }

    /// A disconnected/dropped caller cannot interrupt the admission-to-dispatch
    /// sequence. Repeated identical requests only observe the stored record.
    pub async fn start(
        self: &Arc<Self>,
        request: CoordinatedTaskRequest,
    ) -> Result<TaskRecord, TaskStoreError> {
        let owner = self.clone();
        tokio::spawn(async move { owner.dispatch(request).await })
            .await
            .map_err(|_| TaskStoreError::Unavailable)?
    }

    async fn dispatch(
        self: Arc<Self>,
        request: CoordinatedTaskRequest,
    ) -> Result<TaskRecord, TaskStoreError> {
        let admission = request.admission()?;
        let key = admission.key.clone();
        let mut active = self.active.lock().await;
        let record = match self.admissions.admit(admission).await? {
            AdmissionResult::Existing(record) => return Ok(record),
            AdmissionResult::Created(record) => record,
        };
        let claimed = self
            .admissions
            .transition(&key, record.revision, TaskSignal::Started)
            .await?;
        let mut turn = TurnRequest::new(request.content, self.events.clone());
        turn.session_id = Some(key.session_id);
        turn.turn_id = Some(key.turn_id);
        turn.namespace = Some(key.namespace.clone());
        turn.profile = request.profile;
        turn.settings = request.settings;
        turn.name = request.name;
        // Internal only: external cancellation and recovery need explicit
        // backend capability negotiation before being admitted here.
        match self.engine.start_internal_turn(turn).await {
            Ok(execution) => {
                active.insert(key.clone(), execution.abort_handle());
                let owner = self.clone();
                tokio::spawn(async move { owner.finish(key, execution).await });
                Ok(claimed)
            }
            Err(_) => {
                // A failed start may already have written configuration
                // evidence; never infer that redispatch is safe.
                self.admissions
                    .transition(&key, claimed.revision, TaskSignal::RequireReconciliation)
                    .await
            }
        }
    }

    pub async fn status(&self, key: &TaskKey) -> Result<Option<TaskRecord>, TaskStoreError> {
        self.admissions.get(key).await
    }

    /// Persist cancel intent before signaling the active engine handle.
    /// This never synthesizes a canceled result from an abort request.
    pub async fn cancel(self: &Arc<Self>, key: &TaskKey) -> Result<TaskRecord, TaskStoreError> {
        let owner = self.clone();
        let key = key.clone();
        tokio::spawn(async move {
            let active = owner.active.lock().await;
            let record = owner
                .admissions
                .get(&key)
                .await?
                .ok_or(TaskStoreError::NotFound)?;
            if record.phase.is_terminal() {
                return Ok(record);
            }
            let pending = owner
                .admissions
                .transition(&key, record.revision, TaskSignal::RequestCancel)
                .await?;
            if let Some(handle) = active.get(&key) {
                handle.abort();
            }
            Ok(pending)
        })
        .await
        .map_err(|_| TaskStoreError::Unavailable)?
    }

    async fn finish(self: Arc<Self>, key: TaskKey, mut execution: EngineExecution) {
        // Completion includes lease-owning writes, unlike observing a
        // terminal stream frame. Read the committed journal independently
        // of any client subscription.
        let completed = execution.wait().await.is_ok();
        let store = NamespacedEventStore::new(self.events.clone(), &key.namespace);
        let signal = if completed {
            match store.read_after(key.session_id, 0).await {
                Ok(events) => {
                    let mut matching = events
                        .iter()
                        .filter(|event| event.turn_id == Some(key.turn_id));
                    let first = matching.next();
                    let valid_start = first.is_some_and(|event| {
                        event.session_id == key.session_id
                            && event.id == execution.submission_id
                            && matches!(event.msg, EventMsg::TurnStarted(_))
                    });
                    let mut terminal = None;
                    let mut valid = valid_start;
                    for event in matching {
                        if terminal.is_some()
                            || event.session_id != key.session_id
                            || event.id != execution.submission_id
                            || matches!(event.msg, EventMsg::TurnStarted(_))
                        {
                            valid = false;
                            break;
                        }
                        match &event.msg {
                            EventMsg::TurnComplete(_) => {
                                terminal = Some(TaskSignal::ConfirmCompleted);
                            }
                            EventMsg::TurnAborted(_) | EventMsg::Error(_) => {
                                terminal = Some(TaskSignal::RequireReconciliation);
                            }
                            _ => {}
                        }
                    }
                    if valid {
                        terminal.unwrap_or(TaskSignal::RequireReconciliation)
                    } else {
                        TaskSignal::RequireReconciliation
                    }
                }
                Err(_) => TaskSignal::RequireReconciliation,
            }
        } else {
            TaskSignal::RequireReconciliation
        };
        let mut active = self.active.lock().await;
        let persisted = async {
            let record = self
                .admissions
                .get(&key)
                .await?
                .ok_or(TaskStoreError::NotFound)?;
            self.admissions
                .transition(&key, record.revision, signal)
                .await
        }
        .await;
        if persisted.is_err() {
            tracing::error!("task outcome not persisted; reconciliation required");
        }
        active.remove(&key);
    }

    /// Operator/startup-only action for a non-active task of this sole owner.
    /// Acquire the engine session lease before quarantining it. This never
    /// dispatches or promotes an old journal to a proven outcome: durable
    /// event witnesses and resolved configuration validation are still needed.
    pub async fn reconcile_inactive(&self, key: &TaskKey) -> Result<TaskRecord, TaskStoreError> {
        let active = self.active.lock().await;
        if active.contains_key(key) {
            return Err(TaskStoreError::InvalidQuery);
        }
        let record = self
            .admissions
            .get(key)
            .await?
            .ok_or(TaskStoreError::NotFound)?;
        if record.phase.is_terminal() {
            return Ok(record);
        }
        let store = NamespacedEventStore::new(self.events.clone(), &key.namespace);
        let _lease = store
            .acquire_session(key.session_id)
            .await
            .map_err(|_| TaskStoreError::Unavailable)?;
        self.admissions
            .transition(key, record.revision, TaskSignal::RequireReconciliation)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use tapestry_core::{CoreError, InMemoryEventStore, Llm, MockLlm};
    use tapestry_protocol::{ModelRequest, ModelResponse, SessionId, TurnId};
    use tokio::sync::Notify;

    use super::*;
    use crate::{InMemoryTaskAdmissionStore, SqliteTaskAdmissionStore, TaskPhase};

    fn request(key: TaskKey, content: &str) -> CoordinatedTaskRequest {
        CoordinatedTaskRequest {
            key,
            content: content.into(),
            name: None,
            profile: None,
            settings: SessionSettings::default(),
            config_revision: "test-v1".into(),
        }
    }

    fn key() -> TaskKey {
        TaskKey {
            namespace: "test/alice".into(),
            session_id: SessionId::new(),
            turn_id: TurnId::new(),
        }
    }

    async fn terminal(coordinator: &TaskCoordinator, key: &TaskKey) -> TaskRecord {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let record = coordinator.status(key).await.unwrap().unwrap();
                if record.phase.is_terminal() {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }

    struct BlockedModel {
        entered: Notify,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Llm for BlockedModel {
        async fn complete(&self, _: ModelRequest) -> Result<ModelResponse, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn duplicate_dispatch_and_cancel_are_conservative() {
        let model = Arc::new(BlockedModel {
            entered: Notify::new(),
            calls: AtomicUsize::new(0),
        });
        let engine = AgentEngine::builder(model.clone()).build().await.unwrap();
        let coordinator = TaskCoordinator::new(
            engine,
            Arc::new(InMemoryTaskAdmissionStore::default()),
            Arc::new(InMemoryEventStore::new()),
        );
        let key = key();
        let (first, second) = tokio::join!(
            coordinator.start(request(key.clone(), "hello")),
            coordinator.start(request(key.clone(), "hello"))
        );
        assert_eq!(first.unwrap().phase, TaskPhase::Running);
        assert_eq!(second.unwrap().phase, TaskPhase::Running);
        model.entered.notified().await;
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            coordinator.start(request(key.clone(), "changed")).await,
            Err(TaskStoreError::Conflict)
        );
        let mut changed = request(key.clone(), "hello");
        changed.config_revision = "test-v2".into();
        assert_eq!(
            coordinator.start(changed).await,
            Err(TaskStoreError::Conflict)
        );
        assert_eq!(
            coordinator.reconcile_inactive(&key).await,
            Err(TaskStoreError::InvalidQuery)
        );
        assert_eq!(
            coordinator.cancel(&key).await.unwrap().phase,
            TaskPhase::CancelRequested
        );
        let outcome = terminal(&coordinator, &key).await;
        assert_eq!(outcome.phase, TaskPhase::ReconciliationRequired);
        assert_eq!(coordinator.cancel(&key).await.unwrap(), outcome);
        assert_eq!(
            coordinator
                .start(request(key.clone(), "hello"))
                .await
                .unwrap(),
            outcome
        );
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn completion_is_durable_and_reopen_does_not_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.db");
        let events = Arc::new(InMemoryEventStore::new());
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let store = Arc::new(
            SqliteTaskAdmissionStore::open(&path, "test-events")
                .await
                .unwrap(),
        );
        let coordinator = TaskCoordinator::new(engine.clone(), store, events.clone());
        let key = key();
        coordinator
            .start(request(key.clone(), "hello"))
            .await
            .unwrap();
        let outcome = terminal(&coordinator, &key).await;
        assert_eq!(outcome.phase, TaskPhase::Completed);
        let log = NamespacedEventStore::new(events.clone(), &key.namespace);
        let count = log.read_after(key.session_id, 0).await.unwrap().len();
        assert!(count > 0);
        drop(coordinator);
        let store = Arc::new(
            SqliteTaskAdmissionStore::open(&path, "test-events")
                .await
                .unwrap(),
        );
        let coordinator = TaskCoordinator::new(engine, store, events);
        assert_eq!(
            coordinator
                .start(request(key.clone(), "hello"))
                .await
                .unwrap(),
            outcome
        );
        assert_eq!(
            log.read_after(key.session_id, 0).await.unwrap().len(),
            count
        );
        let mut other = key;
        other.namespace = "test/bob".into();
        assert_eq!(coordinator.status(&other).await.unwrap(), None);
    }

    #[tokio::test]
    async fn existing_session_lease_blocks_dispatch() {
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let events = Arc::new(InMemoryEventStore::new());
        let key = key();
        let log = NamespacedEventStore::new(events.clone(), &key.namespace);
        let lease = log.acquire_session(key.session_id).await.unwrap();
        let coordinator = TaskCoordinator::new(
            engine,
            Arc::new(InMemoryTaskAdmissionStore::default()),
            events,
        );
        let record = coordinator
            .start(request(key.clone(), "hello"))
            .await
            .unwrap();
        assert_eq!(record.phase, TaskPhase::ReconciliationRequired);
        drop(lease);
        assert_eq!(
            coordinator
                .start(request(key.clone(), "hello"))
                .await
                .unwrap(),
            record
        );
        assert!(log.read_after(key.session_id, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn orphaned_admission_is_quarantined_without_execution() {
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let store = Arc::new(InMemoryTaskAdmissionStore::default());
        let events = Arc::new(InMemoryEventStore::new());
        let key = key();
        store
            .admit(request(key.clone(), "hello").admission().unwrap())
            .await
            .unwrap();
        let coordinator = TaskCoordinator::new(engine, store, events.clone());
        assert_eq!(
            coordinator
                .start(request(key.clone(), "hello"))
                .await
                .unwrap()
                .phase,
            TaskPhase::Admitted
        );
        assert_eq!(
            coordinator.reconcile_inactive(&key).await.unwrap().phase,
            TaskPhase::ReconciliationRequired
        );
        let log = NamespacedEventStore::new(events, &key.namespace);
        assert!(log.read_after(key.session_id, 0).await.unwrap().is_empty());
    }
}
