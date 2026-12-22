use std::sync::Arc;

use tapestry_protocol::{
    EventMsg, SessionConfiguredEvent, SessionId, SessionSettings, SubmissionId, TurnId,
};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::clock::{Clock, SystemClock};
use crate::error::CoreError;
use crate::recorder::Recorder;
use crate::session::restore::{ensure_task_is_new, SessionHistory};
use crate::session::TurnIdentity;
use crate::store::store_trait::{EventStore, EventSubscription};
use crate::store::NamespacedEventStore;

use super::AgentEngine;

/// One engine-managed turn request. Settings and profile are scoped to this
/// request; they are not restored from the session event log.
pub struct TurnRequest {
    pub session_id: Option<SessionId>,
    pub turn_id: Option<TurnId>,
    pub profile: Option<String>,
    pub namespace: Option<String>,
    pub settings: SessionSettings,
    pub content: String,
    pub name: Option<String>,
    pub event_store: Arc<dyn EventStore>,
}

impl TurnRequest {
    pub fn new(content: impl Into<String>, event_store: Arc<dyn EventStore>) -> Self {
        Self {
            session_id: None,
            turn_id: None,
            profile: None,
            namespace: None,
            settings: SessionSettings::default(),
            content: content.into(),
            name: None,
            event_store,
        }
    }
}

/// Execution-scoped event access and control for one turn.
///
/// Dropping this value does not cancel the turn. Call [`EngineExecution::cancel`]
/// when cancellation is required, then await [`EngineExecution::wait`] to know
/// that the worker and all lease-owning writes have finished.
pub struct EngineExecution {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub configuration_submission_id: SubmissionId,
    pub submission_id: SubmissionId,
    events: EventSubscription,
    completion: watch::Receiver<Option<Result<(), String>>>,
    cancellation: AbortHandle,
    _store: Arc<dyn EventStore>,
}

/// Waitable engine execution result, independent of event consumption.
pub struct ExecutionCompletion {
    result: watch::Receiver<Option<Result<(), String>>>,
}

impl ExecutionCompletion {
    pub async fn wait(&mut self) -> Result<(), CoreError> {
        let result = self
            .result
            .wait_for(Option::is_some)
            .await
            .map_err(|_| CoreError::Internal("turn completion channel closed".into()))?;
        EngineExecution::completion_result(&result)
    }
}

impl EngineExecution {
    pub fn events(&mut self) -> &mut EventSubscription {
        &mut self.events
    }

    pub fn abort_handle(&self) -> AbortHandle {
        self.cancellation.clone()
    }

    pub fn cancel(&self) {
        self.cancellation.abort();
    }

    pub fn completion_signal(&self) -> ExecutionCompletion {
        ExecutionCompletion {
            result: self.completion.clone(),
        }
    }

    pub(crate) fn completion_result(result: &Option<Result<(), String>>) -> Result<(), CoreError> {
        match result.as_ref().expect("wait_for checked completion") {
            Ok(()) => Ok(()),
            Err(error) => Err(CoreError::Internal(error.clone())),
        }
    }

    /// Wait for execution and cleanup. A terminal event may be observed before
    /// this resolves; this method also waits for detached persistent writes
    /// holding clones of the session lease.
    pub async fn wait(&mut self) -> Result<(), CoreError> {
        ExecutionCompletion {
            result: self.completion.clone(),
        }
        .wait()
        .await
    }
}

impl AgentEngine {
    /// Continue a stock ReAct turn from a complete tool batch. Returns an error
    /// when the event log cannot prove it is safe to resume.
    pub async fn resume_checkpoint(
        self: &Arc<Self>,
        request: TurnRequest,
    ) -> Result<EngineExecution, CoreError> {
        self.execute(request, true, false).await
    }

    /// Start a turn through the engine-managed execution boundary.
    ///
    /// The engine acquires the namespaced session lease before replay and
    /// duplicate-turn validation, subscribes before recording new events, and
    /// uses one resolved resource snapshot for configuration and execution.
    pub async fn start_turn(
        self: &Arc<Self>,
        request: TurnRequest,
    ) -> Result<EngineExecution, CoreError> {
        self.execute(request, false, true).await
    }

    /// Start a turn only if the selected profile uses an internal loop.
    /// Protocol frontends with unverified remote cancellation semantics can
    /// deliberately reject external agent kinds.
    pub async fn start_internal_turn(
        self: &Arc<Self>,
        request: TurnRequest,
    ) -> Result<EngineExecution, CoreError> {
        self.execute(request, false, false).await
    }

    async fn execute(
        self: &Arc<Self>,
        request: TurnRequest,
        resume: bool,
        allow_external: bool,
    ) -> Result<EngineExecution, CoreError> {
        validate_request(&request)?;
        let TurnRequest {
            session_id,
            turn_id,
            profile,
            namespace,
            settings,
            content,
            name,
            event_store,
        } = request;

        let session_id = match (session_id, turn_id) {
            (None, Some(_)) => {
                return Err(CoreError::InvalidInput(
                    "turn_id requires session_id".into(),
                ));
            }
            (Some(session_id), _) => session_id,
            (None, None) => SessionId::new(),
        };
        let turn_id = turn_id.unwrap_or_else(TurnId::new);
        let store: Arc<dyn EventStore> = match namespace {
            Some(namespace) => Arc::new(NamespacedEventStore::new(event_store, &namespace)),
            None => event_store,
        };

        let lease = store.acquire_session(session_id).await?;
        let events = store.read_after(session_id, 0).await?;
        let checkpoint = if resume {
            Some(crate::turn::driver::Checkpoint::from_events(
                &events, turn_id,
            )?)
        } else {
            ensure_task_is_new(&events, turn_id)?;
            None
        };
        let history = SessionHistory::from_events(&events);
        let resources = self.resolve(profile.as_deref(), &settings)?;
        if !allow_external && resources.external.is_some() {
            return Err(CoreError::InvalidInput(
                "this execution entry point does not support external agent loops".into(),
            ));
        }
        if resume && !self.supports_checkpoint(&resources) {
            return Err(CoreError::InvalidInput("checkpoint recovery requires the stock ReAct policy without custom middleware or recall".into()));
        }
        let external_binding = crate::external::resolve_binding(
            &events,
            &resources.kind,
            resources.external.as_deref(),
        )?;
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let external = resources.external.clone();
        let external_run = external.is_some();
        let cursor = history.cursor;
        let mut recorder = Recorder::with_projection(
            store.clone(),
            Arc::new(SystemClock),
            session_id,
            history.projection,
        );
        recorder.set_lease(Some(lease.clone()));
        let lease_completion = lease.completion();
        let subscription = store.subscribe(session_id, cursor).await?;

        let configuration_submission_id = SubmissionId::new();
        recorder.begin_submission(configuration_submission_id);
        // Reserve the first external session before any TurnStarted event.
        // This is a configuration event (no logical turn ID), so successful
        // turn submissions retain their original lifecycle ordering.
        if let Some(binding) = external_binding.as_ref().filter(|_| {
            !events
                .iter()
                .any(|e| matches!(e.msg, EventMsg::ExternalAgentBinding(_)))
        }) {
            recorder
                .record(EventMsg::ExternalAgentBinding(binding.clone()))
                .await?;
        }
        recorder
            .record(EventMsg::SessionConfigured(SessionConfiguredEvent {
                session_id,
                model: resources.config.model.clone(),
            }))
            .await?;

        let submission_id = checkpoint
            .as_ref()
            .map_or_else(SubmissionId::new, |c| c.submission_id);
        let engine = self.clone();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let worker = tokio::spawn(async move {
            recorder.begin_submission(submission_id);
            recorder.set_turn(Some(turn_id));
            let identity = TurnIdentity {
                session_id,
                task_id: turn_id,
            };
            let result = if let (Some(backend), Some(binding)) = (external, external_binding) {
                identity
                    .scope(crate::external::drive(
                        &mut recorder,
                        backend.as_ref(),
                        binding,
                        content,
                        name,
                        cancel_rx,
                    ))
                    .await
            } else if let Some(checkpoint) = checkpoint {
                identity
                    .scope(crate::turn::driver::resume(
                        &mut recorder,
                        turn_id,
                        resources,
                        checkpoint,
                    ))
                    .await
            } else {
                identity
                    .scope(engine.forward(
                        &mut recorder,
                        turn_id,
                        content,
                        name,
                        resources,
                        clock.as_ref(),
                    ))
                    .await
            };
            if let Err(error) = &result {
                let message = error.to_string();
                if let Err(record_error) = recorder
                    .record(EventMsg::Error(tapestry_protocol::ErrorEvent { message }))
                    .await
                {
                    tracing::warn!(?record_error, %submission_id, "failed to record turn error");
                }
            }
            result
        });
        // Preserve the public AbortHandle contract (server and SDK) while
        // routing external cancellation into a cooperative signal instead of
        // dropping the remote-driving future.
        let (cancellation, cancel_proxy) = if external_run {
            let proxy = tokio::spawn(std::future::pending::<()>());
            let handle = proxy.abort_handle();
            let cleanup = handle.clone();
            tokio::spawn(async move {
                let _ = proxy.await;
                cancel_tx.send_replace(true);
            });
            (handle, Some(cleanup))
        } else {
            (worker.abort_handle(), None)
        };
        let (completion_tx, completion_rx) = watch::channel(None);
        tokio::spawn(async move {
            let result = match worker.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(error.to_string()),
                Err(error) => Err(format!("turn execution worker failed: {error}")),
            };
            if let Some(proxy) = cancel_proxy {
                proxy.abort();
            }
            lease_completion.wait().await;
            completion_tx.send_replace(Some(result));
        });

        Ok(EngineExecution {
            session_id,
            turn_id,
            configuration_submission_id,
            submission_id,
            events: subscription,
            completion: completion_rx,
            cancellation,
            _store: store,
        })
    }
}

fn validate_request(request: &TurnRequest) -> Result<(), CoreError> {
    if request.content.trim().is_empty() {
        return Err(CoreError::InvalidInput("content must not be empty".into()));
    }
    if let Some(name) = &request.name {
        if name.trim().is_empty() {
            return Err(CoreError::InvalidInput("name must not be empty".into()));
        }
        if name.contains(['\n', '\r']) {
            return Err(CoreError::InvalidInput(
                "name must not contain line breaks".into(),
            ));
        }
    }
    if request
        .settings
        .memory_compression
        .is_some_and(|policy| !policy.is_valid())
    {
        return Err(CoreError::InvalidInput(
            "memory compression requires 0 < target_bytes < trigger_bytes".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::agent::{Agent, ReactAgent};
    use crate::engine::{AgentEngine, AgentProfile, EngineConfig};
    use crate::middleware::Middleware;
    use crate::model::{Llm, MockLlm};
    use crate::skill::Skills;
    use crate::store::{InMemoryEventStore, NewEvent, SessionLease};
    use crate::tool::{EchoTool, Tools};
    use async_trait::async_trait;
    use tapestry_protocol::{Event, EventMsg, MemoryCompression, MemoryCompressionMode, SessionId};
    use tokio::sync::Notify;

    #[derive(Clone)]
    struct DelayedStore {
        inner: InMemoryEventStore,
        appends: Arc<AtomicUsize>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        released: Arc<AtomicBool>,
    }

    struct SnapshotModel {
        started: Arc<Notify>,
        release: Arc<Notify>,
        calls: AtomicUsize,
        models: std::sync::Mutex<Vec<String>>,
    }

    struct CountingAgent {
        inner: ReactAgent,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Agent for CountingAgent {
        fn model(&self) -> &Arc<dyn Llm> {
            self.inner.model()
        }

        fn tools(&self) -> &Arc<Tools> {
            self.inner.tools()
        }

        fn middlewares(&self) -> &[Arc<dyn Middleware>] {
            self.inner.middlewares()
        }

        fn skills(&self) -> &Arc<Skills> {
            self.inner.skills()
        }

        async fn forward(
            &mut self,
            context: &mut crate::turn::TurnContext<'_>,
        ) -> Result<crate::turn::TurnOutcome, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.forward(context).await
        }
    }

    #[async_trait]
    impl crate::model::Llm for SnapshotModel {
        async fn complete(
            &self,
            request: tapestry_protocol::ModelRequest,
        ) -> Result<tapestry_protocol::ModelResponse, CoreError> {
            self.models
                .lock()
                .unwrap()
                .push(request.system_prompt.unwrap_or_default());
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            Ok(tapestry_protocol::ModelResponse {
                content: Some("done".into()),
                tool_calls: Vec::new(),
                usage: Default::default(),
            })
        }
    }

    #[async_trait]
    impl EventStore for DelayedStore {
        async fn acquire_session(&self, session: SessionId) -> Result<SessionLease, CoreError> {
            self.inner.acquire_session(session).await
        }

        async fn append(&self, session: SessionId, event: NewEvent) -> Result<Event, CoreError> {
            self.inner.append(session, event).await
        }

        async fn append_leased(
            &self,
            session: SessionId,
            event: NewEvent,
            lease: Option<SessionLease>,
        ) -> Result<Event, CoreError> {
            if self.appends.fetch_add(1, Ordering::SeqCst) == 0 {
                return self.inner.append_leased(session, event, lease).await;
            }
            let store = self.clone();
            tokio::spawn(async move {
                store.entered.notify_one();
                if !store.released.load(Ordering::Acquire) {
                    let notified = store.release.notified();
                    if !store.released.load(Ordering::Acquire) {
                        notified.await;
                    }
                }
                store.inner.append_leased(session, event, lease).await
            })
            .await
            .map_err(|error| CoreError::EventStore(error.to_string()))?
        }

        async fn read_after(
            &self,
            session: SessionId,
            after: u64,
        ) -> Result<Vec<Event>, CoreError> {
            self.inner.read_after(session, after).await
        }

        async fn subscribe(
            &self,
            session: SessionId,
            after: u64,
        ) -> Result<crate::store::EventSubscription, CoreError> {
            self.inner.subscribe(session, after).await
        }
    }

    async fn collect(execution: &mut EngineExecution) -> Vec<Event> {
        let submission = execution.submission_id;
        let events = execution
            .events()
            .collect_events_for(submission)
            .await
            .unwrap();
        execution.wait().await.unwrap();
        events
    }

    #[tokio::test]
    async fn identities_are_correlated_and_settings_do_not_leak_between_requests() {
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::new();
        let mut first = TurnRequest::new("first", store.clone());
        first.session_id = Some(session_id);
        first.settings.model = Some("request-only-model".into());
        first.settings.include_time_context = Some(false);
        let mut first = engine.start_turn(first).await.unwrap();
        let config_id = first.configuration_submission_id;
        let config = first.events().collect_events_for(config_id).await.unwrap();
        assert!(matches!(
            &config[0].msg,
            EventMsg::SessionConfigured(event) if event.model == "request-only-model"
        ));
        assert_eq!(config[0].id, config_id);
        assert_eq!(config[0].turn_id, None);
        let first_turn = first.turn_id;
        let first_submission = first.submission_id;
        let first_events = first
            .events()
            .collect_events_for(first_submission)
            .await
            .unwrap();
        assert!(first_events
            .iter()
            .all(|event| { event.id == first_submission && event.turn_id == Some(first_turn) }));
        first.wait().await.unwrap();

        let mut second = TurnRequest::new("second", store.clone());
        second.session_id = Some(session_id);
        let mut second = engine.start_turn(second).await.unwrap();
        let config_id = second.configuration_submission_id;
        let config = second.events().collect_events_for(config_id).await.unwrap();
        assert!(matches!(
            &config[0].msg,
            EventMsg::SessionConfigured(event) if event.model != "request-only-model"
        ));
        let turn_id = second.turn_id;
        let second_submission = second.submission_id;
        let second_events = second
            .events()
            .collect_events_for(second_submission)
            .await
            .unwrap();
        assert!(second_events
            .iter()
            .all(|event| event.turn_id == Some(turn_id)));
        second.wait().await.unwrap();

        let users: Vec<_> = store
            .read_after(session_id, 0)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.msg {
                EventMsg::UserMessage(message) => Some(message.content),
                _ => None,
            })
            .collect();
        assert_eq!(users, ["first", "second"]);
    }

    #[tokio::test]
    async fn fast_turn_events_remain_available_to_a_late_reader_in_log_order() {
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
        let mut execution = engine
            .start_turn(TurnRequest::new("fast", store))
            .await
            .unwrap();
        let config_id = execution.configuration_submission_id;
        let submission_id = execution.submission_id;
        execution.wait().await.unwrap();

        let config = execution
            .events()
            .collect_events_for(config_id)
            .await
            .unwrap();
        let turn = execution
            .events()
            .collect_events_for(submission_id)
            .await
            .unwrap();
        let events: Vec<_> = config.into_iter().chain(turn).collect();
        assert!(matches!(
            events.first().map(|event| &event.msg),
            Some(EventMsg::SessionConfigured(_))
        ));
        assert!(matches!(
            events.last().map(|event| &event.msg),
            Some(EventMsg::TurnComplete(_))
        ));
        assert!(events
            .windows(2)
            .all(|pair| pair[1].log_position == pair[0].log_position + 1));
    }

    #[tokio::test]
    async fn namespaces_isolate_same_public_session_id() {
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::new();

        for (namespace, message) in [("tenant-a", "private a"), ("tenant-b", "private b")] {
            let mut request = TurnRequest::new(message, store.clone());
            request.session_id = Some(session_id);
            request.namespace = Some(namespace.into());
            let mut execution = engine.start_turn(request).await.unwrap();
            collect(&mut execution).await;
        }

        for (namespace, expected) in [("tenant-a", "private a"), ("tenant-b", "private b")] {
            let store = NamespacedEventStore::new(store.clone(), namespace);
            let events = store.read_after(session_id, 0).await.unwrap();
            assert_eq!(events[0].log_position, 1);
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| match &event.msg {
                        EventMsg::UserMessage(message) => Some(message.content.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                [expected]
            );
        }
    }

    #[tokio::test]
    async fn duplicate_turn_is_rejected_without_appending_events() {
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::new();
        let turn_id = TurnId::new();
        let mut request = TurnRequest::new("first", store.clone());
        request.session_id = Some(session_id);
        request.turn_id = Some(turn_id);
        let mut first = engine.start_turn(request).await.unwrap();
        collect(&mut first).await;
        let event_count = store.read_after(session_id, 0).await.unwrap().len();

        let mut duplicate = TurnRequest::new("duplicate", store.clone());
        duplicate.session_id = Some(session_id);
        duplicate.turn_id = Some(turn_id);
        assert!(matches!(
            engine.start_turn(duplicate).await,
            Err(CoreError::DuplicateTask)
        ));
        assert_eq!(
            store.read_after(session_id, 0).await.unwrap().len(),
            event_count
        );
    }

    #[tokio::test]
    async fn invalid_settings_profile_and_identity_are_rejected_before_writes() {
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::new();

        let mut invalid_settings = TurnRequest::new("invalid settings", store.clone());
        invalid_settings.session_id = Some(session_id);
        invalid_settings.settings.memory_compression = Some(MemoryCompression {
            mode: MemoryCompressionMode::Truncate,
            trigger_bytes: 10,
            target_bytes: 10,
        });
        assert!(matches!(
            engine.start_turn(invalid_settings).await,
            Err(CoreError::InvalidInput(_))
        ));

        let mut invalid_profile = TurnRequest::new("invalid profile", store.clone());
        invalid_profile.session_id = Some(session_id);
        invalid_profile.profile = Some("missing".into());
        assert!(matches!(
            engine.start_turn(invalid_profile).await,
            Err(CoreError::InvalidInput(_))
        ));

        let mut invalid_identity = TurnRequest::new("invalid identity", store.clone());
        invalid_identity.turn_id = Some(TurnId::new());
        assert!(matches!(
            engine.start_turn(invalid_identity).await,
            Err(CoreError::InvalidInput(_))
        ));
        assert!(store.read_after(session_id, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn completion_waits_for_a_detached_write_to_release_the_lease() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let released = Arc::new(AtomicBool::new(false));
        let store = Arc::new(DelayedStore {
            inner: InMemoryEventStore::new(),
            appends: Arc::new(AtomicUsize::new(0)),
            entered: entered.clone(),
            release: release.clone(),
            released: released.clone(),
        });
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        let mut request = TurnRequest::new("wait for write", store.clone());
        request.settings.include_time_context = Some(false);
        let execution = engine.start_turn(request).await.unwrap();
        entered.notified().await;
        let session_id = execution.session_id;
        let mut completion = execution.completion_signal();
        execution.cancel();

        assert!(
            tokio::time::timeout(Duration::from_millis(20), completion.wait())
                .await
                .is_err(),
            "completion returned while the persistent write still owned its lease"
        );

        released.store(true, Ordering::Release);
        release.notify_waiters();
        assert!(completion.wait().await.is_err());
        drop(execution);
        let lease = store.acquire_session(session_id).await.unwrap();
        drop(lease);
    }

    #[tokio::test]
    async fn forward_uses_resources_resolved_before_config_update() {
        let release = Arc::new(Notify::new());
        let model = Arc::new(SnapshotModel {
            started: Arc::new(Notify::new()),
            release: release.clone(),
            calls: AtomicUsize::new(0),
            models: std::sync::Mutex::new(Vec::new()),
        });
        let engine = AgentEngine::builder(model.clone())
            .config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("before".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resources = engine.resolve(None, &SessionSettings::default()).unwrap();
        engine
            .update_config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("after".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();

        let clock = Arc::new(SystemClock);
        let mut recorder = Recorder::new(
            Arc::new(InMemoryEventStore::new()),
            clock.clone(),
            SessionId::new(),
        );
        release.notify_one();
        engine
            .forward(
                &mut recorder,
                TurnId::new(),
                "first".into(),
                None,
                resources,
                clock.as_ref(),
            )
            .await
            .unwrap();
        assert_eq!(*model.models.lock().unwrap(), ["before"]);
        assert_eq!(
            engine
                .resolve(None, &SessionSettings::default())
                .unwrap()
                .config
                .system_prompt
                .as_deref(),
            Some("after")
        );
    }

    #[tokio::test]
    async fn running_turn_keeps_its_snapshot_while_later_turns_see_updates() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let model = Arc::new(SnapshotModel {
            started: started.clone(),
            release: release.clone(),
            calls: AtomicUsize::new(0),
            models: std::sync::Mutex::new(Vec::new()),
        });
        let engine = AgentEngine::builder(model.clone())
            .config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("before".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::new();
        let mut first = TurnRequest::new("first", store.clone());
        first.session_id = Some(session_id);
        first.settings.include_time_context = Some(false);
        let mut first = engine.start_turn(first).await.unwrap();
        let first_config_id = first.configuration_submission_id;
        let config_events = first
            .events()
            .collect_events_for(first_config_id)
            .await
            .unwrap();
        assert!(matches!(
            &config_events[0].msg,
            EventMsg::SessionConfigured(_)
        ));
        started.notified().await;

        engine
            .update_config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("after".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        release.notify_one();
        let first_submission = first.submission_id;
        first
            .events()
            .collect_events_for(first_submission)
            .await
            .unwrap();
        first.wait().await.unwrap();

        let mut second = TurnRequest::new("second", store);
        second.session_id = Some(session_id);
        second.settings.include_time_context = Some(false);
        let mut second = engine.start_turn(second).await.unwrap();
        let second_config_id = second.configuration_submission_id;
        let config_events = second
            .events()
            .collect_events_for(second_config_id)
            .await
            .unwrap();
        assert!(matches!(
            &config_events[0].msg,
            EventMsg::SessionConfigured(_)
        ));
        let second_submission = second.submission_id;
        second
            .events()
            .collect_events_for(second_submission)
            .await
            .unwrap();
        second.wait().await.unwrap();

        assert_eq!(
            *model.models.lock().unwrap(),
            ["before".to_owned(), "after".to_owned()]
        );
    }

    #[tokio::test]
    async fn each_request_creates_one_agent_and_runs_one_forward_for_all_iterations() {
        let forwards = Arc::new(AtomicUsize::new(0));
        let agents = Arc::new(AtomicUsize::new(0));
        let forward_count = forwards.clone();
        let agent_count = agents.clone();
        let engine = AgentEngine::builder(Arc::new(MockLlm))
            .tool(Arc::new(EchoTool))
            .agent_kind("counting", move |model, tools, middlewares, skills, _| {
                agent_count.fetch_add(1, Ordering::SeqCst);
                Box::new(CountingAgent {
                    inner: ReactAgent::new(model, tools, middlewares, skills),
                    calls: forward_count.clone(),
                })
            })
            .config(EngineConfig {
                defaults: AgentProfile {
                    kind: Some("counting".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::new();

        for (index, content) in ["please tool:echo now", "plain turn"]
            .into_iter()
            .enumerate()
        {
            let mut request = TurnRequest::new(content, store.clone());
            request.session_id = Some(session_id);
            request.settings.include_time_context = Some(false);
            let mut execution = engine.start_turn(request).await.unwrap();
            let submission_id = execution.submission_id;
            let events = execution
                .events()
                .collect_events_for(submission_id)
                .await
                .unwrap();
            execution.wait().await.unwrap();
            let model_calls = events
                .iter()
                .filter(|event| matches!(event.msg, EventMsg::ModelRequestStarted(_)))
                .count();
            assert_eq!(model_calls, if index == 0 { 2 } else { 1 });
            assert_eq!(forwards.load(Ordering::SeqCst), index + 1);
            assert_eq!(agents.load(Ordering::SeqCst), index + 1);
        }
    }
}
